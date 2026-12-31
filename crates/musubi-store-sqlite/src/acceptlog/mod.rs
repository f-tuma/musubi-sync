//! The node's shared accept log (docs/plan/phase3.md, chapter 3): a plain
//! append-only file per segment with group commit. A command is acknowledged
//! only after the `fdatasync` that covers its batch returned Ok.
//!
//! ```text
//! <dir>/.lock                       flock, held while the log is open
//! <dir>/seg-<first_pos:020>.log     segment header, data and commit records
//! ```
//!
//! One writer thread appends, sequentially: write `W(N+1)` = commit record
//! `C(N)` + the records of batch N+1 in one `write`, then one `fdatasync`. `C`
//! serves recovery only ([`recover`]); no acknowledgement waits for it. When no
//! command arrives within `commit_idle` after a batch, `C` is written on its own
//! (idle flush). A full or old segment is sealed with its `C` and followed by a
//! new one. On ext4 and XFS the active segment is longer than its records: the
//! writer keeps zeros ([`ROOM`]) behind them, which the next writes overwrite.
//! A command submitted for later ([`AcceptLog::submit_later`]) stays
//! in memory with its position reserved: it is written and synced with the next
//! command somebody waits for, after `later` at the latest, and at the close.
//! Nothing after it is written before it. Any `write` (a short one included) or
//! `fdatasync` error is fatal: the log stops accepting and every unacknowledged
//! command gets an error, because a retried write would leave garbage behind
//! later valid writes.

mod accept;
mod applier;
mod format;
mod lru;
mod recover;
mod restore;
mod segment;
mod slots;
mod start;
#[cfg(test)]
mod tail_scan;
#[cfg(test)]
mod tests;
mod writer;

use std::fs::{File, TryLockError};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use musubi_model::error::StoreError;
use musubi_model::store::{Cmd, CmdKind, Pos};
use musubi_model::{Chain, TenantId};

use crate::LockFile;
use crate::outbox::OutboxStep;

#[cfg(feature = "crash-points")]
pub use accept::Hold;
pub use accept::{
    Accepted, Acceptor, AcceptorOptions, Clock, DEDUP_WINDOW, HoldAt, OPEN_OUTBOXES, OnApplied,
};
pub use applier::WAITING_OUTBOXES;
use format::MAX_BATCH_BYTES;
pub use recover::Record;
use recover::Recovered;
pub(crate) use recover::list_segments;
pub(crate) use restore::log_keys;
pub use restore::{RESTORE_GAP, Restore, RestoreMarker, log_head, restore_log};
pub use segment::ROOM;
use writer::Writer;

/// Default segment size limit (plan 3.3).
pub const SEGMENT_BYTES: u64 = 64 << 20;
/// Default segment age limit (plan 3.3).
pub const SEGMENT_AGE: Duration = Duration::from_secs(3600);
/// Default group window before an idle flush (plan 3.1).
// shortcut: 1 ms is the plan's unmeasured default; Z4 sets it from measurements.
pub const COMMIT_IDLE: Duration = Duration::from_millis(1);
/// Default longest time a command submitted for later is held in memory. It
/// spans the gap between the writes of a busy node, and keeps what waits for
/// the log's end (dropped tombstones, pruning) from waiting long.
pub const LATER: Duration = Duration::from_secs(1);

