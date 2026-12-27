//! The property of the scheduler: a job that can be leased while its lane has a
//! free slot is started, whatever happened before. Checked against the queue's
//! table over random orders of everything that changes the queue, the slots or
//! the clock.
//!
//! Tokio's time is paused, so it moves only when nothing in the runtime can
//! run and no store call is under way. A finished sleep of [`SETTLE`] is
//! therefore proof that the lanes have done all they will do: a missed wake-up
//! is seen exactly, not as a timeout, and a loaded machine changes nothing.
//! The lanes run without [`MAX_SLEEP`], except in the tests of that bound.
//! [`SETTLE`] is under [`RETRY`], so the retry after a failure cannot hide one.
//! A lane that spins would stop that time, so it fails after [`MAX_LOOKS`].

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use musubi_model::TenantId;
use musubi_model::control::{JobKind, JobSpec};
use musubi_model::provider::Clock;
use musubi_store_sqlite::SqliteControl;
use musubi_testkit::ManualClock;
use proptest::prelude::*;
use rusqlite::Connection;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::*;

const SETTLE: Duration = Duration::from_millis(500);
const LEASE: Duration = Duration::from_secs(60);
const TENANT: TenantId = TenantId::from_u128(0x7e);
/// More looks at the clock than the lanes need between two checks.
const MAX_LOOKS: usize = 10_000;
const LANES: [Lane; 2] = [Lane::Sync, Lane::Background];

/// How a running job ends.
#[derive(Debug, Clone, Copy)]
enum End {
    Complete,
    /// Again this many seconds from now.
    Reschedule(i64),
    /// The slot is free, the job stays leased until the lease expires.
    Abandon,
}

/// One step; `handle` picks one of two handles on the same `control.db`, the
/// lanes run on the first. `job` picks one of the running jobs.
#[derive(Debug, Clone)]
enum Step {
    Enqueue {
        handle: usize,
        lane: usize,
        key: Option<u8>,
        due: i64,
    },
    End {
        handle: usize,
        job: usize,
        end: End,
    },
    Extend {
        handle: usize,
        job: usize,
    },
    Release {
        handle: usize,
    },
    /// The clock moves by this many seconds, back if negative.
    Clock(i64),
    /// Lets the lanes run up to this many polls before the next step, so that
    /// steps fall between any two actions of a lane.
    Yield(u8),
    /// The next step happens inside the lane, after it read when the next job
    /// is due and before it waits for that.
    BeforeSleep,
    Check,
}

fn step() -> impl Strategy<Value = Step> {
    let handle = 0..2_usize;
    prop_oneof![
        // Two keys for both lanes: a job is often found from the other lane.
        8 => (handle.clone(), 0..2_usize, proptest::option::weighted(0.7, 0..2_u8), -5..90_i64)
            .prop_map(|(handle, lane, key, due)| Step::Enqueue { handle, lane, key, due }),
        5 => (
            handle.clone(),
            any::<usize>(),
            prop_oneof![
                Just(End::Complete),
                (-5..90_i64).prop_map(End::Reschedule),
                Just(End::Abandon),
            ],
        )
            .prop_map(|(handle, job, end)| Step::End { handle, job, end }),
        2 => (handle.clone(), any::<usize>()).prop_map(|(handle, job)| Step::Extend { handle, job }),
        1 => handle.prop_map(|handle| Step::Release { handle }),
        3 => (1..100_i64).prop_map(Step::Clock),
        2 => (-100..0_i64).prop_map(Step::Clock),
        1 => (-3600..3600_i64).prop_map(Step::Clock),
        3 => (0..12_u8).prop_map(Step::Yield),
        3 => Just(Step::BeforeSleep),
        3 => Just(Step::Check),
    ]
}

struct Started {
    job: Job,
    /// Frees the slot when dropped.
    _slot: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    running: Vec<Started>,
    /// Every lease a lane started a job with.
    leases: HashSet<u64>,
    /// Steps for [`TestClock::reached`].
    before_sleep: VecDeque<Step>,
}

