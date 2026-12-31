//! [`SqliteStorage`]: tenant files, the LRU of open tenants, the checkpointer
//! and backups.
//!
//! Checkpoints (phase-0 condition 4, measured in
//! `docs/research/phase0/storage.md`): a background thread runs `PASSIVE` on
//! the WALs of open tenants that hold a commit not yet in `main.db`, every 50
//! ms from 8 MB and below that ten minutes after the first such commit, or
//! after the open that found one (see [`crate::wal`]); while there is none it
//! sleeps. Resetting the WAL (`TRUNCATE`) is the writer's job, after a commit
//! that left the WAL at 64 MB or more: it already owns the write lock between
//! its transactions, a separate thread would be starved by a busy writer. The
//! reset waits for readers at most 10 ms; if they are still there it backs off
//! for 1 s or 32 MB of WAL growth.
//!
//! Waiting for readers alone does not work under steady read load: overlapping
//! readers keep the WAL read marks share-locked at old frames, so SQLite can
//! neither backfill past them nor restart the log. Reads of a tenant therefore
//! pass a [`Gate`]: the reset stops new reads, waits at most 10 ms for running
//! ones (bounded read transactions) and lets them go again after the reset. A
//! `PASSIVE` right before it, outside the gate, keeps that pause short.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use musubi_model::Chain;
use musubi_model::error::StoreError;
use musubi_model::id::{Seq, TenantId};
use musubi_model::store::{BackupInfo, Storage};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};

use crate::faults::{Place, TenantFaults};
use crate::lost::{LostOutboxes, never_had_outbox, projected};
use crate::outbox::{Outbox, OutboxWriter};
use crate::schema::{MAIN_MIGRATIONS, MAIN_VERSION, migrate, probe_version};
use crate::wal::{
    Bell, CHECKPOINT_AFTER, Wal, cut_to_frames, gains_from_ahead, wal_end, wal_hard, write_ahead,
};
use crate::{BUSY_TIMEOUT, Error, Result, checkpoint_close, connect, connect_new, sync_dir};

const CKPT_WAIT: Duration = Duration::from_millis(10);
const RESET_BACKOFF: Duration = Duration::from_secs(1);
const RESET_BACKOFF_GROWTH: u64 = 32 << 20;
/// `wal_autocheckpoint` (pages) of tenant files: a 256 MB fuse behind the checkpointer.
const TENANT_AUTOCHECKPOINT: u32 = 65536;
/// Suffix of a tenant directory under construction or deletion.
const TMP_SUFFIX: &str = ".new";
/// How long a backup retries a busy or locked source.
const BACKUP_BUSY: Duration = Duration::from_secs(30);
/// How long a tenant nobody opens stays cached. Its connections hold about 1 MB
/// (page caches, prepared statements), but a poll that has to open it again
/// syncs once more and rewrites both WAL indexes. So this is longer than the
/// longest poll interval of an account in use (15 minutes, 10 % of jitter) and
/// shorter than that of a sleeping one or of one with push (an hour).
const TENANT_IDLE: Duration = Duration::from_secs(20 * 60);
/// Idle read connections kept per tenant.
const IDLE_READERS: usize = 4;

/// Tenant files under a data directory. See the crate documentation for the layout.
pub struct SqliteStorage {
    inner: Arc<Inner>,
    checkpointer: Option<JoinHandle<()>>,
}

struct Inner {
    tenants: PathBuf,
    capacity: usize,
    open: Mutex<Open>,
    /// What the checkpointer sleeps on.
    bell: Arc<Bell>,
    checkpoint_after: Duration,
    tenant_idle: Duration,
    /// Set only by the tests' `write_ahead_everywhere`, false without it.
    ahead_everywhere: AtomicBool,
    outbox_writer: Arc<Mutex<Option<OutboxWriter>>>,
    lost: LostOutboxes,
    /// The tenants found with a `main.db` of a newer binary since the start:
    /// the schema version found.
    too_new: Mutex<HashMap<TenantId, u32>>,
    faults: Arc<TenantFaults>,
}

/// Open tenants. `lru` holds the cached ones with the time of their last open;
/// `live` every tenant that still has a handle somewhere, so that a reopen after
/// eviction finds the same writer instead of creating a second one for the file.
#[derive(Default)]
struct Open {
    lru: HashMap<TenantId, (Arc<Shared>, Instant)>,
    live: HashMap<TenantId, Weak<Shared>>,
    /// The WAL of every tenant in `live` and of each closed one that kept its
    /// own: that holds its first commit not moved for as long as if the tenant
    /// had stayed open.
    wals: HashMap<TenantId, Arc<Mutex<Wal>>>,
}

