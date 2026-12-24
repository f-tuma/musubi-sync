//! Which tenant's WAL the background checkpointer looks at, and when.
//!
//! A WAL is due only while it may hold a commit that no checkpoint moved to
//! the database file. A commit that makes it due, or due earlier, rings the
//! [`Bell`] the checkpointer sleeps on; with nothing due it sleeps until then.
//!
//! The first commit after a checkpoint that moved everything starts the WAL
//! over: SQLite writes a new header and syncs it before the commit's own sync,
//! whether the file was kept or truncated. So a small WAL is left to collect
//! commits, for [`CHECKPOINT_AFTER`] at most. The time a tenant is closed
//! counts too: a WAL that is due by the next open is moved right after it.
//!
//! A commit that makes the file longer waits for two flushes of the disk on
//! ext4 and XFS, one for the frames and one for the file's new size; one that
//! overwrites the file waits for the first only. So the file is kept longer
//! than its frames ([`write_ahead`]), on those two: btrfs waits for two flushes
//! either way.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rusqlite::{Connection, Transaction, TransactionBehavior};
use rustix::fs::{FsWord, statfs};

use crate::outbox::WAL_KEPT;
use crate::{Result, WAL_KEPT_BYTES, corrupt};

/// Bytes before the first frame of a WAL and before the page of each
/// (<https://sqlite.org/fileformat2.html#the_write_ahead_log>).
const WAL_HEADER: u64 = 32;
const FRAME_HEADER: u64 = 24;

const WAL_SOFT: u64 = 8 << 20;
const WAL_HARD: u64 = 64 << 20;
/// Between two checkpoints of a WAL from [`WAL_SOFT`] to [`wal_hard`].
const BUSY_EVERY: Duration = Duration::from_millis(50);
/// Between two checkpoints of a WAL from [`wal_hard`], and from its first new commit.
const FULL_EVERY: Duration = Duration::from_secs(1);
/// The same for a WAL below [`WAL_SOFT`], unless the storage is opened with another.
pub(crate) const CHECKPOINT_AFTER: Duration = Duration::from_secs(600);

/// Room for the frames of a usual commit (one changed event is about 80 KiB):
/// fewer bytes than this after the last frame and the file gets longer.
const ROOM: u64 = 128 << 10;

/// `statfs(2)` of the file systems on which writing over zeros was measured to
/// save a flush, here and in the accept log. Any other gets none.
const EXT4: FsWord = 0xEF53;
const XFS: FsWord = 0x5846_5342;

/// Whether the file system of `dir` is one of them: the WAL of `main.db` and
/// the accept log are then written ahead with zeros.
pub fn gains_from_ahead(dir: &Path) -> io::Result<bool> {
    Ok(matches!(statfs(dir)?.f_type, EXT4 | XFS))
}

/// Where the frames of the WAL of `c` end, 0 without any: the file is longer
/// when it was written ahead or started over.
pub(crate) fn wal_end(c: &Connection) -> Result<u64> {
    let frames: i64 = c.query_row("PRAGMA wal_checkpoint(NOOP)", [], |r| r.get(1))?;
    // -1 before the connection's first look at the WAL, which `migrate` is.
    let frames = u64::try_from(frames).map_err(corrupt)?;
    if frames == 0 {
        return Ok(0);
    }
    let page: u32 = c.pragma_query_value(None, "page_size", |r| r.get(0))?;
    Ok(WAL_HEADER + frames * (FRAME_HEADER + u64::from(page)))
}

/// How long a WAL file of `len` bytes should become when its frames end at
/// `used`; `None` if it has room for the next commit, or would be cut anyway.
fn ahead(len: u64, used: u64) -> Option<u64> {
    if used + ROOM <= len || used + ROOM > WAL_KEPT_BYTES {
        return None;
    }
    // Doubling, so an idle tenant's file stays small and a busy one's gets
    // longer only a few times.
    Some((used + ROOM).next_power_of_two())
}

/// Adds zeros to the WAL file at `path`, `len` bytes long with frames up to
/// `used`, if the next commit would make it longer. The zeros are written, not
/// only reserved: turning a reserved block into a written one is a change of
/// the file's metadata too.
///
/// They need no sync: SQLite reads a WAL up to the first frame without the
/// header's salts and the right checksum, so whatever a power loss leaves
/// there ends the WAL like the end of the file does, and the sync of the next
/// commit covers them. Appended, they never overwrite a frame.
pub(crate) fn write_ahead(path: &Path, len: u64, used: u64) -> io::Result<()> {
    let Some(to) = ahead(len, used) else {
        return Ok(());
    };
    let zeros = usize::try_from(to - len).map_err(io::Error::other)?;
    File::options()
        .append(true)
        .open(path)?
        .write_all(&vec![0; zeros])
}