/// Why the accept log stopped a start or a command. Every variant but
/// [`AcceptLogError::TooLarge`] means the log is not usable as it is.
#[derive(Debug, thiserror::Error)]
pub enum AcceptLogError {
    /// Reading, writing or syncing failed.
    #[error("accept log i/o: {0}")]
    Io(#[from] io::Error),
    /// Another process holds `<dir>/.lock`.
    #[error("accept log {0} is in use (lock held)")]
    Locked(PathBuf),
    /// A segment belongs to another log.
    #[error("segment {segment} belongs to log {found:016x}, expected {expected:016x}")]
    ForeignLog {
        /// The segment file.
        segment: PathBuf,
        /// What the segment has.
        found: u64,
        /// What recovery expected.
        expected: u64,
    },
    /// A segment of a format version this binary does not know.
    #[error("segment {segment} has format version {version}")]
    Version {
        /// The segment file.
        segment: PathBuf,
        /// The version in the header.
        version: u32,
    },
    /// Segments do not continue each other by position.
    #[error("segment {segment} starts at position {found}, expected {expected}")]
    Gap {
        /// The segment file.
        segment: PathBuf,
        /// What the segment has.
        found: u64,
        /// What recovery expected.
        expected: u64,
    },
    /// A segment other than the last is damaged, unsealed or has a bad header.
    #[error("segment {segment} damaged at offset {offset}: {what}")]
    DamagedSegment {
        /// The segment file.
        segment: PathBuf,
        /// Byte offset in the segment.
        offset: u64,
        /// What is wrong.
        what: String,
    },
    /// Damage inside data that was durable and acknowledged.
    #[error("acknowledged batch damaged in {segment} at offset {offset}: {what}")]
    DamagedAckedBatch {
        /// The segment file.
        segment: PathBuf,
        /// Byte offset in the segment.
        offset: u64,
        /// What is wrong.
        what: String,
    },
    /// More bytes after the cut point than one unfinished write leaves.
    #[error("{bytes} bytes after the cut point in {segment}, more than one write")]
    TailTooLong {
        /// The segment file.
        segment: PathBuf,
        /// Bytes after the cut point.
        bytes: u64,
    },
    /// A command too large for one batch, or an idempotency key over 65535 bytes.
    #[error("command of {0} bytes does not fit a batch")]
    TooLarge(usize),
    /// The writer stopped after a fatal error (or the log was closed); nothing
    /// more is accepted.
    #[error("accept log stopped: {0}")]
    Failed(String),
    /// An outbox or `control.db` failed.
    #[error("accept log store: {0}")]
    Store(#[from] musubi_model::error::StoreError),
    /// `control.db` has no `meta.accept_log_id`, but the log directory has segments.
    #[error("accept log {0} exists, but control.db does not name it")]
    UnnamedLog(PathBuf),
    /// A tenant's outbox applied more than the log holds (plan 3.2 point 6).
    #[error("outbox of tenant {tenant} applied position {applied}, the log ends at {head}")]
    OutboxAheadOfLog {
        /// The tenant.
        tenant: musubi_model::TenantId,
        /// Its `meta.applied`.
        applied: u64,
        /// The log's head.
        head: u64,
    },
    /// The log ends below the node's restore marker (plan 3.2 point 6, 3.5).
    #[error("the log ends at {head}, below the restore marker {restored_at_pos}")]
    LogBehindRestore {
        /// The log's head.
        head: u64,
        /// `meta.restored_at_pos` of `control.db`.
        restored_at_pos: u64,
    },
    /// The next position would not follow the log's head (plan 3.2 point 8).
    #[error("next position {next} does not follow the log head {head}")]
    PositionInvariant {
        /// `max(head, restored_at_pos, applied of all outboxes) + 1`.
        next: u64,
        /// The log's head.
        head: u64,
    },
    /// A record above the restore marker belongs to a tenant `control.db`
    /// neither has nor has as deleted.
    #[error("record {pos} belongs to unknown tenant {tenant}")]
    UnknownTenant {
        /// The tenant.
        tenant: musubi_model::TenantId,
        /// The record's position (0 for a new command).
        pos: u64,
    },
    /// An idempotency key taken twice by records the tenant has not applied.
    #[error("tenant {tenant}: idempotency key {key:?} at positions {first} and {second}")]
    DuplicateIdemKey {
        /// The tenant.
        tenant: musubi_model::TenantId,
        /// The key.
        key: String,
        /// The earlier position.
        first: u64,
        /// The later position.
        second: u64,
    },
    /// A tenant's outbox applied less than the position before the oldest
    /// segment: records it lacks are gone (plan 3.2 point 6).
    #[error("outbox of tenant {tenant} applied position {applied}, the log starts at {first}")]
    OutboxBehindLog {
        /// The tenant.
        tenant: musubi_model::TenantId,
        /// Its `meta.applied`.
        applied: u64,
        /// First position of the oldest segment.
        first: u64,
    },
    /// The idempotency key holds a mutation with another request hash (`422 idempotency_key_reused`).
    #[error("idempotency key reused by position {} with another request", pos.0)]
    IdemKeyReused {
        /// Position of the mutation holding the key.
        pos: Pos,
    },
    /// The idempotency key belongs to a mutation a restore lost (`410 lost_in_restore`).
    #[error("idempotency key of position {}, lost in a restore", pos.0)]
    LostInRestore {
        /// Position of the lost mutation.
        pos: Pos,
    },
    /// The log ends below what the backup or a restored outbox already has (plan 3.5).
    #[error(
        "the log ends at {head}, below position {needed} of the backup; pass --discard-log to set it aside"
    )]
    LogBehindBackup {
        /// The log's head.
        head: u64,
        /// `max(backup_log_head, applied of the restored outboxes)`.
        needed: u64,
    },
}

