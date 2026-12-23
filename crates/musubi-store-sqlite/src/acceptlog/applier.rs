//! The applier (docs/plan/phase3.md 3.3, 3.4, 4.3): the one thread that writes
//! the tenants' outboxes. It applies durable batches, runs the durability
//! barrier and pruning, deletes the oldest segments and drops tombstones.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};

use jiff::{SignedDuration, Timestamp};
use musubi_model::TenantId;
use musubi_model::error::StoreError;
use musubi_model::store::{Cmd, CmdKind, Pos};

#[cfg(feature = "crash-points")]
use super::accept::Hold;
use super::accept::{Clock, HoldAt, OnApplied, lock, outbox_path};
use super::lru::Lru;
use super::slots::Slots;
use super::{AcceptLogError, Fed, Record};
use crate::SqliteControl;
use crate::lost::LostOutboxes;
use crate::outbox::{Outbox, OutboxMeta};

/// Closed outboxes that wait for the applier to be idle to fold their WAL; one
/// more and the oldest is folded after the record that is being applied.
const UNFOLDED: usize = 8;

/// The most outboxes the applier has open for writing beyond
/// [`super::AcceptorOptions::open_outboxes`]: those waiting, and the one the
/// record being applied closed.
pub const WAITING_OUTBOXES: usize = UNFOLDED + 1;

/// A segment and the tenants with records in it above the restore marker.
pub(super) struct Seg {
    pub first: u64,
    pub path: PathBuf,
    pub tenants: HashSet<TenantId>,
}

/// The one writer of the outboxes (plan 4.3: `apply_log`, `insert_deliveries`,
/// `durability_barrier`, pruning).
pub(super) struct Applier {
    pub control: Arc<SqliteControl>,
    pub tenants: PathBuf,
    pub lost: LostOutboxes,
    pub log_dir: PathBuf,
    pub outboxes: Lru,
    /// Out of `outboxes` with a WAL to fold first, the oldest in front.
    pub unfolded: VecDeque<(TenantId, Outbox)>,
    pub slots: Arc<Slots>,
    pub segs: VecDeque<Seg>,
    /// Last position fed (and applied).
    pub fed: u64,
    /// The log, for its head.
    pub log: Arc<super::Shared>,
    /// The log head when each tombstone was first seen.
    pub tomb_seen: HashMap<TenantId, u64>,
    pub restored_at_pos: u64,
    pub clock: Clock,
    pub window: SignedDuration,
    pub on_applied: Option<OnApplied>,
    #[cfg(feature = "crash-points")]
    pub hold: Option<Hold>,
    #[cfg(feature = "crash-points")]
    pub fail_barrier: Option<TenantId>,
}

impl Applier {
    pub(super) fn run(mut self, rx: Receiver<Fed>) -> Result<(), AcceptLogError> {
        loop {
            // Folding syncs, so it waits until no record does.
            let next = if self.unfolded.is_empty() {
                rx.recv().map_err(|_| TryRecvError::Disconnected)
            } else {
                rx.try_recv()
            };
            let f = match next {
                Ok(f) => f,
                Err(TryRecvError::Empty) => {
                    self.fold_down_to(self.unfolded.len() - 1);
                    continue;
                }
                Err(TryRecvError::Disconnected) => break,
            };
            let r = match f {
                Fed::Batch(records) => self.apply(records),
                Fed::Rotated(first) => {
                    self.segs.push_back(Seg {
                        first,
                        path: super::segment_path(&self.log_dir, first),
                        tenants: HashSet::new(),
                    });
                    self.maintain()
                }
                Fed::Prune(reply) => {
                    // The requester may have given up waiting.
                    let _ = reply.send(self.prune().map_err(|e| e.to_string()));
                    Ok(())
                }
                Fed::Release { tenant, reply } => {
                    drop(self.outboxes.take(tenant));
                    drop(self.take_unfolded(tenant));
                    // The requester may have given up waiting.
                    let _ = reply.send(());
                    Ok(())
                }
                Fed::Step {
                    tenant,
                    step,
                    reply,
                } => {
                    // A failure goes to the tenant writer, which retries; the log goes on.
                    let r = match self.outbox(tenant, Pos(self.fed)) {
                        Ok(Some(o)) => o.step(step),
                        Ok(None) => Err(StoreError::NotFound),
                        Err(AcceptLogError::Store(e)) => Err(e),
                        Err(e) => Err(StoreError::Backend(e.to_string().into())),
                    };
                    // The tenant writer may have given up waiting.
                    let _ = reply.send(r);
                    Ok(())
                }
            };
            if let Err(e) = r {
                // Returning drops `rx`: the writer's next feed fails and the log stops.
                // The whole source chain: `StoreError::Backend` shows none of its cause.
                let mut why = e.to_string();
                let mut src = std::error::Error::source(&e);
                while let Some(s) = src {
                    let s_text = s.to_string();
                    // A variant that prints its source already ends with it.
                    if !why.ends_with(&s_text) {
                        why = format!("{why}: {s_text}");
                    }
                    src = s.source();
                }
                tracing::error!("accept applier stopped: {why}");
                *lock(&self.log.applier_error) = Some(why);
                return Err(e);
            }
        }
        self.fold_down_to(0);
        Ok(())
    }