impl Open {
    /// Drops the tenants without a handle, and their WALs unless kept.
    fn forget_closed(&mut self) {
        let Self { live, wals, .. } = self;
        live.retain(|t, shared| {
            let open = shared.strong_count() > 0;
            if !open && wals.get(t).is_some_and(|w| !lock_wal(w).kept_at_close()) {
                wals.remove(t);
            }
            open
        });
    }
}

impl SqliteStorage {
    /// Opens the data directory `dir` (created if missing), keeping at most
    /// `capacity` tenants open (at least 1), each for 20 minutes after its last
    /// open, and starts the background checkpointer.
    pub fn new(dir: &Path, capacity: usize) -> Result<Self, StoreError> {
        Self::with(dir, capacity, CHECKPOINT_AFTER, TENANT_IDLE)
    }

    /// [`Self::new`] that closes a tenant `idle` after its last open.
    pub fn with_tenant_idle(
        dir: &Path,
        capacity: usize,
        idle: Duration,
    ) -> Result<Self, StoreError> {
        Self::with(dir, capacity, CHECKPOINT_AFTER, idle)
    }

    /// [`Self::new`] whose small WALs are moved to the database file `after`
    /// their first commit that is not there, instead of ten minutes.
    pub fn with_checkpoint_after(
        dir: &Path,
        capacity: usize,
        after: Duration,
    ) -> Result<Self, StoreError> {
        Self::with(dir, capacity, after, TENANT_IDLE)
    }

    fn with(
        dir: &Path,
        capacity: usize,
        after: Duration,
        idle: Duration,
    ) -> Result<Self, StoreError> {
        let tenants = dir.join("tenants");
        fs::create_dir_all(&tenants).map_err(StoreError::Io)?;
        // Tenants whose creation or deletion was interrupted, and outboxes
        // whose creation was (see `create_tenant`, `delete_tenant` and
        // `Outbox::create`).
        for e in fs::read_dir(&tenants).map_err(StoreError::Io)? {
            let e = e.map_err(StoreError::Io)?;
            if e.file_name().to_string_lossy().ends_with(TMP_SUFFIX) {
                fs::remove_dir_all(e.path()).map_err(StoreError::Io)?;
            } else if e.file_type().map_err(StoreError::Io)?.is_dir() {
                crate::outbox::remove_unfinished(&e.path()).map_err(StoreError::Io)?;
            }
        }
        let inner = Arc::new(Inner {
            tenants,
            capacity: capacity.max(1),
            open: Mutex::default(),
            bell: Arc::default(),
            checkpoint_after: after,
            tenant_idle: idle,
            ahead_everywhere: AtomicBool::new(false),
            outbox_writer: Arc::default(),
            lost: LostOutboxes::default(),
            too_new: Mutex::default(),
            faults: Arc::default(),
        });
        let bg = inner.clone();
        let checkpointer = std::thread::Builder::new()
            .name("musubi-checkpointer".into())
            .spawn(move || bg.checkpoint_loop())
            .map_err(StoreError::Io)?;
        Ok(Self {
            inner,
            checkpointer: Some(checkpointer),
        })
    }

    /// The tenants refused for a lost outbox, for the accept log
    /// ([`crate::acceptlog::AcceptorOptions::lost`]).
    pub fn lost_outboxes(&self) -> LostOutboxes {
        self.inner.lost.clone()
    }

    /// The error of a tenant this storage refuses until the node restarts:
    /// `Corrupt` for a lost outbox, `SchemaTooNew` once its `main.db` was found
    /// to be a newer binary's (by [`SqliteStorage::probe_tenant`] or an open).
    pub fn check_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        self.inner.check(t)
    }

    /// [`SqliteStorage::check_tenant`] after reading the version of the
    /// tenant's `main.db`, without changing the file.
    pub fn probe_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        self.inner.check(t)?;
        let found = probe_version(&self.inner.dir(t).join("main.db"))?;
        Ok(self.inner.supported(t, found)?)
    }

    /// Projection step 1 of every tenant, open handles included, goes through `w`,
    /// the outboxes' one writer (the accept log's applier, plan 4.3). Without
    /// one, [`TenantStore::insert_deliveries`] fails.
    ///
    /// [`TenantStore::insert_deliveries`]: musubi_model::store::TenantStore::insert_deliveries
    pub fn set_outbox_writer(&self, w: OutboxWriter) {
        *self
            .inner
            .outbox_writer
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(w);
    }

    /// Whether writes of tenant data fail: the last one of some tenant's file,
    /// or the last creation of a tenant, did, for a lock or the file system.
    /// From memory.
    pub fn writes_fail(&self) -> bool {
        self.inner.faults.any()
    }

    /// Tenants opened from now on write their WAL ahead on every file system,
    /// not only where it saves a flush: for the tests of it, which run on any.
    /// The node has no such switch.
    #[cfg(feature = "crash-points")]
    pub fn write_ahead_everywhere(&self) {
        self.inner.ahead_everywhere.store(true, Ordering::Relaxed);
    }
}

