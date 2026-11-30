//! The node's accept path over the log (docs/plan/phase3.md 3.2–3.4): start-up
//! checks and replay, the applier that writes durable batches into the
//! tenants' outboxes, the deduplication window, rotation with the durability
//! barrier, deletion of the oldest segment and the tenant tombstone.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use jiff::{SignedDuration, Timestamp};
use musubi_model::TenantId;
use musubi_model::error::StoreError;
use musubi_model::store::{Cmd, CmdKind, Pos};

use super::recover::{self, Found};
use super::{AcceptLog, AcceptLogError, Fed, Options, Record, Recovery, Ticket};
use crate::SqliteControl;
use crate::outbox::{IdemHit, Outbox, OutboxMeta, OutboxWriter};

/// The time source of the deduplication window (fixed in tests).
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// See [`AcceptorOptions::on_applied`].
pub type OnApplied = Arc<dyn Fn(TenantId, Pos) + Send + Sync>;

/// How long a settled mutation keeps its idempotency key (plan 3.3, decided 29. 11. 2026).
pub const DEDUP_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// How the [`Acceptor`] runs.
pub struct AcceptorOptions {
    /// The log; its `log_id` comes from `control.db` (a new one for a new log).
    pub log: Options,
    /// `<data>/tenants`: tenant `t` keeps its outbox at `<tenants>/<t>/outbox.db`.
    pub tenants: PathBuf,
    /// Time of pruning (the deduplication window).
    pub clock: Clock,
    /// Settled mutations older than this are pruned.
    pub dedup_window: SignedDuration,
    /// Called by the applier after each outbox commit with the tenant and
    /// the last position it applied: the tenant writer's cue to project
    /// (docs/plan/phase3.md 4.1). Not called for the replay at start-up, which
    /// the tenant writer finds by itself when it opens the tenant.
    ///
    /// It runs on the applier's thread, which every tenant shares and which
    /// runs projection step 1 ([`Acceptor::outbox_writer`]): it must not
    /// block, and must never wait for a projection (that waits for the
    /// applier). Hand the cue to another thread.
    pub on_applied: Option<OnApplied>,
    /// Pauses the applier once (`acceptlog_idem_handoff`).
    #[cfg(feature = "crash-points")]
    pub hold: Option<Hold>,
    /// The barrier of this tenant fails (`acceptlog_segments`: a lagging tenant).
    #[cfg(feature = "crash-points")]
    pub fail_barrier: Option<TenantId>,
}

impl AcceptorOptions {
    /// The defaults: the system clock and the 24 h window.
    pub fn new(log_dir: impl Into<PathBuf>, tenants: impl Into<PathBuf>) -> Self {
        AcceptorOptions {
            // The id is replaced by `control.db`'s in `Acceptor::open`.
            log: Options::new(log_dir, 0),
            tenants: tenants.into(),
            clock: Arc::new(Timestamp::now),
            dedup_window: DEDUP_WINDOW,
            on_applied: None,
            #[cfg(feature = "crash-points")]
            hold: None,
            #[cfg(feature = "crash-points")]
            fail_barrier: None,
        }
    }
}

/// Where the applier pauses (a no-op without crash points).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldAt {
    /// The record's key is pending and not yet in the outbox.
    BeforeCommit,
    /// The outbox has the key and it is still pending.
    AfterCommit,
}

/// A one-time pause of the applier at `at`: it sends the record's position
/// on `reached` and goes on once `release` gets a message (or is dropped).
#[cfg(feature = "crash-points")]
pub struct Hold {
    /// Where.
    pub at: HoldAt,
    /// Gets the position of the record held.
    pub reached: Sender<Pos>,
    /// Lets the applier go on.
    pub release: Receiver<()>,
}

/// What [`Acceptor::accept`] did.
#[must_use]
pub enum Accepted {
    /// A new command; acknowledged once the ticket's `wait` returns Ok.
    New(Ticket),
    /// The key holds the mutation at this position, for the same request:
    /// the original answer, nothing new in the log. It is acknowledged once
    /// [`AcceptLog::wait_acked`] of the position returns Ok.
    Duplicate(Pos),
}