struct World {
    handles: [Arc<SqliteControl>; 2],
    /// Reads the queue itself, not through the code under test.
    table: Mutex<Connection>,
    clock: ManualClock,
    slots: usize,
    state: Mutex<State>,
    looks: AtomicUsize,
    /// The clock never ends a sleep, as if every alarm were lost.
    deaf: AtomicBool,
    late_wakes: Arc<AtomicU64>,
}

/// A job as the table holds it.
#[derive(Debug)]
struct Row {
    lane: String,
    due: i64,
    lease: Option<u64>,
    lease_until: Option<i64>,
}

impl World {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Runs a leased job until its slot is freed by [`Step::End`].
    fn started(&self, job: Job) -> oneshot::Receiver<()> {
        let (slot, ended) = oneshot::channel();
        let mut s = self.state();
        s.leases.insert(job.lease.0);
        s.running.push(Started { job, _slot: slot });
        ended
    }

    fn picked(&self, ix: usize) -> Option<Job> {
        let s = self.state();
        let n = s.running.len();
        (n > 0).then(|| s.running[ix % n].job.clone())
    }

    fn step(&self, step: &Step) {
        let now = self.clock.now();
        let sec = SignedDuration::from_secs;
        // Of a job taken over after its lease ran out, or released.
        let or_lost = |res: Result<(), StoreError>| match res {
            Ok(()) | Err(StoreError::LeaseLost) => {}
            Err(e) => panic!("{e}"),
        };
        match *step {
            Step::Enqueue {
                handle,
                lane,
                key,
                due,
            } => {
                let spec = JobSpec {
                    tenant: TENANT,
                    lane: LANES[lane],
                    kind: JobKind::Maintain,
                    priority: 0,
                    due: now + sec(due),
                    dedup: key.map(|k| k.to_string()),
                };
                self.handles[handle].enqueue(&spec).unwrap();
            }
            Step::End { handle, job, end } => {
                let Some(job) = self.picked(job) else { return };
                let c = &self.handles[handle];
                match end {
                    End::Complete => or_lost(c.complete(job.id, job.lease)),
                    End::Reschedule(by) => {
                        or_lost(c.reschedule(job.id, job.lease, now + sec(by), false));
                    }
                    End::Abandon => {}
                }
                self.state().running.retain(|r| r.job.lease != job.lease);
            }
            Step::Extend { handle, job } => {
                let Some(job) = self.picked(job) else { return };
                let c = &self.handles[handle];
                or_lost(c.extend_lease(job.id, job.lease, now, LEASE).map(drop));
            }
            Step::Release { handle } => drop(self.handles[handle].release_leases().unwrap()),
            Step::Clock(by) => self.clock.advance(sec(by)),
            Step::Yield(_) | Step::BeforeSleep | Step::Check => {}
        }
    }

    fn rows(&self) -> Vec<Row> {
        let c = self.table.lock().unwrap();
        let mut st = c
            .prepare("SELECT lane, due, lease, lease_until FROM jobs")
            .unwrap();
        let rows = st.query_map([], |r| {
            Ok(Row {
                lane: r.get(0)?,
                due: r.get(1)?,
                lease: r.get::<_, Option<i64>>(2)?.map(|l| l as u64),
                lease_until: r.get(3)?,
            })
        });
        rows.unwrap().map(Result::unwrap).collect()
    }

    /// No lane with a free slot has a job it could lease, and every leased job
    /// was started.
    fn check(&self) {
        let (rows, now) = (self.rows(), self.clock.now().as_microsecond());
        let s = self.state();
        for (lane, name) in LANES.into_iter().zip(["sync", "background"]) {
            let busy = s.running.iter().filter(|r| r.job.spec.lane == lane);
            let busy = busy.count();
            assert!(busy <= self.slots, "{lane:?}: {busy} running");
            let due = |r: &&Row| r.due <= now && r.lease_until.is_none_or(|t| t <= now);
            let missed: Vec<_> = rows.iter().filter(|r| r.lane == name).filter(due).collect();
            assert!(
                busy == self.slots || missed.is_empty(),
                "{lane:?} sleeps at {now}: {missed:?}"
            );
        }
        for r in &rows {
            assert!(r.lease.is_none_or(|l| s.leases.contains(&l)), "{r:?}");
        }
    }
}