    /// Folds and closes the oldest of `unfolded` until `n` are left.
    fn fold_down_to(&mut self, n: usize) {
        while self.unfolded.len() > n {
            // Its commits are in the WAL and the log; the barrier tries again.
            if let Some((t, o)) = self.unfolded.pop_front()
                && let Err(e) = o.fold_wal()
            {
                tracing::warn!("folding the WAL of tenant {t}'s closed outbox: {e}");
            }
        }
    }

    /// Takes the outbox of `t` out of those waiting for a fold.
    fn take_unfolded(&mut self, t: TenantId) -> Option<Outbox> {
        let i = self.unfolded.iter().position(|(u, _)| *u == t)?;
        self.unfolded.remove(i).map(|(_, o)| o)
    }

    /// Whether `t` lost its outbox; its open handle is of the lost file and goes.
    fn is_lost(&mut self, t: TenantId) -> Result<bool, AcceptLogError> {
        let lost = self.lost.is_lost(t, &self.tenants.join(t.to_string()))?;
        if lost {
            drop(self.outboxes.take(t));
            drop(self.take_unfolded(t));
        }
        Ok(lost)
    }

    /// The outbox of `t`, opened if it is not open; `at` is the record it is
    /// opened for, or the last one applied. `None` for a deleted tenant: its
    /// files are going, or gone. One deleted after this check keeps them until
    /// the applier gets to its [`Fed::Release`]. A lost outbox is an error.
    fn outbox(&mut self, t: TenantId, at: Pos) -> Result<Option<&mut Outbox>, AcceptLogError> {
        let open = self.outboxes.contains(t);
        if !open && !self.control.is_live(t)? {
            if self.control.tombstones()?.contains(&t) {
                return Ok(None);
            }
            return Err(AcceptLogError::UnknownTenant {
                tenant: t,
                pos: at.0,
            });
        }
        if self.is_lost(t)? {
            return Err(self.lost.refusal(t).into());
        }
        if !open {
            self.hold(HoldAt::BeforeOpen, at);
            let o = match self.take_unfolded(t) {
                Some(o) => o,
                None => Outbox::open(&outbox_path(&self.tenants, t))?,
            };
            if let Some((old, o)) = self.outboxes.put(t, o)
                && o.wal_to_fold().unwrap_or(true)
            {
                // `apply` leaves room; pruning and replay come here without it.
                self.fold_down_to(UNFOLDED);
                self.unfolded.push_back((old, o));
            }
        }
        Ok(self.outboxes.get(t))
    }