impl Drop for SqliteStorage {
    fn drop(&mut self) {
        self.inner.bell.stop();
        if let Some(h) = self.checkpointer.take() {
            let _ = h.join();
        }
    }
}

fn schema_too_new(found: u32) -> StoreError {
    StoreError::SchemaTooNew {
        found,
        supported: MAIN_VERSION,
    }
}

impl Inner {
    fn dir(&self, t: TenantId) -> PathBuf {
        self.tenants.join(t.to_string())
    }

    fn open_mut(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn too_new(&self) -> MutexGuard<'_, HashMap<TenantId, u32>> {
        self.too_new.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// See [`SqliteStorage::check_tenant`].
    fn check(&self, t: TenantId) -> Result<(), StoreError> {
        self.lost.check(t, &self.dir(t))?;
        match self.too_new().get(&t) {
            Some(&found) => Err(schema_too_new(found)),
            None => Ok(()),
        }
    }

    /// Refuses tenant `t` from now on if `found`, the version of its `main.db`,
    /// is a newer binary's; logged (and reported) once.
    fn supported(&self, t: TenantId, found: u32) -> Result<()> {
        if found <= MAIN_VERSION {
            return Ok(());
        }
        let e = schema_too_new(found);
        if self.too_new().insert(t, found).is_none() {
            tracing::error!(tenant = %t, error = %format!("main.db: {e}"), "tenant not opened");
        }
        Err(e.into())
    }

    fn open(&self, t: TenantId) -> Result<Arc<Shared>> {
        // A cached tenant too: its outbox may go under a running node.
        self.check(t)?;
        let mut o = self.open_mut();
        // Every cached tenant is also live.
        let shared = match o.live.get(&t).and_then(Weak::upgrade) {
            Some(s) => s,
            None => {
                let known = o.wals.get(&t).cloned();
                // Opening may migrate: not under the lock every tenant's open takes.
                drop(o);
                let since = known.and_then(|w| lock_wal(&w).waiting_since());
                let dir = self.dir(t);
                // Before any pragma or write touches a newer file.
                self.supported(t, probe_version(&dir.join("main.db"))?)?;
                let opened = Shared::open(
                    &dir,
                    (t, self.faults.clone()),
                    self.bell.clone(),
                    since.unwrap_or_else(Instant::now),
                    self.checkpoint_after,
                    self.ahead_everywhere.load(Ordering::Relaxed),
                );
                self.faults.note(
                    Place::Open(t),
                    opened.as_ref().map_err(|e| &e.0),
                    true,
                    || dir.exists(),
                );
                let opened = Arc::new(opened?);
                o = self.open_mut();
                // A concurrent open of the same tenant may have won; keep one writer.
                match o.live.get(&t).and_then(Weak::upgrade) {
                    Some(s) => s,
                    None => {
                        o.live.insert(t, Arc::downgrade(&opened));
                        o.wals.insert(t, opened.wal.clone());
                        // Its WAL may hold frames of an earlier run or of the migration.
                        self.bell.ring();
                        opened
                    }
                }
            }
        };
        let now = Instant::now();
        if let Some((_, used)) = o.lru.get_mut(&t) {
            *used = now;
            return Ok(shared);
        }
        // Closed after the lock: that may checkpoint, and every open takes it.
        let mut evicted = None;
        if o.lru.len() >= self.capacity
            && let Some(oldest) = o
                .lru
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| *k)
        {
            evicted = o.lru.remove(&oldest);
        }
        let first = o.lru.is_empty() && evicted.is_none();
        o.lru.insert(t, (shared.clone(), now));
        o.forget_closed();
        drop(o);
        drop(evicted);
        // The checkpointer closes it once idle. With others cached it wakes up
        // for the oldest of them anyway.
        if first {
            self.bell.ring();
        }
        Ok(shared)
    }

    /// Lets go of the cached tenants not opened for [`Self::tenant_idle`]: the
    /// last handle closes the files. When the next one is due.
    fn close_idle(&self) -> Option<Instant> {
        let mut o = self.open_mut();
        let now = Instant::now();
        // Closed after the lock: that may checkpoint, and every open takes it.
        let idle: Vec<_> = o
            .lru
            .extract_if(|_, (_, used)| *used + self.tenant_idle <= now)
            .collect();
        let next = o.lru.values().map(|(_, used)| *used).min();
        drop(o);
        drop(idle);
        next.map(|used| used + self.tenant_idle)
    }