/// Cuts the WAL file at `path` to its frames, so a closed tenant takes no
/// more room than they do. `c`, about to close, holds the write lock over it:
/// another connection may have the tenant open again, and no frame of its
/// commits is lost, as a commit since the end was read leaves the file alone.
pub(crate) fn cut_to_frames(c: &Connection, path: &Path) -> Result<()> {
    let version = || c.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0));
    let seen = version()?;
    let end = wal_end(c)?;
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    if version()? == seen {
        let f = File::options().write(true).open(path)?;
        if f.metadata()?.len() > end {
            f.set_len(end)?;
        }
    }
    Ok(tx.rollback()?)
}

/// The size at which the writer resets the WAL.
pub(crate) fn wal_hard() -> u64 {
    #[cfg(feature = "crash-points")]
    if let Some(v) = crate::crash::wal_hard() {
        return v;
    }
    WAL_HARD
}

/// What is known of one tenant's WAL.
pub(crate) struct Wal {
    /// Where its frames ended after the last commit: the file may be longer.
    size: u64,
    /// Commits so far; what the file held when it was opened counts as one.
    commits: u64,
    /// The first of `commits` known to be in the database file. A reset by the
    /// writer does not count them: the next checkpoint finds nothing left.
    moved: u64,
    /// When the first commit not moved came, or the last checkpoint ended if later.
    since: Instant,
    /// When the last background checkpoint ended.
    tried: Option<Instant>,
    /// How long a WAL below [`WAL_SOFT`] holds a commit not moved.
    after: Duration,
}

impl Wal {
    /// A WAL found with `size` bytes of frames: whether its frames were moved
    /// is not known. `since` is [`Self::waiting_since`] of the last open, or now.
    pub(crate) fn found(since: Instant, size: u64, after: Duration) -> Self {
        Self {
            size,
            commits: u64::from(size > 0),
            moved: 0,
            since,
            tried: None,
            after,
        }
    }

    /// Since when a commit waits to be moved; `None` if all is moved.
    pub(crate) fn waiting_since(&self) -> Option<Instant> {
        (self.commits != self.moved).then_some(self.since)
    }

    /// When the next background checkpoint should run; `None` if all is moved.
    pub(crate) fn due(&self) -> Option<Instant> {
        if self.commits == self.moved {
            return None;
        }
        Some(if self.size >= wal_hard() {
            // The writer resets this WAL; a PASSIVE meanwhile holds the
            // checkpoint lock and makes that reset fail.
            self.since + FULL_EVERY
        } else if self.size >= WAL_SOFT {
            self.tried.map_or(self.since, |t| t + BUSY_EVERY)
        } else {
            self.since + self.after
        })
    }

    /// Whether the tenant closes without a checkpoint: the WAL then stays, a
    /// part of the database, and the next open goes on with it, as with an
    /// outbox. One with everything moved is removed by the close, which syncs
    /// nothing.
    pub(crate) fn kept_at_close(&self) -> bool {
        self.due().is_some() && self.size <= WAL_KEPT
    }

    /// A commit left the WAL with `size` bytes of frames. True if the checkpointer,
    /// asleep until the former [`Self::due`], has to be woken.
    #[must_use]
    pub(crate) fn committed(&mut self, now: Instant, size: u64) -> bool {
        let before = self.due();
        if before.is_none() {
            self.since = now;
        }
        self.commits += 1;
        self.size = size;
        self.due()
            .is_some_and(|due| before.is_none_or(|before| due < before))
    }

    /// The commits a checkpoint starting now is sure to see.
    pub(crate) fn commits(&self) -> u64 {
        self.commits
    }

    /// A PASSIVE that saw the first `seen` commits ended; `all` if it moved
    /// every frame it saw.
    pub(crate) fn passed(&mut self, now: Instant, seen: u64, all: bool) {
        if all {
            self.moved = self.moved.max(seen);
        }
        self.since = now;
        self.tried = Some(now);
    }
}