/// The accept state of one tenant, under one lock per tenant: accepts of
/// different tenants never wait for each other (plan 3.3).
#[derive(Default)]
struct Slot {
    /// Keys of submitted `Accept` records whose outbox commit is not done
    /// yet, with their position and request hash.
    pending: HashMap<String, (Pos, [u8; 32])>,
    /// Read connection for `idem_lookup`, opened once the outbox exists.
    reader: Option<Outbox>,
}

type Pending = Arc<Mutex<HashMap<TenantId, Arc<Mutex<Slot>>>>>;

fn slot(p: &Pending, t: TenantId) -> Arc<Mutex<Slot>> {
    lock(p).entry(t).or_default().clone()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Feeds the applier; `Err` once it is stopped.
fn send(feed: &Mutex<Option<Sender<Fed>>>, f: Fed) -> Result<(), ()> {
    lock(feed).as_ref().ok_or(())?.send(f).map_err(|_| ())
}

fn outbox_path(tenants: &Path, t: TenantId) -> PathBuf {
    tenants.join(t.to_string()).join("outbox.db")
}

/// The accept log with its applier: the one way commands get in.
pub struct Acceptor {
    log: Option<AcceptLog>,
    control: Arc<SqliteControl>,
    pending: Pending,
    tenants: PathBuf,
    /// The applier's feed for prune requests and step 1; `None` once stopped.
    feed: Arc<Mutex<Option<Sender<Fed>>>>,
    /// The log's state, for why the applier stopped.
    shared: Arc<super::Shared>,
    applier: Option<JoinHandle<Result<(), AcceptLogError>>>,
}

impl Acceptor {
    /// Starts the node's log (plan 3.2): reads it, checks it against
    /// `control.db` and the outboxes (point 6 and 8) before recovery cuts or
    /// seals anything, finishes recovery, replays every live
    /// tenant's records above its `meta.applied` and the restore marker, runs
    /// the rotation maintenance (the new segment of recovery is a rotation)
    /// and starts the applier. Fails closed on every check.
    pub fn open(
        control: Arc<SqliteControl>,
        o: AcceptorOptions,
    ) -> Result<Acceptor, AcceptLogError> {
        let (id, r) = control.accept_log()?;
        let mut lo = o.log;
        lo.log_id = match id {
            Some(id) => id,
            None if !recover::list_segments(&lo.dir)?.is_empty() => {
                return Err(AcceptLogError::UnnamedLog(lo.dir));
            }
            None => {
                let id = super::random_id()?;
                control.set_accept_log_id(id)?;
                id
            }
        };
        let live: HashSet<TenantId> = control.tenants()?.into_iter().collect();
        let tombs: HashSet<TenantId> = control.tombstones()?.into_iter().collect();
        let mut metas = HashMap::new();
        for &t in &live {
            metas.insert(t, Outbox::read_meta(&outbox_path(&o.tenants, t))?);
        }
        let log_dir = lo.dir.clone();
        let opening = AcceptLog::read(lo)?;
        check_start(&opening.found, &metas, &live, &tombs, r, &o.tenants)?;
        let (tx, rx) = mpsc::channel();
        let (log, rec) = opening.start(Some(tx.clone()))?;
        let Recovery {
            head,
            records,
            segments,
        } = rec;
        let replay = replay_lists(&records, &metas, r)?;

        let mut segs: VecDeque<Seg> = segments
            .into_iter()
            .map(|(first, path)| Seg {
                first,
                path,
                tenants: HashSet::new(),
            })
            .collect();
        for rec in records.iter().filter(|rec| rec.pos.0 > r) {
            // Segments are sorted and the first one starts at or below every record.
            let i = segs.partition_point(|s| s.first <= rec.pos.0) - 1;
            segs[i].tenants.insert(rec.cmd.tenant);
        }
        let pending: Pending = Arc::default();
        let mut a = Applier {
            control: control.clone(),
            tenants: o.tenants.clone(),
            log_dir,
            outboxes: HashMap::new(),
            pending: pending.clone(),
            segs,
            fed: head,
            log: log.shared.clone(),
            tomb_seen: HashMap::new(),
            restored_at_pos: r,
            clock: o.clock,
            window: o.dedup_window,
            on_applied: o.on_applied,
            #[cfg(feature = "crash-points")]
            hold: o.hold,
            #[cfg(feature = "crash-points")]
            fail_barrier: o.fail_barrier,
        };
        for (t, recs) in replay {
            let recs: Vec<(Pos, &Cmd)> = recs.iter().map(|r| (r.pos, &r.cmd)).collect();
            a.outbox(t)?.apply(t, &recs)?;
        }
        a.maintain()?;
        let applier = std::thread::Builder::new()
            .name("accept-applier".into())
            .spawn(move || a.run(rx))?;
        Ok(Acceptor {
            shared: log.shared.clone(),
            log: Some(log),
            control,
            pending,
            tenants: o.tenants,
            feed: Arc::new(Mutex::new(Some(tx))),
            applier: Some(applier),
        })
    }

    /// Accepts a mutation of `tenant` under `idem_key` (plan 3.3): a key
    /// pending in the applier's queue, then one in the tenant's outbox, then
    /// one lost in a restore answer instead of a new record. Same key and
    /// hash is [`Accepted::Duplicate`] at once, without waiting: the caller
    /// waits for that mutation with [`AcceptLog::wait_acked`]; another
    /// hash is `IdemKeyReused`; a lost key is `LostInRestore`. A tenant
    /// that does not exist or is deleted is `UnknownTenant` (position 0) and
    /// nothing reaches the log. `body` gives the record's body only for a new
    /// key, under the tenant's lock, so a retry is answered before anything
    /// checks it again; its error is returned and nothing is submitted.
    pub fn accept<E: From<AcceptLogError>>(
        &self,
        tenant: TenantId,
        idem_key: String,
        request_hash: [u8; 32],
        body: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<Accepted, E> {
        let log = self.log()?;
        if !self.control.is_live(tenant).map_err(AcceptLogError::from)? {
            return Err(AcceptLogError::UnknownTenant { tenant, pos: 0 }.into());
        }
        // The tenant's lock is held across the check and the submit: the
        // applier drops a key only after its outbox commit and under this
        // lock, so the key is always found in one of the two places.
        let slot = slot(&self.pending, tenant);
        let mut p = lock(&slot);
        let hit = match p.pending.get(&idem_key) {
            Some(&(pos, request_hash)) => Some(IdemHit::Mutation { pos, request_hash }),
            None => self.lookup(tenant, &mut p, &idem_key)?,
        };
        match hit {
            Some(IdemHit::Mutation {
                pos,
                request_hash: h,
            }) if h == request_hash => Ok(Accepted::Duplicate(pos)),
            Some(IdemHit::Mutation { pos, .. }) => {
                Err(AcceptLogError::IdemKeyReused { pos }.into())
            }
            Some(IdemHit::Lost { pos }) => Err(AcceptLogError::LostInRestore { pos }.into()),
            None => {
                let body = body()?;
                let t = log.submit(Cmd {
                    tenant,
                    kind: CmdKind::Accept {
                        idem_key: idem_key.clone(),
                        request_hash,
                    },
                    body,
                })?;
                p.pending.insert(idem_key, (t.pos(), request_hash));
                Ok(Accepted::New(t))
            }
        }
    }

    fn lookup(
        &self,
        t: TenantId,
        slot: &mut Slot,
        key: &str,
    ) -> Result<Option<IdemHit>, AcceptLogError> {
        let reader = match &mut slot.reader {
            Some(r) => r,
            None => {
                let path = outbox_path(&self.tenants, t);
                // No outbox yet: nothing of the tenant was applied, its keys are all pending.
                if !path.exists() {
                    return Ok(None);
                }
                slot.reader.insert(Outbox::open_reader(&path)?)
            }
        };
        Ok(reader.idem_lookup(key)?)
    }

    /// The log.
    pub fn log(&self) -> Result<&AcceptLog, AcceptLogError> {
        self.log
            .as_ref()
            .ok_or_else(|| AcceptLogError::Failed("closed".into()))
    }

    /// Prunes settled mutations past the window in every open outbox now
    /// (rotation does it too). Returns the mutations pruned.
    pub fn prune(&self) -> Result<usize, AcceptLogError> {
        let (tx, rx) = mpsc::sync_channel(1);
        let stopped = || self.shared.applier_stopped();
        send(&self.feed, Fed::Prune(tx)).map_err(|_| stopped())?;
        rx.recv()
            .map_err(|_| stopped())?
            .map_err(AcceptLogError::Failed)
    }

    /// Projection step 1 through the applier, the outboxes' one writer (plan
    /// 4.3), for [`crate::SqliteStorage::set_outbox_writer`]. It queues behind
    /// the records already fed and waits for its commit; once the acceptor is
    /// closed it fails.
    pub fn outbox_writer(&self) -> OutboxWriter {
        let feed = self.feed.clone();
        let shared = self.shared.clone();
        Arc::new(move |tenant, recomputed, deliveries, stale| {
            let stopped = || StoreError::Backend(shared.applier_stopped().to_string().into());
            let (reply, rx) = mpsc::sync_channel(1);
            let f = Fed::Deliveries {
                tenant,
                recomputed: recomputed.to_vec(),
                deliveries: deliveries.to_vec(),
                stale: stale.to_vec(),
                reply,
            };
            send(&feed, f).map_err(|_| stopped())?;
            rx.recv().map_err(|_| stopped())?
        })
    }

    /// Closes the log, lets the applier apply everything it was fed and stops it.
    pub fn close(mut self) -> Result<(), AcceptLogError> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), AcceptLogError> {
        let log = self.log.take().map_or(Ok(()), AcceptLog::close);
        lock(&self.feed).take();
        let applier = match self.applier.take() {
            Some(h) => h
                .join()
                .unwrap_or_else(|_| Err(AcceptLogError::Failed("applier panicked".into()))),
            None => Ok(()),
        };
        log.and(applier)
    }
}

impl Drop for Acceptor {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            tracing::error!("closing the acceptor: {e}");
        }
    }
}