/// The lanes' clock: counts how often they ask and runs the steps meant for the
/// moment before they sleep.
struct TestClock(Arc<World>);

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        let looks = self.0.looks.fetch_add(1, Ordering::Relaxed);
        assert!(looks < MAX_LOOKS, "a lane spins");
        self.0.clock.now()
    }
}

#[async_trait]
impl Alarm for TestClock {
    async fn reached(&self, at: Timestamp) -> std::io::Result<()> {
        let step = self.0.state().before_sleep.pop_front();
        if let Some(step) = step {
            self.0.step(&step);
        }
        if self.0.deaf.load(Ordering::Relaxed) {
            return std::future::pending().await;
        }
        self.0.clock.reached(at).await
    }
}

fn world(dir: &Path, slots: usize) -> Arc<World> {
    let path = dir.join("control.db");
    let open = || Arc::new(SqliteControl::open(&path).unwrap());
    let handles = [open(), open()];
    handles[0].insert_tenant(TENANT).unwrap();
    Arc::new(World {
        handles,
        table: Mutex::new(Connection::open(&path).unwrap()),
        clock: ManualClock::new(Timestamp::now()),
        slots,
        state: Mutex::default(),
        looks: AtomicUsize::new(0),
        deaf: AtomicBool::new(false),
        late_wakes: Arc::default(),
    })
}

/// Both lanes over the first handle; they stop when the set is dropped.
fn start(w: &Arc<World>, max_sleep: Option<Duration>) -> JoinSet<()> {
    let mut lanes = JoinSet::new();
    for lane in LANES {
        let (w, runner) = (w.clone(), w.clone());
        lanes.spawn(run(LaneLoop {
            control: w.handles[0].clone(),
            clock: Arc::new(TestClock(w.clone())),
            lane,
            slots: w.slots,
            lease_for: LEASE,
            max_sleep,
            late_wakes: w.late_wakes.clone(),
            execute: move |job| {
                let ended = runner.started(job);
                async move { drop(ended.await) }
            },
        }));
    }
    lanes
}

fn paused() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

async fn play(w: &Arc<World>, steps: &[Step]) {
    let mut lanes = start(w, None);
    let mut inside = false;
    for step in steps {
        match step {
            Step::Check => {
                settled(w, &mut lanes).await;
            }
            Step::Yield(n) => {
                for _ in 0..*n {
                    tokio::task::yield_now().await;
                }
            }
            Step::BeforeSleep => inside = true,
            _ if inside => {
                w.state().before_sleep.push_back(step.clone());
                inside = false;
            }
            _ => w.step(step),
        }
    }
    settled(w, &mut lanes).await;
}

/// Checks the queue once the lanes have done all they will do.
async fn settled(w: &World, lanes: &mut JoinSet<()>) {
    tokio::time::sleep(SETTLE).await;
    if let Some(ended) = lanes.try_join_next() {
        panic!("a lane ended: {ended:?}");
    }
    w.check();
    w.looks.store(0, Ordering::Relaxed);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(600))]

    #[test]
    fn a_free_lane_never_sleeps_over_a_job_it_could_lease(
        slots in 1..4_usize,
        steps in proptest::collection::vec(step(), 1..60),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), slots);
        paused().block_on(play(&w, &steps));
    }
}

/// With jobs queued for later, a lane does nothing until the first is due.
#[test]
fn a_waiting_lane_does_no_work() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), 2);
    let later = |lane| Step::Enqueue {
        handle: 1,
        lane,
        key: None,
        due: 60,
    };
    paused().block_on(async {
        let _lanes = start(&w, None);
        w.step(&later(0));
        tokio::time::sleep(SETTLE).await;
        let looks = w.looks.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(w.looks.load(Ordering::Relaxed), looks);
        // One look finds it due and leases it, one finds nothing more.
        w.step(&Step::Clock(60));
        tokio::time::sleep(SETTLE).await;
        assert_eq!(w.state().running.len(), 1);
        assert!(w.looks.load(Ordering::Relaxed) <= looks + 3);
    });
}

