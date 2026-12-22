//! The scheduler lanes: each sleeps until its next job can be leased.
//!
//! No timer looks for jobs, so every way a job can become due earlier ends the
//! sleep. With a free slot a lane waits for the time
//! [`ControlStore::next_due`] gave, on a clock that also ends the wait when it
//! is set ([`Alarm`]), and for the store's word that a job became leasable
//! earlier ([`ControlStore::on_earlier_job`]). A wake that comes between the
//! read and the wait is kept by [`Notify`]. With every slot taken it waits for
//! a slot and then reads again.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::control::{Alarm, Job, JobWaker, Lane};
use musubi_model::{ControlStore, StoreError};
use tokio::sync::{Notify, Semaphore};

use crate::{EngineError, blocking};

/// How long a lane waits after a failed store call or clock before it asks
/// again. Each failure is logged.
const RETRY: Duration = Duration::from_secs(1);

/// One lane and how it runs a leased job.
pub(crate) struct LaneLoop<E> {
    pub control: Arc<dyn ControlStore>,
    pub clock: Arc<dyn Alarm>,
    pub lane: Lane,
    /// Jobs running at once, at least 1.
    pub slots: usize,
    pub lease_for: Duration,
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
    loop {
        // Only this loop takes slots, so what is free now stays free.
        let Ok(free) = slots.acquire().await else {
            return;
        };
        drop(free);
        let next = match l.next_due().await {
            Ok(Some(at)) if at <= l.clock.now() => match l.lease(slots.available_permits()).await {
                Ok(jobs) => {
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
            next => next,
        };
        futures_util::future::select(pin!(earlier.notified()), pin!(l.sleep(next))).await;
    }
}

impl<E> LaneLoop<E> {
    async fn next_due(&self) -> Result<Option<Timestamp>, EngineError> {
        let (control, lane) = (self.control.clone(), self.lane);
        blocking(move || Ok(control.next_due(lane)?)).await
    }

    async fn lease(&self, free: usize) -> Result<Vec<Job>, EngineError> {
        let (control, lane, lease_for) = (self.control.clone(), self.lane, self.lease_for);
        let now = self.clock.now();
        let limit = u32::try_from(free).unwrap_or(u32::MAX);
        blocking(move || Ok(control.lease_due(lane, now, limit, lease_for)?)).await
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