/// Plan 3.2 point 6 on what [`AcceptLog::read`] found, before anything is
/// cut: positions against the outboxes and the restore marker, every record
/// above the marker of a known tenant, and its keys unique per tenant in the
/// log and against the tenant's outbox.
fn check_start(
    found: &Found,
    metas: &HashMap<TenantId, OutboxMeta>,
    live: &HashSet<TenantId>,
    tombs: &HashSet<TenantId>,
    r: u64,
    tenants: &Path,
) -> Result<(), AcceptLogError> {
    // Without a kept segment the new one starts the log.
    let first = found.segments.first().map_or(found.head + 1, |s| s.0);
    check_positions(metas, found.head, r, first)?;
    for rec in found.records.iter().filter(|rec| rec.pos.0 > r) {
        let t = rec.cmd.tenant;
        if !live.contains(&t) && !tombs.contains(&t) {
            return Err(AcceptLogError::UnknownTenant {
                tenant: t,
                pos: rec.pos.0,
            });
        }
    }
    for (t, recs) in replay_lists(&found.records, metas, r)? {
        let path = outbox_path(tenants, t);
        // No outbox yet: it holds no key.
        if !path.exists() {
            continue;
        }
        let ob = Outbox::open(&path)?;
        for rec in recs {
            if let CmdKind::Accept { idem_key, .. } = &rec.cmd.kind
                && let Some(IdemHit::Mutation { pos, .. }) = ob.idem_lookup(idem_key)?
                && pos != rec.pos
            {
                return Err(AcceptLogError::DuplicateIdemKey {
                    tenant: t,
                    key: idem_key.clone(),
                    first: pos.0,
                    second: rec.pos.0,
                });
            }
        }
    }
    Ok(())
}

