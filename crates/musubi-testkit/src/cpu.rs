//! Time of a pure computation, for the benches of single crates.

use std::time::{Duration, Instant};

use rustix::time::{ClockId, clock_gettime};

/// What [`timed`] measured.
#[derive(Debug, Clone, Copy)]
pub struct Took {
    /// CPU time of the calling thread. Waiting for a CPU is not in it, so a
    /// limit on it can be judged while other processes run.
    pub cpu: Duration,
    /// Time on the wall, for information.
    pub wall: Duration,
}

/// Runs `f` on this thread. Work it leaves to other threads is not in `cpu`.
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, Took) {
    let (wall, cpu) = (Instant::now(), thread_cpu_time());
    let out = f();
    let cpu = thread_cpu_time() - cpu;
    let wall = wall.elapsed();
    (out, Took { cpu, wall })
}

fn thread_cpu_time() -> Duration {
    clock_gettime(ClockId::ThreadCPUTime)
        .try_into()
        .expect("CPU time is not negative")
}