/// How to open a log.
#[derive(Debug, Clone)]
pub struct Options {
    /// The log directory (default `<data>/accept-log/`).
    pub dir: PathBuf,
    /// The log's id (`meta.accept_log_id` in `control.db`); every segment must carry it.
    pub log_id: u64,
    /// First position of a log created empty.
    pub first_pos: Pos,
    /// Rotate once the segment reaches this size.
    pub segment_bytes: u64,
    /// Rotate once the segment is this old (and has a batch).
    pub segment_age: Duration,
    /// Idle time after a batch before its commit record is written on its own.
    pub commit_idle: Duration,
    /// Longest time a command submitted for later is held in memory.
    pub later: Duration,
    /// Bytes of zeros kept behind the last record; `None` lets the file system
    /// decide: [`ROOM`] on ext4 and XFS, 0 elsewhere (tests set it).
    pub room: Option<u64>,
    /// Injected failures (tests).
    #[cfg(feature = "crash-points")]
    pub inject: Inject,
}

impl Options {
    /// Defaults of the plan for a log in `dir` with id `log_id`, starting at position 1.
    pub fn new(dir: impl Into<PathBuf>, log_id: u64) -> Self {
        Options {
            dir: dir.into(),
            log_id,
            first_pos: Pos(1),
            segment_bytes: SEGMENT_BYTES,
            segment_age: SEGMENT_AGE,
            commit_idle: COMMIT_IDLE,
            later: LATER,
            room: None,
            #[cfg(feature = "crash-points")]
            inject: Inject::default(),
        }
    }
}

/// A fresh random id for a log or segment.
pub fn random_id() -> io::Result<u64> {
    let mut b = [0u8; 8];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

/// Failures injected into the n-th (1-based) `write` or `fdatasync` of an open
/// log, recovery included.
#[cfg(feature = "crash-points")]
#[derive(Debug, Clone, Default)]
pub struct Inject {
    /// That write puts only half of its bytes into the file, then fails.
    pub short_write: Option<u64>,
    /// That `fdatasync` fails.
    pub fail_sync: Option<u64>,
    /// No room fits on the disk but this many bytes of it.
    pub disk_full: Option<usize>,
}

/// What the log did, in order, for tests (feature `crash-points`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// `fdatasync` of a segment.
    Sync(SyncKind),
    /// `fsync` of the log directory.
    DirSync,
    /// Recovery cut the last segment.
    Truncate,
    /// A segment was deleted.
    Unlink,
    /// A batch of this many records is durable; recorded before its replies
    /// go out.
    Acked(usize),
    /// What recovery found at the end of the log, before it cut anything.
    #[cfg(feature = "crash-points")]
    Tail(TailState),
}