/// Plan 3.2 point 6 and 8 against the outboxes' `meta.applied`.
fn check_positions(
    metas: &HashMap<TenantId, OutboxMeta>,
    head: u64,
    r: u64,
    first: u64,
) -> Result<(), AcceptLogError> {
    let mut max_applied = 0;
    for (&tenant, m) in metas {
        if m.applied > head {
            return Err(AcceptLogError::OutboxAheadOfLog {
                tenant,
                applied: m.applied,
                head,
            });
        }
        // 0 is an outbox that never applied anything; the barrier raises every other one past each deleted segment.
        if m.applied > 0 && m.applied + 1 < first {
            return Err(AcceptLogError::OutboxBehindLog {
                tenant,
                applied: m.applied,
                first,
            });
        }
        max_applied = max_applied.max(m.applied);
    }
    if head < r {
        return Err(AcceptLogError::LogBehindRestore {
            head,
            restored_at_pos: r,
        });
    }
    let next = head.max(r).max(max_applied) + 1;
    if next != head + 1 {
        return Err(AcceptLogError::PositionInvariant { next, head });
    }
    Ok(())
}

/// The records each live tenant replays: above its `meta.applied` and the
/// restore marker. Their keys must be unique per tenant (plan 3.2 point 6).
fn replay_lists<'a>(
    records: &'a [Record],
    metas: &HashMap<TenantId, OutboxMeta>,
    r: u64,
) -> Result<HashMap<TenantId, Vec<&'a Record>>, AcceptLogError> {
    let mut out: HashMap<TenantId, Vec<&Record>> = HashMap::new();
    let mut keys: HashMap<(TenantId, &str), u64> = HashMap::new();
    for rec in records {
        let t = rec.cmd.tenant;
        let Some(m) = metas.get(&t) else {
            // Tombstoned (an unknown tenant above the marker was refused before).
            continue;
        };
        if rec.pos.0 <= m.applied.max(r) {
            continue;
        }
        if let CmdKind::Accept { idem_key, .. } = &rec.cmd.kind
            && let Some(first) = keys.insert((t, idem_key), rec.pos.0)
        {
            return Err(AcceptLogError::DuplicateIdemKey {
                tenant: t,
                key: idem_key.clone(),
                first,
                second: rec.pos.0,
            });
        }
        out.entry(t).or_default().push(rec);
    }
    Ok(out)
}