/// The clock is set back while a job runs, its runner extends the lease by the
/// new time and dies: the job starts again when the shorter lease ends.
#[test]
fn a_lease_made_shorter_wakes_the_lane_at_its_new_end() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), 2);
    let (handle, job) = (1, 0);
    let steps = [
        Step::Enqueue {
            handle,
            lane: 0,
            key: None,
            due: 0,
        },
        Step::Check,
        Step::Clock(-50),
        Step::Extend { handle, job },
        Step::End {
            handle,
            job,
            end: End::Abandon,
        },
        Step::Check,
        Step::Clock(60),
    ];
    paused().block_on(play(&w, &steps));
    assert_eq!(w.state().running.len(), 1, "started again");
}

/// A key found on a job of the other lane moves that job, so its lane wakes and
/// not the one asked for.
#[test]
fn a_key_found_in_the_other_lane_wakes_the_lane_of_its_job() {
    for (first, second) in [(0, 1), (1, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), 1);
        let enqueue = |lane, due| Step::Enqueue {
            handle: 0,
            lane,
            key: Some(1),
            due,
        };
        let steps = [
            enqueue(first, 60),
            Step::Check,
            enqueue(second, 0),
            Step::Check,
        ];
        paused().block_on(play(&w, &steps));
        assert_eq!(w.state().running.len(), 1);
    }
}

/// `next_due` sees a job that `lease_due` never gives: the lane neither spins
/// nor stops, and the fault is counted.
#[test]
fn a_due_job_that_cannot_be_leased_does_not_spin() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), 2);
    w.step(&enqueue_in(0));
    // A lease without an end, which the store never writes.
    let broken = "UPDATE jobs SET lease = 1, lease_until = NULL";
    w.table.lock().unwrap().execute(broken, []).unwrap();
    paused().block_on(async {
        let _lanes = start(&w, Some(MAX_SLEEP));
        tokio::time::sleep(SETTLE).await;
        let looks = w.looks.load(Ordering::Relaxed);
        assert!(looks <= 4, "{looks} looks");
        w.step(&enqueue_in(0));
        tokio::time::sleep(SETTLE).await;
        assert_eq!(w.state().running.len(), 1, "a job that can be leased runs");
        w.step(&Step::Clock(30));
        tokio::time::sleep(MAX_SLEEP * 10).await;
        let looks = w.looks.load(Ordering::Relaxed);
        assert!(looks <= 60, "{looks} looks in ten sleeps");
    });
    assert!(w.late_wakes.load(Ordering::Relaxed) >= 9);
}

fn enqueue_in(due: i64) -> Step {
    Step::Enqueue {
        handle: 0,
        lane: 0,
        key: None,
        due,
    }
}

/// A lost alarm delays a job by no more than [`MAX_SLEEP`], and is counted.
#[test]
fn a_missed_wake_is_bounded_and_counted() {
    // Found as it became due, the wake may just not have come yet: not late.
    for (max_sleep, clock, started, late) in [
        (None, 10, 0, 0),
        (Some(MAX_SLEEP), 10, 1, 1),
        (Some(MAX_SLEEP), 5, 1, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), 2);
        w.deaf.store(true, Ordering::Relaxed);
        paused().block_on(async {
            let _lanes = start(&w, max_sleep);
            w.step(&enqueue_in(5));
            tokio::time::sleep(SETTLE).await;
            w.step(&Step::Clock(clock));
            tokio::time::sleep(SETTLE).await;
            assert_eq!(w.state().running.len(), 0, "nothing woke the lane");
            tokio::time::sleep(MAX_SLEEP).await;
        });
        assert_eq!(w.state().running.len(), started);
        assert_eq!(w.late_wakes.load(Ordering::Relaxed), late);
    }
}

/// A sleep that the bound ends before the next job is due is not late.
#[test]
fn a_wake_in_time_is_not_late() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path(), 2);
    paused().block_on(async {
        let _lanes = start(&w, Some(MAX_SLEEP));
        for _ in 0..100 {
            w.step(&enqueue_in(30));
            // The bound ends a sleep before the job is due.
            tokio::time::sleep(MAX_SLEEP + SETTLE).await;
            w.step(&Step::Clock(30));
            tokio::time::sleep(SETTLE).await;
            assert_eq!(w.state().running.len(), 1);
            w.step(&Step::End {
                handle: 0,
                job: 0,
                end: End::Complete,
            });
        }
    });
    assert_eq!(w.late_wakes.load(Ordering::Relaxed), 0);
}