    /// Applies a segment's records above the restore marker to the live
    /// tenants, `metas`, before the applier runs. The outboxes skip what they
    /// have applied.
    pub(super) fn replay(
        &mut self,
        records: Vec<Record>,
        metas: &HashMap<TenantId, OutboxMeta>,
    ) -> Result<(), AcceptLogError> {
        let r = self.restored_at_pos;
        let due = |rec: &Record| {
            let meta = metas.get(&rec.cmd.tenant);
            rec.pos.0 > r && meta.is_some_and(|m| rec.pos.0 > m.applied)
        };
        for (t, recs) in by_tenant(records.into_iter().filter(due)) {
            self.apply_to(t, &recs)?;
        }
        Ok(())
    }

    /// Commits `recs`, records of `t` in position order, to its outbox in one
    /// transaction. False when they are skipped: for a deleted tenant (plan
    /// 3.4), and for one that lost its outbox, whose records stay in the log,
    /// which `maintain` keeps whole for it.
    fn apply_to(&mut self, t: TenantId, recs: &[Record]) -> Result<bool, AcceptLogError> {
        if self.is_lost(t)? {
            return Ok(false);
        }
        let Some(o) = self.outbox(t, recs[0].pos)? else {
            return Ok(false);
        };
        let cmds: Vec<(Pos, &Cmd)> = recs.iter().map(|r| (r.pos, &r.cmd)).collect();
        o.apply(t, &cmds)?;
        Ok(true)
    }

    /// Applies a durable batch: one outbox transaction per tenant, its
    /// records in position order.
    fn apply(&mut self, records: Vec<Record>) -> Result<(), AcceptLogError> {
        let Some(last) = records.last().map(|r| r.pos.0) else {
            return Ok(());
        };
        for (t, recs) in by_tenant(records) {
            if let Some(s) = self.segs.back_mut() {
                s.tenants.insert(t);
            }
            let first = recs[0].pos;
            self.hold(HoldAt::BeforeCommit, first);
            let applied = self.apply_to(t, &recs)?;
            #[cfg(feature = "crash-points")]
            crate::crash::point("acceptlog-apply-committed", true);
            self.hold(HoldAt::AfterCommit, first);
            self.slots.with(t, |pending| {
                for rec in &recs {
                    if let CmdKind::Accept { idem_key, .. } = &rec.cmd.kind
                        && pending
                            .get(idem_key)
                            .is_some_and(|&(pos, _)| pos == rec.pos)
                    {
                        pending.remove(idem_key);
                    }
                }
            });
            if applied && let Some(f) = &self.on_applied {
                f(t, recs[recs.len() - 1].pos);
            }
            self.fold_down_to(UNFOLDED);
        }
        self.fed = last;
        Ok(())
    }

    #[cfg(feature = "crash-points")]
    fn hold(&mut self, at: HoldAt, pos: Pos) {
        if let Some(h) = self.hold.take_if(|h| h.at == at) {
            // A test that stopped listening just lets the applier go on.
            let _ = h.reached.send(pos);
            let _ = h.release.recv();
        }
    }

    #[cfg(not(feature = "crash-points"))]
    fn hold(&mut self, _at: HoldAt, _pos: Pos) {}

    /// Live tenants with an outbox, and whether another one lost its own.
    fn with_outbox(&mut self) -> Result<(Vec<TenantId>, bool), AcceptLogError> {
        let mut with = Vec::new();
        let mut lost = false;
        for t in self.control.tenants()? {
            // Logged when it was found.
            if self.is_lost(t)? {
                lost = true;
            } else if outbox_path(&self.tenants, t).exists() {
                with.push(t);
            }
        }
        Ok((with, lost))
    }

