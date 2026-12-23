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

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::outbox::WAL_KEPT;

const WAL_SOFT: u64 = 8 << 20;
const WAL_HARD: u64 = 64 << 20;
/// Between two checkpoints of a WAL from [`WAL_SOFT`] to [`wal_hard`].
const BUSY_EVERY: Duration = Duration::from_millis(50);
/// Between two checkpoints of a WAL from [`wal_hard`], and from its first new commit.
const FULL_EVERY: Duration = Duration::from_secs(1);
/// The same for a WAL below [`WAL_SOFT`], unless the storage is opened with another.
pub(crate) const CHECKPOINT_AFTER: Duration = Duration::from_secs(600);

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
    /// Its size after the last commit.
    size: u64,
    /// Commits so far; what the file held when it was opened counts as one.
    commits: u64,
    /// The first of `commits` known to be in the database file.
    moved: u64,
    /// When the first commit not moved came, or the last checkpoint ended if later.
    since: Instant,
    /// When the last background checkpoint ended.
    tried: Option<Instant>,
    /// How long a WAL below [`WAL_SOFT`] holds a commit not moved.
    after: Duration,
}

impl Wal {
    /// A WAL found `size` bytes long: whether its frames were moved is not
    /// known. `since` is [`Self::waiting_since`] of the last open, or now.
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

    /// A commit left the WAL `size` bytes long. True if the checkpointer,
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

    /// The writer reset the WAL: everything is moved.
    pub(crate) fn reset(&mut self) {
        self.moved = self.commits;
        self.size = 0;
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

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Commit(u64),
        Reset,
        /// The checkpointer goes on by one step, if it is awake or its sleep ended.
        Run {
            moves_all: bool,
        },
        Pass(Duration),
    }
    use Step::*;

    /// Longer than the other two, as [`CHECKPOINT_AFTER`] is.
    const AFTER: Duration = Duration::from_secs(5);

    const STEPS: [Step; 8] = [
        Commit(1),
        Commit(WAL_SOFT),
        Commit(WAL_HARD),
        Reset,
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
                        // The gate keeps a reset and a PASSIVE apart.
                        Reset if !matches!(thread, Thread::Passive(_)) => {
                            wal.reset();
                            moved = written;
                        }
                        Reset => {}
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