    fn checkpoint_loop(&self) {
        loop {
            let mut next = self.close_idle();
            let live: Vec<Arc<Shared>> = self
                .open_mut()
                .live
                .values()
                .filter_map(Weak::upgrade)
                .collect();
            for s in live {
                if s.wal().due().is_some_and(|at| at <= Instant::now()) {
                    // Still due after an error; the fuse bounds the WAL meanwhile.
                    let failed = s.passive().err();
                    s.passive_failed(failed);
                }
                next = next.into_iter().chain(s.wal().due()).min();
            }
            if !self.bell.wait(next) {
                return;
            }
        }
    }
}

impl Storage for SqliteStorage {
    type Tenant = SqliteTenant;

    fn open(&self, t: TenantId) -> Result<SqliteTenant, StoreError> {
        Ok(SqliteTenant {
            shared: self.inner.open(t)?,
            tenant: t,
            outbox_writer: self.inner.outbox_writer.clone(),
        })
    }

    fn create_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        let dir = self.inner.dir(t);
        if dir.join("main.db").exists() {
            return Err(StoreError::AlreadyExists);
        }
        // Built aside and renamed into place, so a crash never leaves a
        // half-created tenant; `new` removes the leftovers. The files, the
        // directory's entries and then `tenants/` are synced before `Ok`.
        let nanos = jiff::Timestamp::now().as_nanosecond();
        let tmp = self.inner.tenants.join(format!(".{t}.{nanos}{TMP_SUFFIX}"));
        let built = (|| {
            fs::create_dir(&tmp)?;
            let mut c = connect_new(&tmp.join("main.db"), "NORMAL", TENANT_AUTOCHECKPOINT)?;
            migrate(&mut c, MAIN_MIGRATIONS)?;
            checkpoint_close(c)?;
            // Synced inside.
            Outbox::create(&tmp.join("outbox.db"))?;
            sync_dir(&tmp)?;
            // Replaces a missing or empty directory; a non-empty one is a tenant.
            fs::rename(&tmp, &dir).map_err(|e| match e.kind() {
                std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::AlreadyExists => {
                    Error(StoreError::AlreadyExists)
                }
                _ => Error(StoreError::Io(e)),
            })?;
            sync_dir(&self.inner.tenants)?;
            Ok::<_, Error>(())
        })();
        if built.is_err() {
            let _ = fs::remove_dir_all(&tmp);
        }
        self.inner.faults.note(
            Place::Creation,
            built.as_ref().map_err(|e| &e.0),
            true,
            || true,
        );
        Ok(built?)
    }

    fn delete_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        {
            let mut o = self.inner.open_mut();
            o.lru.remove(&t);
            o.live.remove(&t);
            o.wals.remove(&t);
        }
        // Renamed aside first, so the tenant goes at once: a half-deleted
        // directory would look like a tenant that lost its outbox. `new`
        // removes what a crash leaves. Handles still held elsewhere keep
        // working on the unlinked files until dropped.
        let tenants = &self.inner.tenants;
        let nanos = jiff::Timestamp::now().as_nanosecond();
        let tmp = tenants.join(format!(".{t}.{nanos}{TMP_SUFFIX}"));
        match fs::rename(self.inner.dir(t), &tmp) {
            Ok(()) => sync_dir(tenants).map_err(StoreError::Io)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
        self.inner.faults.forget(t);
        // Also what an earlier call renamed and failed to remove.
        let mut found = false;
        for e in fs::read_dir(tenants).map_err(StoreError::Io)? {
            let e = e.map_err(StoreError::Io)?;
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&format!(".{t}.")) && name.ends_with(TMP_SUFFIX) {
                fs::remove_dir_all(e.path()).map_err(StoreError::Io)?;
                found = true;
            }
        }
        if found {
            Ok(())
        } else {
            Err(StoreError::NotFound)
        }
    }

    fn backup(&self, t: TenantId, dest: &Path) -> Result<BackupInfo, StoreError> {
        if fs::read_dir(dest).map_err(StoreError::Io)?.next().is_some() {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::DirectoryNotEmpty,
                "backup destination is not empty",
            )));
        }
        // Straight from the files: a backup does not evict an open tenant from the LRU.
        let dir = self.inner.dir(t);
        if !dir.join("main.db").exists() {
            return Err(StoreError::NotFound);
        }
        let mut info = BackupInfo {
            files: Vec::new(),
            bytes: 0,
            head: Seq(0),
        };
        // Order is fixed (plan 3.2): main.db first, then outbox.db (phase 3).
        for name in ["main.db", "outbox.db"] {
            let src = dir.join(name);
            let out = dest.join(name);
            if name == "outbox.db" && !src.try_exists().map_err(StoreError::Io)? {
                // A tenant from before phase 3 that was not opened since has
                // none: nothing was accepted for it, which an empty one says.
                let left = crate::left_behind(&src).map_err(StoreError::Io)?;
                if !left.is_empty() || !never_had_outbox(&dest.join("main.db"))? {
                    return Err(StoreError::Corrupt(format!(
                        "{} was lost: it is missing",
                        src.display()
                    )));
                }
                Outbox::create(&out)?;
            } else {
                let dst = snapshot(&src, &out)?;
                if name == "main.db" {
                    info.head = crate::tenant::head(&dst)?;
                }
            }
            info.bytes += fs::metadata(&out).map_err(StoreError::Io)?.len();
            info.files.push(out);
        }
        // Projection reads the outbox, so main.db is never ahead of one that
        // was not lost: an earlier version put an empty one in its place.
        let projected = projected(&dest.join("main.db"))?;
        let applied = Outbox::read_meta(&dest.join("outbox.db"))?.applied;
        if projected > applied {
            return Err(StoreError::Corrupt(format!(
                "{} was lost: main.db holds mutations up to position {projected}, the outbox up \
                 to {applied}",
                dir.join("outbox.db").display()
            )));
        }
        Ok(info)
    }
}