/// The end of the log as recovery finds it: the rows of the table in
/// docs/plan/phase3.md 3.2 that keep the log. Those that stop the start are
/// errors. Zeros up to the end of the file, the room, count as nothing behind.
/// The power-loss test counts them (feature `crash-points`).
#[cfg(feature = "crash-points")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TailState {
    /// No segment, or the last batch with its commit record and nothing behind.
    Sealed,
    /// The last batch intact, its commit record missing, nothing behind it.
    NoCommit,
    /// The last batch intact without its commit record, then bytes that are
    /// no valid record: a torn `C(N)` at the start of the last write or garbage.
    /// Cut behind the batch.
    TornAfterBatch,
    /// A valid standalone `C(N)` (idle flush), then a torn write: cut behind batch N.
    CommitThenTornWrite,
    /// A valid `C(N)` at the start of a write whose batch is incomplete or
    /// damaged: both cut, batch N kept.
    CommitThenPartialBatch,
    /// No complete batch in the last segment: it is replaced by an empty one.
    NoBatch,
    /// A torn header on the last segment: it is replaced by an empty one.
    TornHeader,
}

/// Which write an `fdatasync` covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    /// A batch, with the commit record of the one before it.
    Batch,
    /// A commit record on its own after `commit_idle`.
    Idle,
    /// The commit record that seals a segment (rotation, recovery, close).
    Seal,
    /// A new segment's header, with the room behind it.
    Header,
    /// Room added behind the records.
    Room,
}

/// Test instrumentation; empty without the `crash-points` feature.
#[derive(Default)]
struct Probe {
    #[cfg(feature = "crash-points")]
    events: Mutex<Vec<Event>>,
    #[cfg(feature = "crash-points")]
    inject: Inject,
    #[cfg(feature = "crash-points")]
    counts: Mutex<(u64, u64)>,
}

impl Probe {
    #[cfg(feature = "crash-points")]
    fn new(o: &Options) -> Self {
        Probe {
            inject: o.inject.clone(),
            ..Probe::default()
        }
    }

    #[cfg(not(feature = "crash-points"))]
    fn new(_: &Options) -> Self {
        Probe::default()
    }

    fn event(&self, _e: Event) {
        #[cfg(feature = "crash-points")]
        self.events.lock().expect("probe").push(_e);
    }

    fn point(&self, _name: &str) {
        #[cfg(feature = "crash-points")]
        crate::crash::point(_name, true);
    }

    /// Bytes of `buf` the next write puts into the file before failing, if injected.
    fn short_write(&self, _len: usize) -> Option<usize> {
        #[cfg(feature = "crash-points")]
        {
            let mut c = self.counts.lock().expect("probe");
            c.0 += 1;
            if self.inject.short_write == Some(c.0) {
                return Some(_len / 2);
            }
        }
        None
    }

    /// Bytes the disk still takes when room is added, if injected.
    fn disk_full(&self) -> Option<usize> {
        #[cfg(feature = "crash-points")]
        return self.inject.disk_full;
        #[cfg(not(feature = "crash-points"))]
        None
    }

    fn fail_sync(&self) -> bool {
        #[cfg(feature = "crash-points")]
        {
            let mut c = self.counts.lock().expect("probe");
            c.1 += 1;
            if self.inject.fail_sync == Some(c.1) {
                return true;
            }
        }
        false
    }
}

/// Writes `buf` at `at` with exactly one `write` call; a short write is an error.
fn write_once(f: &File, buf: &[u8], at: u64, probe: &Probe) -> io::Result<()> {
    if let Some(n) = probe.short_write(buf.len()) {
        f.write_all_at(&buf[..n], at)?;
        return Err(io::Error::other("injected short write"));
    }
    let n = f.write_at(buf, at)?;
    if n != buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("short write: {n} of {} bytes", buf.len()),
        ));
    }
    Ok(())
}

