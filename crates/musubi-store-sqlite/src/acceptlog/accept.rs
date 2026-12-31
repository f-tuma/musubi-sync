//! The node's accept path over the log (docs/plan/phase3.md 3.2–3.4): the
//! start with its checks and replay, accepts with their deduplication, and
//! the release of a tenant before its files are deleted.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(feature = "crash-points")]
use std::sync::mpsc::Receiver;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use jiff::{SignedDuration, Timestamp};
use musubi_model::error::StoreError;
use musubi_model::store::{Cmd, CmdKind, Pos};
use musubi_model::{Chain, TenantId};

use super::applier::{Applier, Seg};
use super::lru::Lru;
use super::slots::Slots;
use super::start::StartCheck;
use super::{AcceptLog, AcceptLogError, Fed, Options, Recovery, Ticket, recover};
use crate::SqliteControl;
use crate::lost::LostOutboxes;
use crate::outbox::{IdemHit, Outbox, OutboxWriter};

/// The time source of the deduplication window (fixed in tests).
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// See [`AcceptorOptions::on_applied`].
pub type OnApplied = Arc<dyn Fn(TenantId, Pos) + Send + Sync>;

/// How long a settled mutation keeps its idempotency key (plan 3.3, decided 29. 11. 2026).
pub const DEDUP_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// Default of [`AcceptorOptions::open_outboxes`].
pub const OPEN_OUTBOXES: usize = 64;