/// What the checkpointer sleeps on. A ring while it is awake is kept.
#[derive(Default)]
pub(crate) struct Bell {
    /// Rung since the last wait, and rung for the last time.
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Bell {
    fn lock(&self) -> MutexGuard<'_, (bool, bool)> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn ring(&self) {
        self.lock().0 = true;
        self.changed.notify_all();
    }

    /// Ends the checkpointer.
    pub(crate) fn stop(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }

    /// Sleeps until rung or `until` (`None`: until rung). False once stopped.
    pub(crate) fn wait(&self, until: Option<Instant>) -> bool {
        let mut s = self.lock();
        while !s.0 && !s.1 {
            s = match until {
                None => self.changed.wait(s).unwrap_or_else(|p| p.into_inner()),
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    let r = self.changed.wait_timeout(s, left);
                    r.unwrap_or_else(|p| p.into_inner()).0
                }
            };
        }
        s.0 = false;
        !s.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each commit finds room, the file grows seldom, and the zeros end the WAL:
    /// what a killed process left is read in full.
    #[test]
    fn a_wal_written_ahead_is_overwritten_and_read() {
        let d = tempfile::tempdir().unwrap();
        let (db, wal) = (d.path().join("t.db"), d.path().join("t.db-wal"));
        let c = crate::connect_new(&db, "FULL", 0).unwrap();
        c.execute_batch("CREATE TABLE t (b)").unwrap();
        let len = || std::fs::metadata(&wal).unwrap().len();
        let mut grown = 0;
        for _ in 0..40 {
            let (was, used) = (len(), wal_end(&c).unwrap());
            write_ahead(&wal, was, used).unwrap();
            let room = len();
            grown += u32::from(room > was);
            assert!(room <= was.max(2 * (used + ROOM)), "{room} for {used}");
            c.execute("INSERT INTO t VALUES (randomblob(60000))", [])
                .unwrap();
            assert_eq!(len(), room, "the commit made the file longer");
        }
        assert!(grown <= 5, "{grown}");

        let copy = tempfile::tempdir().unwrap();
        for f in ["t.db", "t.db-wal"] {
            std::fs::copy(d.path().join(f), copy.path().join(f)).unwrap();
        }
        let c = crate::connect(&copy.path().join("t.db"), "FULL", 0).unwrap();
        let rows = |c: &Connection| -> u32 {
            c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(rows(&c), 40);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(rows(&c), 41);
    }

    /// The cut takes the zeros and no frame, neither its own nor one another
    /// connection commits before or after it.
    #[test]
    fn a_wal_is_cut_to_its_frames() {
        let d = tempfile::tempdir().unwrap();
        let (db, wal) = (d.path().join("t.db"), d.path().join("t.db-wal"));
        let c = crate::connect_new(&db, "FULL", 0).unwrap();
        c.execute_batch("CREATE TABLE t (b); INSERT INTO t VALUES (1)")
            .unwrap();
        let len = || std::fs::metadata(&wal).unwrap().len();
        let frames = len();
        write_ahead(&wal, frames, frames).unwrap();
        assert!(len() > frames);
        cut_to_frames(&c, &wal).unwrap();
        assert_eq!(len(), frames);

        let other = crate::connect(&db, "FULL", 0).unwrap();
        other.execute("INSERT INTO t VALUES (2)", []).unwrap();
        let frames = len();
        write_ahead(&wal, frames, frames).unwrap();
        cut_to_frames(&c, &wal).unwrap();
        assert_eq!(len(), frames);
        other.execute("INSERT INTO t VALUES (3)", []).unwrap();

        // While the other writes, the file is not touched.
        write_ahead(&wal, len(), wal_end(&c).unwrap()).unwrap();
        let was = len();
        other
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (4)")
            .unwrap();
        c.busy_timeout(Duration::ZERO).unwrap();
        assert!(cut_to_frames(&c, &wal).is_err());
        assert_eq!(len(), was);
        other.execute_batch("COMMIT").unwrap();

        let check = crate::connect(&db, "FULL", 0).unwrap();
        let rows: u32 = check
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 4);
    }

    thread_local! {
        /// The connection with a write to commit while the cut waits for it.
        static OTHER: std::cell::Cell<Option<Connection>> = const { std::cell::Cell::new(None) };
    }