/// A segment and the tenants with records in it above the restore marker.
struct Seg {
    first: u64,
    path: PathBuf,
    tenants: HashSet<TenantId>,
}

/// The one writer of the outboxes (plan 4.3: `apply_log`, `insert_deliveries`,
/// `durability_barrier`, pruning).
struct Applier {
    control: Arc<SqliteControl>,
    tenants: PathBuf,
    log_dir: PathBuf,
    // shortcut: outboxes stay open for the node's life; an LRU closes them once tenants are many (plan 3.3).
    outboxes: HashMap<TenantId, Outbox>,
    pending: Pending,
    segs: VecDeque<Seg>,
    /// Last position fed (and applied).
    fed: u64,
    /// The log, for its head.
    log: Arc<super::Shared>,
    /// The log head when each tombstone was first seen.
    tomb_seen: HashMap<TenantId, u64>,
    restored_at_pos: u64,
    clock: Clock,
    window: SignedDuration,
    on_applied: Option<OnApplied>,
    #[cfg(feature = "crash-points")]
    hold: Option<Hold>,
    #[cfg(feature = "crash-points")]
    fail_barrier: Option<TenantId>,
}

impl Applier {
    fn run(mut self, rx: Receiver<Fed>) -> Result<(), AcceptLogError> {
        for f in rx {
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
                Fed::Deliveries {
                    tenant,
                    recomputed,
                    deliveries,
                    stale,
                    reply,
                } => {
                    // A failure goes to the tenant writer, which retries; the log goes on.
                    let r = self.outbox(tenant).map_err(|e| match e {
                        AcceptLogError::Store(e) => e,
                        e => StoreError::Backend(e.to_string().into()),
                    });
                    let r = r.and_then(|o| o.insert_deliveries(&recomputed, &deliveries, &stale));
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
        Ok(())
    }

    fn outbox(&mut self, t: TenantId) -> Result<&mut Outbox, AcceptLogError> {
        Ok(match self.outboxes.entry(t) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(v) => v.insert(Outbox::open(&outbox_path(&self.tenants, t))?),
        })
    }

    /// Applies a durable batch: one outbox transaction per tenant, its
    /// records in position order.
    fn apply(&mut self, records: Vec<Record>) -> Result<(), AcceptLogError> {
        let Some(last) = records.last().map(|r| r.pos.0) else {
            return Ok(());
        };
        let mut groups: Vec<(TenantId, Vec<Record>)> = Vec::new();
        for rec in records {
            let t = rec.cmd.tenant;
            match groups.iter_mut().find(|g| g.0 == t) {
                Some(g) => g.1.push(rec),
                None => groups.push((t, vec![rec])),
            }
        }
        for (t, recs) in groups {
            if let Some(s) = self.segs.back_mut() {
                s.tenants.insert(t);
            }
            let first = recs[0].pos;
            self.hold(HoldAt::BeforeCommit, first);
            // A tenant deleted after its accept was submitted: its records are skipped (plan 3.4).
            // shortcut: a delete racing this check fails the open and stops the log (fail closed); K9 takes the tenant's accept lock in the delete path, ordering the delete after in-flight applies.
            let gone = !self.outboxes.contains_key(&t)
                && !self.tenants.join(t.to_string()).exists()
                && self.control.tombstones()?.contains(&t);
            if !gone {
                let cmds: Vec<(Pos, &Cmd)> = recs.iter().map(|r| (r.pos, &r.cmd)).collect();
                self.outbox(t)?.apply(t, &cmds)?;
            }
            #[cfg(feature = "crash-points")]
            crate::crash::point("acceptlog-apply-committed", true);
            self.hold(HoldAt::AfterCommit, first);
            let slot = slot(&self.pending, t);
            let mut p = lock(&slot);
            for rec in &recs {
                if let CmdKind::Accept { idem_key, .. } = &rec.cmd.kind
                    && p.pending
                        .get(idem_key)
                        .is_some_and(|&(pos, _)| pos == rec.pos)
                {
                    p.pending.remove(idem_key);
                }
            }
            drop(p);
            if !gone && let Some(f) = &self.on_applied {
                f(t, recs[recs.len() - 1].pos);
            }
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

    /// After a rotation (plan 3.3): the barrier in every live outbox, then
    /// the oldest segments while they may go, then the tombstones no segment
    /// needs, then pruning.
    fn maintain(&mut self) -> Result<(), AcceptLogError> {
        let tombs: HashSet<TenantId> = self.control.tombstones()?.into_iter().collect();
        // The directory of a deleted tenant goes with it; its outbox is not touched again.
        self.outboxes.retain(|t, _| !tombs.contains(t));
        let mut durable = HashMap::new();
        let mut failed = false;
        for t in self.control.tenants()? {
            if !outbox_path(&self.tenants, t).exists() {
                continue;
            }
            match self.barrier(t) {
                Ok(d) => {
                    durable.insert(t, d);
                }
                // A failed barrier holds back deletion, never the node. Every
                // segment stays: the tenant's `applied` must pass each deleted
                // one, or the next start finds it behind the log.
                Err(e) => {
                    tracing::warn!("durability barrier of tenant {t}: {e}");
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
            std::fs::File::open(&self.log_dir)?.sync_all()?;
            self.segs.pop_front();
        }
        // A record of the tenant may still be on its way to the applier: the
        // tombstone waits until everything submitted before it was seen is applied.
        let head = self.log.front().next - 1;
        self.tomb_seen.retain(|t, _| tombs.contains(t));
        for t in tombs {
            let seen = *self.tomb_seen.entry(t).or_insert(head);
            if self.fed >= seen && !self.segs.iter().any(|s| s.tenants.contains(&t)) {
                self.control.drop_tombstone(t)?;
                self.tomb_seen.remove(&t);
            }
        }
        self.prune()?;
        Ok(())
    }

    fn barrier(&mut self, t: TenantId) -> Result<u64, AcceptLogError> {
        #[cfg(feature = "crash-points")]
        if self.fail_barrier == Some(t) {
            return Err(AcceptLogError::Failed("injected barrier failure".into()));
        }
        let through = self.fed;
        Ok(self.outbox(t)?.durability_barrier(through)?)
    }

    fn prune(&mut self) -> Result<usize, AcceptLogError> {
        let before = (self.clock)() - self.window;
        let mut n = 0;
        for o in self.outboxes.values_mut() {
            n += o.prune(before)?;
        }
        Ok(n)
    }
}