fn sync(f: &File, kind: SyncKind, probe: &Probe) -> io::Result<()> {
    if probe.fail_sync() {
        return Err(io::Error::other("injected fdatasync failure"));
    }
    if kind == SyncKind::Seal {
        // The end of the file changed, and the next segment relies on it.
        f.sync_all()?;
    } else {
        f.sync_data()?;
    }
    probe.event(Event::Sync(kind));
    Ok(())
}

fn sync_dir(dir: &Path, probe: &Probe) -> io::Result<()> {
    crate::sync_dir(dir)?;
    probe.event(Event::DirSync);
    Ok(())
}

/// The open accept log. Dropping it closes it like [`AcceptLog::close`] and
/// logs a close error.
pub struct AcceptLog {
    shared: Arc<Shared>,
    /// [`Options::later`].
    later: Duration,
    writer: Option<JoinHandle<Result<(), AcceptLogError>>>,
    _lock: LockFile,
}

struct Shared {
    front: Mutex<Front>,
    /// Signalled when `Front::acked` grows or the writer fails.
    acked_cv: Condvar,
    probe: Probe,
    /// Why the applier stopped, set before it drops its feed.
    applier_error: Mutex<Option<String>>,
}

struct Front {
    /// Position of the next submitted command.
    next: u64,
    /// Last position whose batch is durable.
    acked: u64,
    /// `None` once closed or failed.
    tx: Option<Sender<Req>>,
    failed: Option<String>,
}

struct Req {
    pos: u64,
    cmd: Cmd,
    size: usize,
    /// `None` for a command its caller waits for; otherwise it may be held
    /// until then.
    write_by: Option<Instant>,
    reply: SyncSender<Result<(), String>>,
}

/// A command handed to the writer, with its reserved position.
#[must_use = "a command is acknowledged only once wait returns Ok"]
pub struct Ticket {
    pos: Pos,
    rx: Receiver<Result<(), String>>,
    shared: Arc<Shared>,
}

impl Ticket {
    /// The position reserved for the command. It is acknowledged only once
    /// [`Ticket::wait`] returns Ok.
    pub fn pos(&self) -> Pos {
        self.pos
    }

    /// Blocks until the `fdatasync` covering the command's batch returned:
    /// Ok with its position, or the writer's fatal error.
    pub fn wait(self) -> Result<Pos, AcceptLogError> {
        match self.rx.recv() {
            Ok(Ok(())) => Ok(self.pos),
            Ok(Err(e)) => Err(AcceptLogError::Failed(e)),
            Err(_) => Err(AcceptLogError::Failed(
                self.shared
                    .front()
                    .failed
                    .clone()
                    .unwrap_or_else(|| "writer stopped".into()),
            )),
        }
    }
}

impl Shared {
    fn front(&self) -> MutexGuard<'_, Front> {
        self.front.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The error of a feed to the applier that found it stopped, with its cause.
    fn applier_stopped(&self) -> AcceptLogError {
        let cause = self.applier_error.lock().unwrap_or_else(|p| p.into_inner());
        AcceptLogError::Failed(match &*cause {
            Some(e) => format!("the applier stopped: {e}"),
            None => "the applier stopped".into(),
        })
    }
}

impl AcceptLog {
    /// Takes the directory lock, recovers the log (plan 3.2: cut an unfinished
    /// tail, seal the last segment and start a new one, all durable) and starts
    /// the writer. Returns the valid records for replay. Fails closed: any
    /// damage the crash model does not explain is an error and nothing is cut.
    pub fn open(o: Options) -> Result<(AcceptLog, Vec<Record>), AcceptLogError> {
        let mut records = Vec::new();
        let (log, _) = Self::read(o, &mut |_, r| records.push(r))?.start(None)?;
        Ok((log, records))
    }