    /// A commit between the read of the end and the write lock keeps its
    /// frames: the end read before it is not used.
    #[test]
    fn a_commit_the_cut_waited_for_is_not_cut() {
        let d = tempfile::tempdir().unwrap();
        let (db, wal) = (d.path().join("t.db"), d.path().join("t.db-wal"));
        let mut c = crate::connect_new(&db, "FULL", 0).unwrap();
        c.execute_batch("CREATE TABLE t (b)").unwrap();
        let other = crate::connect(&db, "FULL", 0).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (1)")
            .unwrap();
        OTHER.set(Some(other));
        c.busy_handler(Some(|_| {
            let Some(other) = OTHER.take() else {
                return false;
            };
            other.execute_batch("COMMIT").unwrap();
            // Open still, as closing the connection could take a lock too.
            OTHER.set(Some(other));
            true
        }))
        .unwrap();
        cut_to_frames(&c, &wal).unwrap();
        let len = std::fs::metadata(&wal).unwrap().len();
        assert_eq!(len, wal_end(&c).unwrap());

        let copy = tempfile::tempdir().unwrap();
        for f in ["t.db", "t.db-wal"] {
            std::fs::copy(d.path().join(f), copy.path().join(f)).unwrap();
        }
        let c = crate::connect(&copy.path().join("t.db"), "FULL", 0).unwrap();
        let rows: u32 = c
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Commit(u64),
        /// The checkpointer goes on by one step, if it is awake or its sleep ended.
        Run {
            moves_all: bool,
        },
        Pass(Duration),
    }
    use Step::*;

    /// Longer than the other two, as [`CHECKPOINT_AFTER`] is.
    const AFTER: Duration = Duration::from_secs(5);

    const STEPS: [Step; 7] = [
        Commit(1),
        Commit(WAL_SOFT),
        Commit(WAL_HARD),
        Run { moves_all: true },
        Run { moves_all: false },
        Pass(BUSY_EVERY),
        Pass(AFTER),
    ];

    #[derive(Debug, Clone, Copy)]
    enum Thread {
        Asleep(Option<Instant>),
        /// In a PASSIVE that began at this many commits.
        Passive(u64),
        /// Before it reads `due` and goes to sleep.
        Looking,
    }

    /// Every order of seven of the steps, with the commits really in the WAL and the
    /// checkpointer's sleep modelled beside: a commit not moved is due within
    /// [`AFTER`] of the last step that could move it, and the checkpointer is
    /// awake, rung or asleep no longer than until then. With all moved
    /// nothing is due.
    #[test]
    fn no_order_leaves_a_commit_the_checkpointer_sleeps_over() {
        for start in [0, 1, WAL_SOFT] {
            for n in 0..STEPS.len().pow(7) {
                let mut now = Instant::now();
                let mut wal = Wal::found(now, start, AFTER);
                let (mut written, mut moved) = (u64::from(start > 0), 0);
                let (mut thread, mut rung) = (Thread::Looking, false);
                let mut code = n;
                for i in 0..7 {
                    let step = STEPS[code % STEPS.len()];
                    code /= STEPS.len();
                    match step {
                        Commit(size) => {
                            written += 1;
                            rung |= wal.committed(now, size);
                        }
                        Pass(d) => now += d,
                        Run { moves_all } => {
                            thread = match thread {
                                Thread::Asleep(at) if rung || at.is_some_and(|at| at <= now) => {
                                    rung = false;
                                    if wal.due().is_some_and(|at| at <= now) {
                                        assert_eq!(wal.commits(), written);
                                        Thread::Passive(written)
                                    } else {
                                        Thread::Looking
                                    }
                                }
                                Thread::Passive(seen) => {
                                    if moves_all {
                                        moved = seen;
                                    }
                                    wal.passed(now, seen, moves_all);
                                    Thread::Looking
                                }
                                Thread::Looking => Thread::Asleep(wal.due()),
                                asleep => asleep,
                            }
                        }
                    }
                    let state =
                        || format!("start {start}, order {n}, step {i} {step:?}: {thread:?}");
                    let due = wal.due();
                    assert_eq!(due.is_some(), written > moved, "{}", state());
                    if let (Some(due), Thread::Asleep(until)) = (due, thread) {
                        assert!(due <= now + AFTER, "{}", state());
                        let wakes = rung || until.is_some_and(|until| until <= due);
                        assert!(wakes, "{}", state());
                    }
                }
            }
        }
    }
}