/// Copies `src` to `out` through the backup API in one step: the source read
/// transaction is a consistent snapshot while writers go on (WAL), and a step
/// covering all pages cannot be restarted by their commits.
/// `out` is created new and private (`0600`) before SQLite opens it.
fn snapshot(src: &Path, out: &Path) -> Result<Connection> {
    let from = open_existing(src)?;
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(out).map_err(StoreError::Io)?;
    let mut to = Connection::open(out)?;
    {
        let b = Backup::new(&from, &mut to)?;
        let deadline = Instant::now() + BACKUP_BUSY;
        loop {
            match b.step(-1)? {
                StepResult::Done => break,
                _ if Instant::now() >= deadline => return Err(StoreError::Busy.into()),
                // Busy or locked: wait and retry.
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
    Ok(to)
}

/// Opens an existing file without changing it (no create, no pragmas besides the timeout).
fn open_existing(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(BUSY_TIMEOUT)?;
    Ok(c)
}

/// Handle to one tenant (`main.db`). Cheap to clone through [`Storage::open`];
/// all handles of a tenant share one writer connection and a pool of readers.
pub struct SqliteTenant {
    pub(crate) shared: Arc<Shared>,
    pub(crate) tenant: TenantId,
    /// Shared with the storage: read at each call (see [`SqliteStorage::set_outbox_writer`]).
    pub(crate) outbox_writer: Arc<Mutex<Option<OutboxWriter>>>,
}

impl SqliteTenant {
    /// Longest time a read of this process waited for a WAL reset since the
    /// tenant was opened. Not part of `StoreStats` (a model type).
    pub fn gate_wait_max(&self) -> Duration {
        Duration::from_micros(self.shared.gate.wait_max_us.load(Ordering::Relaxed))
    }

    /// `PASSIVE` checkpoints run beside the writer since the tenant was
    /// opened. Not part of `StoreStats` (a model type).
    pub fn passive_checkpoints(&self) -> u64 {
        self.shared.stats.passives.load(Ordering::Relaxed)
    }
}

pub(crate) struct Shared {
    dir: PathBuf,
    tenant: TenantId,
    faults: Arc<TenantFaults>,
    main: PathBuf,
    wal_path: PathBuf,
    wal: Arc<Mutex<Wal>>,
    bell: Arc<Bell>,
    writer: Mutex<Writer>,
    readers: Mutex<Vec<Connection>>,
    /// `outbox.db` for reading, opened by the first read.
    outbox: Mutex<Option<Outbox>>,
    gate: Gate,
    pub(crate) stats: Stats,
}

/// Lets the WAL reset drain this process's readers of a tenant.
#[derive(Default)]
struct Gate {
    /// Running reads, whether a reset is draining them, and whether a reset
    /// is running at all (which keeps out only the background PASSIVE).
    state: Mutex<(usize, bool, bool)>,
    changed: Condvar,
    /// Longest time a read waited for a reset, in microseconds.
    wait_max_us: AtomicU64,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, (usize, bool, bool)> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `passive`: a PASSIVE holds the checkpoint lock, which would fail a
    /// running reset at once, so it also waits for the reset to end.
    fn enter(&self, passive: bool) -> GateRead<'_> {
        let mut s = self.lock();
        let blocked = |s: &mut (usize, bool, bool)| s.1 || (passive && s.2);
        if blocked(&mut s) {
            let start = Instant::now();
            s = self
                .changed
                .wait_while(s, blocked)
                .unwrap_or_else(|p| p.into_inner());
            if !passive {
                let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.wait_max_us.fetch_max(us, Ordering::Relaxed);
            }
        }
        s.0 += 1;
        GateRead(self)
    }

    /// Stops new reads and waits up to `wait` for running ones. `None` if
    /// they did not finish (reads are let go again).
    fn drain(&self, wait: Duration) -> Option<GateDrain<'_>> {
        let mut s = self.lock();
        if s.2 {
            return None;
        }
        (s.1, s.2) = (true, true);
        let (mut s, _) = self
            .changed
            .wait_timeout_while(s, wait, |s| s.0 > 0)
            .unwrap_or_else(|p| p.into_inner());
        if s.0 == 0 {
            return Some(GateDrain(self));
        }
        (s.1, s.2) = (false, false);
        self.changed.notify_all();
        None
    }
}

struct GateRead<'a>(&'a Gate);