    /// The first half of [`AcceptLog::open`]: takes the directory lock and
    /// reads the log, writing nothing, so a caller can check what it found
    /// (plan 3.2 point 6) before [`Opening::start`] cuts and seals. `visit`
    /// gets every valid record in order, see [`recover::read`].
    fn read(o: Options, visit: &mut dyn FnMut(u64, Record)) -> Result<Opening, AcceptLogError> {
        let lock = lock_dir(&o.dir)?;
        let found = recover::read(&o.dir, o.log_id, o.first_pos.0, visit)?;
        Ok(Opening { o, lock, found })
    }
}

/// A log read by [`AcceptLog::read`], its directory locked, not yet touched.
struct Opening {
    o: Options,
    lock: LockFile,
    /// What recovery found.
    found: recover::Found,
}

impl Opening {
    /// Finishes recovery (cut, seal, new segment, all durable) and starts the
    /// writer; with `feed` it hands every durable batch and every rotation to
    /// the applier.
    fn start(self, feed: Option<Sender<Fed>>) -> Result<(AcceptLog, Recovery), AcceptLogError> {
        let Opening { o, lock, found } = self;
        let probe = Probe::new(&o);
        let room = match o.room {
            Some(r) => r,
            None => segment::room_on(&o.dir)?,
        };
        let Recovered {
            head,
            segments,
            active,
        } = found.finish(&o.dir, o.log_id, room, &probe)?;
        let next = head + 1;
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            front: Mutex::new(Front {
                next,
                acked: head,
                tx: Some(tx),
                failed: None,
            }),
            acked_cv: Condvar::new(),
            probe,
            applier_error: Mutex::new(None),
        });
        let w = Writer::new(shared.clone(), active, room, next, feed, &o);
        let writer = std::thread::Builder::new()
            .name("accept-log".into())
            .spawn(move || w.run(rx))?;
        Ok((
            AcceptLog {
                shared,
                later: o.later,
                writer: Some(writer),
                _lock: lock,
            },
            Recovery { head, segments },
        ))
    }
}

impl AcceptLog {
    /// Hands `cmd` to the writer and reserves its position. Positions follow
    /// the order of `submit` calls.
    pub fn submit(&self, cmd: Cmd) -> Result<Ticket, AcceptLogError> {
        self.send(cmd, None)
    }

    /// As [`submit`](Self::submit) for a command nothing waits for: it becomes
    /// durable with the next one that is waited for, after [`Options::later`]
    /// or at the close, whichever comes first. A crash before that loses it, so
    /// the caller must hold durable proof of what it says elsewhere.
    pub fn submit_later(&self, cmd: Cmd) -> Result<Pos, AcceptLogError> {
        Ok(self.send(cmd, Some(Instant::now() + self.later))?.pos())
    }

    fn send(&self, cmd: Cmd, write_by: Option<Instant>) -> Result<Ticket, AcceptLogError> {
        let size = format::data_len(&cmd);
        let key_ok = match &cmd.kind {
            CmdKind::Accept { idem_key, .. } => idem_key.len() <= usize::from(u16::MAX),
            CmdKind::Sent | CmdKind::Outcome => true,
        };
        if size > MAX_BATCH_BYTES || !key_ok {
            return Err(AcceptLogError::TooLarge(size));
        }
        let (reply, rx) = mpsc::sync_channel(1);
        let mut f = self.shared.front();
        if let Some(e) = &f.failed {
            return Err(AcceptLogError::Failed(e.clone()));
        }
        let pos = f.next;
        let sent = f.tx.as_ref().map(|tx| {
            tx.send(Req {
                pos,
                cmd,
                size,
                write_by,
                reply,
            })
            .is_ok()
        });
        match sent {
            Some(true) => {}
            Some(false) => return Err(AcceptLogError::Failed("writer stopped".into())),
            None => return Err(AcceptLogError::Failed("closed".into())),
        }
        f.next += 1;
        Ok(Ticket {
            pos: Pos(pos),
            rx,
            shared: self.shared.clone(),
        })
    }