    /// After a rotation (plan 3.3): the barrier and pruning in every live
    /// outbox, then the oldest segments while they may go (none while a tenant
    /// lacks its outbox: its records are the only copy), then the tombstones
    /// nothing needs.
    pub(super) fn maintain(&mut self) -> Result<(), AcceptLogError> {
        let tombs: HashSet<TenantId> = self.control.tombstones()?.into_iter().collect();
        let before = (self.clock)() - self.window;
        let mut durable = HashMap::new();
        let (with_outbox, mut failed) = self.with_outbox()?;
        // One visit per tenant: with more of them than stay open each is opened once.
        for t in with_outbox {
            match self.settle(t, before) {
                Ok(Some(d)) => {
                    durable.insert(t, d);
                }
                // Deleted meanwhile.
                Ok(None) => {}
                // A tenant that fails holds back deletion, never the node.
                // Every segment stays: the tenant's `applied` must pass each
                // deleted one, or the next start finds it behind the log.
                Err(e) => {
                    tracing::warn!("durability barrier and pruning of tenant {t}: {e}");
                    failed = true;
                }
            }
        }
        while !failed && self.segs.len() > 1 {
            let last = self.segs[1].first - 1;
            let s = &self.segs[0];
            let free = last <= self.restored_at_pos
                || s.tenants
                    .iter()
                    .filter(|t| !tombs.contains(t))
                    .all(|t| durable.get(t).is_some_and(|&d| d >= last));
            if !free {
                break;
            }
            #[cfg(feature = "crash-points")]
            crate::crash::point("acceptlog-before-unlink", true);
            std::fs::remove_file(&s.path)?;
            #[cfg(feature = "crash-points")]
            crate::crash::point("acceptlog-after-unlink", true);
            crate::sync_dir(&self.log_dir)?;
            self.segs.pop_front();
        }
        self.drop_tombstones(&tombs)
    }

    /// Drops each tombstone nothing needs any more: no record of the tenant is
    /// in a segment or on its way here, and its files are gone.
    fn drop_tombstones(&mut self, tombs: &HashSet<TenantId>) -> Result<(), AcceptLogError> {
        self.tomb_seen.retain(|t, _| tombs.contains(t));
        let mut free = Vec::new();
        for &t in tombs {
            let seen = match self.tomb_seen.get(&t) {
                Some(&seen) => seen,
                None => {
                    // Whoever found the tenant live under its lock has submitted once it is
                    // free, and later ones find the tombstone: the head covers every record.
                    self.slots.with(t, |_| ());
                    let head = self.log.front().next - 1;
                    self.tomb_seen.insert(t, head);
                    head
                }
            };
            if self.fed >= seen
                && !self.segs.iter().any(|s| s.tenants.contains(&t))
                && !self.tenants.join(t.to_string()).try_exists()?
            {
                free.push(t);
            }
        }
        if !free.is_empty() {
            // Or a power loss brings the files back with nothing to say they are deleted.
            crate::sync_dir(&self.tenants)?;
        }
        for t in free {
            self.control.drop_tombstone(t)?;
            self.tomb_seen.remove(&t);
        }
        Ok(())
    }

    /// The barrier, then pruning of what settled before `before`. Returns
    /// `meta.durable` after the barrier; `None` for a deleted tenant.
    fn settle(&mut self, t: TenantId, before: Timestamp) -> Result<Option<u64>, AcceptLogError> {
        #[cfg(feature = "crash-points")]
        if self.fail_barrier == Some(t) {
            return Err(AcceptLogError::Failed("injected barrier failure".into()));
        }
        let through = self.fed;
        let Some(o) = self.outbox(t, Pos(through))? else {
            return Ok(None);
        };
        let durable = o.durability_barrier(through)?;
        o.prune(before)?;
        Ok(Some(durable))
    }

    fn prune(&mut self) -> Result<usize, AcceptLogError> {
        let before = (self.clock)() - self.window;
        let mut n = 0;
        for t in self.with_outbox()?.0 {
            if let Some(o) = self.outbox(t, Pos(self.fed))? {
                n += o.prune(before)?;
            }
        }
        Ok(n)
    }
}

/// `records` split by tenant, each tenant's in the order given.
fn by_tenant(records: impl IntoIterator<Item = Record>) -> Vec<(TenantId, Vec<Record>)> {
    let mut at: HashMap<TenantId, usize> = HashMap::new();
    let mut groups: Vec<(TenantId, Vec<Record>)> = Vec::new();
    for rec in records {
        let t = rec.cmd.tenant;
        let i = *at.entry(t).or_insert(groups.len());
        if i == groups.len() {
            groups.push((t, vec![]));
        }
        groups[i].1.push(rec);
    }
    groups
}