impl Drop for GateRead<'_> {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.0 -= 1;
        if s.0 == 0 {
            self.0.changed.notify_all();
        }
    }
}

struct GateDrain<'a>(&'a Gate);

impl GateDrain<'_> {
    /// Lets reads in again; the background PASSIVE stays out until drop.
    fn let_reads_in(&self) {
        self.0.lock().1 = false;
        self.0.changed.notify_all();
    }
}

impl Drop for GateDrain<'_> {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        (s.1, s.2) = (false, false);
        self.0.changed.notify_all();
    }
}

struct Writer {
    conn: Connection,
    /// No reset before this instant unless the WAL reaches this size.
    next_reset: (Instant, u64),
    /// Whether the WAL is written ahead: not where nothing is gained, nor
    /// after it failed once.
    ahead: bool,
}

/// Checkpoint metrics since the tenant was opened (phase-0 condition 8).
#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) wal_max: AtomicU64,
    pub(crate) truncates: AtomicU64,
    pub(crate) truncate_max_us: AtomicU64,
    pub(crate) reset_failures: AtomicU64,
    passives: AtomicU64,
    /// Whether the last background PASSIVE failed.
    passive_failing: AtomicBool,
}

fn lock_wal(wal: &Mutex<Wal>) -> MutexGuard<'_, Wal> {
    wal.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    /// Opens and, if older, migrates a tenant file. The caller has checked
    /// that it is not newer ([`Inner::supported`]). What its WAL holds waits
    /// for a checkpoint since `since`.
    fn open(
        dir: &Path,
        (tenant, faults): (TenantId, Arc<TenantFaults>),
        bell: Arc<Bell>,
        since: Instant,
        checkpoint_after: Duration,
        ahead_everywhere: bool,
    ) -> Result<Self> {
        let main = dir.join("main.db");
        if !main.exists() {
            return Err(StoreError::NotFound.into());
        }
        // FULL: SQLite syncs the WAL before readers see a commit, so nothing a
        // client saw (ids, journal seqs, entities its writes name) is lost to
        // a power loss.
        let mut conn = connect(&main, "FULL", TENANT_AUTOCHECKPOINT)?;
        migrate(&mut conn, MAIN_MIGRATIONS)?;
        let wal_path = dir.join("main.db-wal");
        let size = wal_end(&conn)?;
        let ahead = ahead_everywhere || gains_from_ahead(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            tenant,
            faults,
            main,
            wal_path,
            wal: Arc::new(Mutex::new(Wal::found(since, size, checkpoint_after))),
            bell,
            writer: Mutex::new(Writer {
                conn,
                next_reset: (Instant::now(), 0),
                ahead,
            }),
            readers: Mutex::default(),
            outbox: Mutex::default(),
            gate: Gate::default(),
            stats: Stats::default(),
        })
    }

    /// Runs `f` on a read connection of the tenant's `outbox.db`, opening it
    /// on first use.
    pub(crate) fn outbox<T>(
        &self,
        f: impl FnOnce(&Outbox) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut o = self.outbox.lock().unwrap_or_else(|p| p.into_inner());
        let o = match &*o {
            Some(o) => o,
            None => o.insert(Outbox::open_reader(&self.dir.join("outbox.db"))?),
        };
        f(o)
    }

    pub(crate) fn wal_size(&self) -> u64 {
        let size = fs::metadata(&self.wal_path).map_or(0, |m| m.len());
        self.stats.wal_max.fetch_max(size, Ordering::Relaxed);
        size
    }

    fn wal(&self) -> MutexGuard<'_, Wal> {
        lock_wal(&self.wal)
    }

    pub(crate) fn main_size(&self) -> u64 {
        fs::metadata(&self.main).map_or(0, |m| m.len())
    }

    fn reader(&self) -> Result<Connection> {
        let idle = self.readers.lock().unwrap_or_else(|p| p.into_inner()).pop();
        match idle {
            Some(c) => Ok(c),
            None => connect(&self.main, "NORMAL", TENANT_AUTOCHECKPOINT),
        }
    }

    fn put_reader(&self, c: Connection) {
        let mut idle = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        if idle.len() < IDLE_READERS {
            idle.push(c);
        }
    }

    /// Runs `f` in one short read transaction (a consistent snapshot).
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let _read = self.gate.enter(false);
        let mut c = self.reader()?;
        let r = {
            let tx = c.transaction()?;
            f(&tx)
        };
        self.put_reader(c);
        r
    }

    /// Runs `f` in one `BEGIN IMMEDIATE` transaction on the writer connection
    /// (`synchronous=FULL`: durable, with every transaction before it, once it
    /// returns), then resets the WAL if it grew past the hard limit.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let before = w.conn.total_changes();
        let r = (|| -> Result<T> {
            let tx = w
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let r = f(&tx)?;
            tx.commit()?;
            Ok(r)
        })();
        let wrote = w.conn.total_changes() != before;
        self.note(
            Place::Main(self.tenant),
            r.as_ref().map_err(|e| &e.0),
            wrote,
        );
        let r = r?;
        let len = self.wal_size();
        // The page is committed, so nothing below fails it.
        let size = wal_end(&w.conn).unwrap_or_else(|e| {
            tracing::warn!(error = %Chain(&e.0), dir = %self.dir.display(), "WAL taken for full");
            len
        });
        if self.wal().committed(Instant::now(), size) {
            // The commit is in the WAL and the checkpointer does not know.
            #[cfg(feature = "crash-points")]
            crate::crash::point("checkpoint-ring", true);
            self.bell.ring();
        }
        if size >= wal_hard() && (Instant::now() >= w.next_reset.0 || size >= w.next_reset.1) {
            // A failed reset only delays the next one.
            if let Err(e) = self.truncate(&mut w, size) {
                tracing::warn!(error = %Chain(&e.0), dir = %self.dir.display(), "WAL reset failed");
            }
        } else if w.ahead
            && let Err(e) = write_ahead(&self.wal_path, len, size)
        {
            // Without room ahead the next commits are only slower.
            w.ahead = false;
            tracing::warn!(error = %e, dir = %self.dir.display(), "WAL not written ahead");
        }
        Ok(r)
    }

    /// Keeps what a write of one of the tenant's files found.
    pub(crate) fn note<T>(&self, place: Place, r: Result<T, &StoreError>, wrote: bool) {
        self.faults.note(place, r, wrote, || self.main.exists());
    }

    fn truncate(&self, w: &mut Writer, size: u64) -> Result<()> {
        // Copy what readers allow while they still run; busy (a background
        // PASSIVE) only leaves more for the TRUNCATE.
        let _ = w
            .conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
        let start = Instant::now();
        let r: rusqlite::Result<i64> = match self.gate.drain(CKPT_WAIT) {
            Some(drain) => {
                // The old snapshots are gone and the writer adds no frames
                // meanwhile, so new reads need not wait for the fsyncs.
                drain.let_reads_in();
                // Readers outside the gate (a backup) get the same bounded wait.
                w.conn.busy_timeout(CKPT_WAIT)?;
                // The kill lands with the drain held and the WAL not yet reset.
                #[cfg(feature = "crash-points")]
                crate::crash::point("truncate", true);
                let r = w
                    .conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0));
                w.conn.busy_timeout(BUSY_TIMEOUT)?;
                r
            }
            None => Ok(1),
        };
        let micros = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.stats
            .truncate_max_us
            .fetch_max(micros, Ordering::Relaxed);
        let reset = match r {
            Ok(busy) => Ok(busy == 0),
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        };
        if let Ok(true) = reset {
            self.stats.truncates.fetch_add(1, Ordering::Relaxed);
            w.next_reset = (Instant::now(), 0);
        } else {
            // Busy or an error: either way back off instead of retrying every page.
            self.stats.reset_failures.fetch_add(1, Ordering::Relaxed);
            w.next_reset = (Instant::now() + RESET_BACKOFF, size + RESET_BACKOFF_GROWTH);
        }
        reset?;
        Ok(())
    }

    fn passive(&self) -> Result<()> {
        let _read = self.gate.enter(true);
        // Before the checkpoint: a commit during it counts as not moved.
        let seen = self.wal().commits();
        #[cfg(feature = "crash-points")]
        crate::crash::point("checkpoint-start", true);
        let all = (|| -> Result<bool> {
            let c = self.reader()?;
            let all = c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                let (busy, log, moved): (i64, i64, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                Ok(busy == 0 && log == moved)
            });
            self.put_reader(c);
            Ok(all?)
        })();
        #[cfg(feature = "crash-points")]
        if let Ok(true) = all {
            crate::crash::point("checkpoint-moved", true);
        }
        self.stats.passives.fetch_add(1, Ordering::Relaxed);
        let moved = matches!(all, Ok(true));
        self.wal().passed(Instant::now(), seen, moved);
        all.map(drop)
    }

    /// Logs the first of a row of failed background checkpoints.
    fn passive_failed(&self, e: Option<Error>) {
        let failing = &self.stats.passive_failing;
        if !failing.swap(e.is_some(), Ordering::Relaxed)
            && let Some(e) = e
        {
            tracing::warn!(error = %Chain(&e.0), dir = %self.dir.display(), "WAL checkpoint failed");
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if !self.wal().kept_at_close() {
            return;
        }
        // The last connection to close decides, so each is told.
        let writer = self.writer.get_mut().unwrap_or_else(|p| p.into_inner());
        // Whoever holds the lock has the tenant open, and cuts the file at its own close.
        let cut = writer
            .conn
            .busy_timeout(Duration::ZERO)
            .map_err(Error::from)
            .and_then(|()| cut_to_frames(&writer.conn, &self.wal_path));
        if let Err(e) = cut {
            tracing::warn!(error = %Chain(&e.0), dir = %self.dir.display(), "WAL not cut at close");
        }
        let readers = self.readers.get_mut().unwrap_or_else(|p| p.into_inner());
        for c in std::iter::once(&writer.conn).chain(readers.iter()) {
            if let Err(e) = c.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true) {
                tracing::warn!(error = %e, dir = %self.dir.display(), "closing checkpoints the WAL");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_tenant_is_remembered_only_for_the_wal_it_kept() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStorage::new(d.path(), 1).unwrap();
        let [moved, grown, kept, last] = [1, 2, 3, 4].map(TenantId::from_u128);
        // The cache holds one tenant: each open closes the one before.
        let open = |t| {
            s.create_tenant(t).unwrap();
            s.inner.open(t).map_err(|e| e.0).unwrap()
        };
        let commit = |shared: &Shared, sql: &str| {
            let r = shared.write(|tx| Ok(tx.execute_batch(sql)?));
            r.map_err(|e| e.0).unwrap();
        };
        let small = "PRAGMA user_version = user_version";

        let shared = open(moved);
        commit(&shared, small);
        shared.passive().map_err(|e| e.0).unwrap();
        assert!(shared.wal().due().is_none());
        drop(shared);
        commit(
            &open(grown),
            "CREATE TABLE big (b); INSERT INTO big VALUES (zeroblob(1 << 20))",
        );
        commit(&open(kept), small);
        open(last);
        // Purges `kept`, which `open(last)` closed.
        s.inner.open_mut().forget_closed();

        let o = s.inner.open_mut();
        let mut wals: Vec<_> = o.wals.keys().copied().collect();
        wals.sort();
        assert_eq!(wals, [kept, last]);
    }

    /// No clock runs here: the checkpoint stays due at the same instant.
    #[test]
    fn a_close_and_a_new_open_do_not_put_a_checkpoint_off() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStorage::new(d.path(), 1).unwrap();
        let [t, other] = [1, 2].map(TenantId::from_u128);
        s.create_tenant(t).unwrap();
        s.create_tenant(other).unwrap();
        let commit = |shared: &Shared| {
            let r = shared.write(|tx| Ok(tx.execute_batch("PRAGMA user_version = user_version")?));
            r.map_err(|e| e.0).unwrap();
        };
        let open = |t| s.inner.open(t).map_err(|e| e.0).unwrap();

        let first = open(t);
        commit(&first);
        let due = first.wal().due();
        assert!(due.is_some());
        let closed = Arc::downgrade(&first);
        drop(first);
        // The cache holds one tenant.
        open(other);
        assert_eq!(closed.strong_count(), 0);

        let again = open(t);
        assert_eq!(again.wal().due(), due);
        commit(&again);
        assert_eq!(again.wal().due(), due);
    }
}