    /// The last acknowledged position: every batch up to it is durable.
    pub fn acked(&self) -> Pos {
        Pos(self.shared.front().acked)
    }

    /// Blocks until the batch holding `pos` is durable; the writer's fatal
    /// error if it stopped first. `pos` must have been submitted.
    pub fn wait_acked(&self, pos: Pos) -> Result<(), AcceptLogError> {
        let mut f = self.shared.front();
        if pos.0 >= f.next {
            return Err(AcceptLogError::Failed(format!(
                "position {} was never submitted",
                pos.0
            )));
        }
        // The writer drains its queue before it exits, so `acked` reaches every submitted position or `failed` is set.
        while f.acked < pos.0 {
            if let Some(e) = &f.failed {
                return Err(AcceptLogError::Failed(e.clone()));
            }
            f = self
                .shared
                .acked_cv
                .wait(f)
                .unwrap_or_else(|p| p.into_inner());
        }
        Ok(())
    }

    /// The writer's fatal error, once it stopped on one.
    pub fn failure(&self) -> Option<String> {
        let failed = self.shared.front().failed.clone();
        // A panic leaves no error.
        failed.or_else(|| {
            let ended = self.writer.as_ref().is_none_or(|w| w.is_finished());
            ended.then(|| "writer stopped".into())
        })
    }

    /// Everything the log did since open, in order (feature `crash-points`).
    #[cfg(feature = "crash-points")]
    pub fn events(&self) -> Vec<Event> {
        self.shared.probe.events.lock().expect("probe").clone()
    }

    /// Stops accepting, lets the writer finish the queued commands and seal
    /// the segment, and returns its result.
    pub fn close(mut self) -> Result<(), AcceptLogError> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), AcceptLogError> {
        self.shared.front().tx = None;
        match self.writer.take() {
            Some(h) => h
                .join()
                .unwrap_or_else(|_| Err(AcceptLogError::Failed("writer panicked".into()))),
            None => Ok(()),
        }
    }
}

impl Drop for AcceptLog {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            tracing::error!("closing the accept log: {}", Chain(&e));
        }
    }
}

fn lock_dir(dir: &Path) -> Result<LockFile, AcceptLogError> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        if let Some(parent) = dir.parent() {
            crate::sync_dir(parent)?;
        }
    }
    LockFile::try_lock(&dir.join(".lock")).map_err(|e| match e {
        TryLockError::WouldBlock => AcceptLogError::Locked(dir.to_owned()),
        TryLockError::Error(e) => e.into(),
    })
}

/// What recovery found, for the applier.
pub(super) struct Recovery {
    pub head: u64,
    /// First position and path of every segment, the new one last.
    pub segments: Vec<(u64, PathBuf)>,
}

/// What the applier gets: from the writer in log order, and requests.
pub(super) enum Fed {
    /// A durable batch, before its replies go out.
    Batch(Vec<Record>),
    /// A new segment starting at this position; the one before it is sealed.
    Rotated(u64),
    /// Prune the outboxes now; the reply is the mutations pruned.
    Prune(SyncSender<Result<usize, String>>),
    /// Close the outbox of a deleted tenant ([`Acceptor::release`]).
    Release {
        tenant: TenantId,
        reply: SyncSender<()>,
    },
    /// A step of a tenant's writer ([`crate::outbox::OutboxWriter`]).
    Step {
        tenant: TenantId,
        step: OutboxStep,
        reply: SyncSender<Result<(), StoreError>>,
    },
}

/// `<dir>/seg-<first_pos:020>.log`.
pub(super) fn segment_path(dir: &Path, first_pos: u64) -> PathBuf {
    dir.join(format!("seg-{first_pos:020}.log"))
}
