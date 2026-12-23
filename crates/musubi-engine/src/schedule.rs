//! The scheduler lanes: each sleeps until its next job can be leased.
//!
//! Every way a job can become due earlier ends the sleep. With a free slot a
//! lane waits for the time [`ControlStore::next_due`] gave, on a clock that also
//! ends the wait when it is set ([`Alarm`]), and for the store's word that a job
//! became leasable earlier ([`ControlStore::on_earlier_job`]). A wake that comes
//! between the read and the wait is kept by [`Notify`]. With every slot taken it
//! waits for a slot and then reads again.
//!
//! A sleep also ends after [`MAX_SLEEP`], which bounds the delay of a job whose
//! wake was missed. That is a fault, so it is logged and counted
//! ([`LaneLoop::late_wakes`]), and the tests of the wakes run without the bound.
//!
//! A job that is due by `next_due` but that `lease_due` does not give twice in a
//! row is a fault of the store. The lane logs it and sleeps as if it had no job,
//! so it asks again when woken or after [`MAX_SLEEP`] and never spins.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::future::{Either, select};
use jiff::{SignedDuration, Timestamp};
use musubi_model::control::{Alarm, Job, JobWaker, Lane};
use musubi_model::{ControlStore, StoreError};
use tokio::sync::{Notify, Semaphore};

use crate::{EngineError, blocking};

/// How long a lane waits after a failed store call or clock before it asks
/// again. Each failure is logged.
const RETRY: Duration = Duration::from_secs(1);

/// The longest sleep of a lane with a free slot.
pub(crate) const MAX_SLEEP: Duration = Duration::from_secs(30);

/// A job due for less than this when [`MAX_SLEEP`] ends may still have its wake
/// on the way.
const LATE: SignedDuration = SignedDuration::from_secs(1);

/// One lane and how it runs a leased job.
pub(crate) struct LaneLoop<E> {
    pub control: Arc<dyn ControlStore>,
    pub clock: Arc<dyn Alarm>,
    pub lane: Lane,
    /// Jobs running at once, at least 1.
    pub slots: usize,
    pub lease_for: Duration,
    /// [`MAX_SLEEP`]; `None` in tests, so that a missed wake is never made up.
    pub max_sleep: Option<Duration>,
    /// Counts the sleeps that ended only by `max_sleep` with a job due.
    pub late_wakes: Arc<AtomicU64>,
    pub execute: E,
}

/// Runs the lane until dropped. Jobs already started go on.
pub(crate) async fn run<E, F>(l: LaneLoop<E>)
where
    E: Fn(Job) -> F,
    F: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(l.slots));
    let earlier = Arc::new(Notify::new());
    let waker: Arc<JobWaker> = {
        let (earlier, lane) = (earlier.clone(), l.lane);
        Arc::new(move |woken| {
            if woken == lane {
                earlier.notify_one();
            }
        })
    };
    l.control.on_earlier_job(Arc::downgrade(&waker));
    // When the last sleep ended by `max_sleep`, if it did.
    let mut overslept = None;
    // The due time that the last lease gave no job for. Once is no fault: the
    // job can end or be extended between the read and the lease. A job that
    // becomes leasable with the same time later comes with a wake.
    let mut refused = None;
    loop {
        // Only this loop takes slots, so what is free now stays free.
        let Ok(free) = slots.acquire().await else {
            return;
        };
        drop(free);
        let next = l.next_due().await;
        if let (Some(woke), Ok(Some(due))) = (overslept.take(), &next) {
            l.note_late(*due, woke);
        }
        let now = l.clock.now();
        let next = match next {
            Ok(Some(at)) if at <= now => match l.lease(now, slots.available_permits()).await {
                Ok(jobs) if jobs.is_empty() => {
                    if refused.replace(at) != Some(at) {
                        continue;
                    }
                    tracing::warn!(lane = ?l.lane, due = %at, "a due job cannot be leased");
                    Ok(None)
                }
                Ok(jobs) => {
                    refused = None;
                    for job in jobs {
                        let Ok(slot) = slots.clone().acquire_owned().await else {
                            return;
                        };
                        let job = (l.execute)(job);
                        tokio::spawn(async move {
                            job.await;
                            drop(slot);
                        });
                    }
                    continue;
                }
                Err(e) => Err(e),
            },
            next => {
                refused = None;
                next
            }
        };
        let (earlier, reached) = (pin!(earlier.notified()), pin!(l.sleep(next)));
        let woken = select(earlier, reached);
        // Polls `woken` first: a wake that came in time is never counted late.
        if let Either::Right(_) = select(woken, pin!(l.max_slept())).await {
            overslept = Some(l.clock.now());
        }
    }
}

impl<E> LaneLoop<E> {
    async fn next_due(&self) -> Result<Option<Timestamp>, EngineError> {
        let (control, lane) = (self.control.clone(), self.lane);
        blocking(move || Ok(control.next_due(lane)?)).await
    }

    /// `now` is the time the job was found due at.
    async fn lease(&self, now: Timestamp, free: usize) -> Result<Vec<Job>, EngineError> {
        let (control, lane, lease_for) = (self.control.clone(), self.lane, self.lease_for);
        let limit = u32::try_from(free).unwrap_or(u32::MAX);
        blocking(move || Ok(control.lease_due(lane, now, limit, lease_for)?)).await
    }

    async fn max_slept(&self) {
        match self.max_sleep {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    }

    /// Counts the sleep that `max_sleep` ended at `woke` if a job was due.
    fn note_late(&self, due: Timestamp, woke: Timestamp) {
        let by = woke.duration_since(due);
        if by < LATE {
            return;
        }
        self.late_wakes.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(lane = ?self.lane, late_ms = by.as_millis(), "no wake-up for a due job");
    }

    /// Until `next`, for ever without a job, [`RETRY`] after a failure.
    async fn sleep(&self, next: Result<Option<Timestamp>, EngineError>) {
        let failed = match next {
            Ok(None) => return std::future::pending().await,
            Ok(Some(at)) => match self.clock.reached(at).await {
                Ok(()) => return,
                Err(e) => EngineError::Store(StoreError::Io(e)),
            },
            Err(e) => e,
        };
        tracing::warn!(lane = ?self.lane, error = %failed, "scheduler lane failed; asking again");
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