/// How the [`Acceptor`] runs.
pub struct AcceptorOptions {
    /// The log; its `log_id` comes from `control.db` (a new one for a new log).
    pub log: Options,
    /// `<data>/tenants`: tenant `t` keeps its outbox at `<tenants>/<t>/outbox.db`.
    pub tenants: PathBuf,
    /// The tenants refused for a lost outbox: the storage's
    /// ([`crate::SqliteStorage::lost_outboxes`]), so both refuse the same ones.
    pub lost: LostOutboxes,
    /// Time of pruning (the deduplication window).
    pub clock: Clock,
    /// Settled mutations older than this are pruned.
    pub dedup_window: SignedDuration,
    /// Outboxes the applier keeps open, and as many readers the accept path
    /// keeps (at least one each); the least recently used one is closed.
    pub open_outboxes: usize,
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
    /// The defaults: the system clock, the 24 h window and [`OPEN_OUTBOXES`].
    pub fn new(log_dir: impl Into<PathBuf>, tenants: impl Into<PathBuf>) -> Self {
        AcceptorOptions {
            // The id is replaced by `control.db`'s in `Acceptor::open`.
            log: Options::new(log_dir, 0),
            tenants: tenants.into(),
            lost: LostOutboxes::default(),
            clock: Arc::new(Timestamp::now),
            dedup_window: DEDUP_WINDOW,
            open_outboxes: OPEN_OUTBOXES,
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
    /// The tenant was found live and its outbox is about to be opened.
    BeforeOpen,
    /// The outbox has the key and it is still pending.
    AfterCommit,
}

/// A one-time pause of the applier at `at`: it sends the record's position
/// on `reached` and goes on once `release` gets a message (or is dropped).
#[cfg(feature = "crash-points")]
pub struct Hold {
    /// Where.
    pub at: HoldAt,
    /// Gets the position of the record held (of the last one applied when an
    /// outbox is opened for something else than a record).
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

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Feeds the applier; `Err` once it is stopped.
fn send(feed: &Mutex<Option<Sender<Fed>>>, f: Fed) -> Result<(), ()> {
    lock(feed).as_ref().ok_or(())?.send(f).map_err(|_| ())
}

pub(super) fn outbox_path(tenants: &Path, t: TenantId) -> PathBuf {
    tenants.join(t.to_string()).join("outbox.db")
}

/// The accept log with its applier: the one way commands get in.
pub struct Acceptor {
    log: Option<AcceptLog>,
    control: Arc<SqliteControl>,
    slots: Arc<Slots>,
    tenants: PathBuf,
    lost: LostOutboxes,
    /// The applier's feed for prune requests and step 1; `None` once stopped.
    feed: Arc<Mutex<Option<Sender<Fed>>>>,
    /// The log's state, for why the applier stopped.
    shared: Arc<super::Shared>,
    applier: Option<JoinHandle<Result<(), AcceptLogError>>>,
}

impl Acceptor {
    /// Starts the node's log (plan 3.2): reads it, checks it against
    /// `control.db` and the outboxes (point 6 and 8) before recovery cuts or
    /// seals anything, finishes recovery and the deletion of tombstoned tenants'
    /// files, replays every live tenant's records above its `meta.applied` and
    /// the restore marker, one segment in memory at a time, runs
    /// the rotation maintenance (the new segment of recovery is a rotation)
    /// and starts the applier. Fails closed on every check. A tenant whose
    /// outbox is lost ([`LostOutboxes`]) is left out of all of it: its records
    /// are neither checked nor replayed and hold every segment back.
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
        let tombs: HashSet<TenantId> = control.tombstones()?.into_iter().collect();
        let mut metas = HashMap::new();
        let live: HashSet<TenantId> = control.tenants()?.into_iter().collect();
        for &t in &live {
            if !o.lost.is_lost(t, &o.tenants.join(t.to_string()))? {
                metas.insert(t, Outbox::read_meta(&outbox_path(&o.tenants, t))?);
            }
        }
        let (log_dir, log_id) = (lo.dir.clone(), lo.log_id);
        let mut check = StartCheck::new(metas, &live, &tombs, r);
        let opening = AcceptLog::read(lo, &mut |seg, rec| check.record(seg, rec))?;
        let (metas, mut uses) = check.finish(&opening.found, &o.tenants, &o.lost)?;
        let (tx, rx) = mpsc::channel();
        let (log, Recovery { head, segments }) = opening.start(Some(tx.clone()))?;

        let mut segs = VecDeque::new();
        let mut replay = Vec::new();
        for (first, path) in segments {
            let u = uses.remove(&first).unwrap_or_default();
            if u.replay {
                replay.push((first, path.clone()));
            }
            segs.push_back(Seg {
                first,
                path,
                tenants: u.tenants,
            });
        }
        // A deletion that stopped between the tombstone and the files.
        for &t in &tombs {
            match std::fs::remove_dir_all(o.tenants.join(t.to_string())) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    // Its tombstone stays with the files, for the next start.
                    tracing::error!("removing the files of deleted tenant {t}: {e}");
                }
                _ => {}
            }
        }
        let slots = Arc::new(Slots::new(o.tenants.clone(), o.open_outboxes));
        let mut a = Applier {
            control: control.clone(),
            tenants: o.tenants.clone(),
            lost: o.lost.clone(),
            log_dir,
            outboxes: Lru::new(o.open_outboxes),
            unfolded: Vec::new(),
            since_fold: 0,
            slots: slots.clone(),
            segs,
            fed: head,
            log: log.shared.clone(),
            tomb_seen: HashMap::new(),
            restored_at_pos: r,
            clock: o.clock,
            window: o.dedup_window,
            on_applied: o.on_applied,
            #[cfg(feature = "crash-points")]
            hold: None,
            #[cfg(feature = "crash-points")]
            fail_barrier: o.fail_barrier,
        };
        for (first, path) in replay {
            a.replay(recover::read_sealed(&path, log_id, first)?, &metas)?;
        }
        a.maintain()?;
        // Holds the applier's thread, never this one.
        #[cfg(feature = "crash-points")]
        {
            a.hold = o.hold;
        }
        let applier = std::thread::Builder::new()
            .name("accept-applier".into())
            .spawn(move || a.run(rx))?;
        Ok(Acceptor {
            shared: log.shared.clone(),
            log: Some(log),
            control,
            slots,
            tenants: o.tenants,
            lost: o.lost,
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
    /// nothing reaches the log; so is one whose outbox is lost, as
    /// `Store(Corrupt)`. `body` gives the record's body only for a new
    /// key, under the tenant's lock, so a retry is answered before anything
    /// checks it again; its error is returned and nothing is submitted.
    pub fn accept<E: From<AcceptLogError>>(
        &self,
        tenant: TenantId,
        idem_key: String,
        request_hash: [u8; 32],
        body: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<Accepted, E> {
        // The tenant's lock is held across the checks and the submit: the
        // applier drops a key only after its outbox commit and under this
        // lock, so the key is always found in one of the two places.
        self.slots.with(tenant, |pending| {
            let log = self.live_log(tenant)?;
            self.lost
                .check(tenant, &self.tenants.join(tenant.to_string()))
                .map_err(AcceptLogError::from)?;
            let hit = match pending.get(&idem_key) {
                Some(&(pos, request_hash)) => Some(IdemHit::Mutation { pos, request_hash }),
                None => self.slots.lookup(tenant, &idem_key)?,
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
                    pending.insert(idem_key, (t.pos(), request_hash));
                    Ok(Accepted::New(t))
                }
            }
        })
    }

    /// Submits a `Sent` or `Outcome` of a delivery. Like an accept it is
    /// refused with `UnknownTenant` (position 0) once the tenant is deleted:
    /// a record logged after the tombstone is gone would stop the log.
    pub fn record(&self, cmd: Cmd) -> Result<Ticket, AcceptLogError> {
        let tenant = cmd.tenant;
        self.slots
            .with(tenant, |_| self.live_log(tenant)?.submit(cmd))
    }

    /// As [`record`](Self::record) for a record nothing waits for
    /// ([`AcceptLog::submit_later`]).
    pub fn record_later(&self, cmd: Cmd) -> Result<Pos, AcceptLogError> {
        let tenant = cmd.tenant;
        self.slots
            .with(tenant, |_| self.live_log(tenant)?.submit_later(cmd))
    }

    /// The log, for a submit under the lock of `tenant`, which must be live.
    /// Under that lock because the applier passes it once it sees a tombstone:
    /// from then on nobody submits for the tenant.
    fn live_log(&self, tenant: TenantId) -> Result<&AcceptLog, AcceptLogError> {
        let log = self.log()?;
        if !self.control.is_live(tenant)? {
            return Err(AcceptLogError::UnknownTenant { tenant, pos: 0 });
        }
        Ok(log)
    }

    /// Lets go of the files of a deleted tenant (plan 3.4). Called between
    /// its tombstone and the deletion of its directory: waits for the applies
    /// in flight and closes its connections. Nothing of the acceptor opens or
    /// creates a file of it afterwards; its records still on their way are
    /// skipped. With the applier stopped nothing is in flight and its outboxes
    /// are closed, so the deletion goes on.
    pub fn release(&self, tenant: TenantId) {
        let (reply, rx) = mpsc::sync_channel(1);
        if send(&self.feed, Fed::Release { tenant, reply }).is_ok() {
            // An error is the applier stopping, see above.
            let _ = rx.recv();
        }
        self.slots.close_reader(tenant);
    }

    /// The log.
    pub fn log(&self) -> Result<&AcceptLog, AcceptLogError> {
        self.log
            .as_ref()
            .ok_or_else(|| AcceptLogError::Failed("closed".into()))
    }

    /// Why no more records are taken or applied. It does not end: the log is
    /// recovered, and what it holds applied, by the next [`Acceptor::open`].
    pub fn failure(&self) -> Option<String> {
        let log = match self.log() {
            Ok(log) => log.failure(),
            Err(e) => Some(e.to_string()),
        };
        // The writer finds a stopped applier only with its next batch.
        log.or_else(|| {
            // A panic leaves no error.
            let ended = lock(&self.shared.applier_error).is_some()
                || self.applier.as_ref().is_none_or(|a| a.is_finished());
            ended.then(|| self.shared.applier_stopped().to_string())
        })
    }

    /// Prunes settled mutations past the window in every live tenant's outbox now
    /// (rotation does it too). Returns the mutations pruned.
    pub fn prune(&self) -> Result<usize, AcceptLogError> {
        let (tx, rx) = mpsc::sync_channel(1);
        let stopped = || self.shared.applier_stopped();
        send(&self.feed, Fed::Prune(tx)).map_err(|_| stopped())?;
        rx.recv()
            .map_err(|_| stopped())?
            .map_err(AcceptLogError::Failed)
    }

    /// The tenant writer's [`crate::outbox::OutboxStep`]s through the applier,
    /// the outboxes' one writer (plan 4.3), for [`crate::SqliteStorage::set_outbox_writer`]. It queues behind
    /// the records already fed and waits for its commit; once the acceptor is
    /// closed it fails.
    pub fn outbox_writer(&self) -> OutboxWriter {
        let feed = self.feed.clone();
        let shared = self.shared.clone();
        Arc::new(move |tenant, step| {
            let stopped = || StoreError::Backend(shared.applier_stopped().to_string().into());
            let (reply, rx) = mpsc::sync_channel(1);
            let f = Fed::Step {
                tenant,
                step,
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

/// Waits for the writer and the applier to finish what they were given, and
/// for nothing else: the drop owns the acceptor, so no caller is inside it
/// with a tenant's lock; both queues lose their last sender here, so each is
/// finite; [`AcceptorOptions::on_applied`] must not block, and SQLite gives up
/// on a foreign lock after its busy timeout. Only a disk that never answers
/// can hold it.
impl Drop for Acceptor {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            tracing::error!("closing the acceptor: {}", Chain(&e));
        }
    }
}
