//! The node's clock.

use async_trait::async_trait;
use jiff::Timestamp;
use musubi_model::control::Alarm;
use musubi_model::provider::Clock;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};
use tokio::io::unix::AsyncFd;

/// The system's wall clock.
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

#[async_trait]
impl Alarm for SystemClock {
    /// A `timerfd` on `CLOCK_REALTIME` with an absolute time: the kernel fires
    /// it by the wall clock, whether that got there by itself, was set or went
    /// on while the machine slept. Tokio's timers count monotonic time.
    async fn reached(&self, at: Timestamp) -> std::io::Result<()> {
        if at <= self.now() {
            return Ok(());
        }
        let timer = timerfd_create(
            TimerfdClockId::Realtime,
            TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
        )?;
        let once = Itimerspec {
            it_interval: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: Timespec {
                tv_sec: at.as_second(),
                tv_nsec: at.subsec_nanosecond().into(),
            },
        };
        timerfd_settime(&timer, TimerfdTimerFlags::ABSTIME, &once)?;
        #[expect(
            deprecated,
            reason = "its replacement is `unsafe`, forbidden here; an `OwnedFd` meets the condition"
        )]
        let timer = AsyncFd::with_interest(timer, tokio::io::Interest::READABLE)?;
        drop(timer.readable().await?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan;

    use super::*;

    #[tokio::test]
    async fn reached_returns_at_the_time_and_not_before() {
        for wait in [1, 30, 150] {
            let at = Timestamp::now() + wait.milliseconds();
            SystemClock.reached(at).await.unwrap();
            assert!(Timestamp::now() >= at, "{wait} ms: too early");
        }
        // Times gone by return at once, the farthest ones never.
        for at in [Timestamp::now(), Timestamp::UNIX_EPOCH, Timestamp::MIN] {
            SystemClock.reached(at).await.unwrap();
        }
        let never = SystemClock.reached(Timestamp::MAX);
        let never = tokio::time::timeout(std::time::Duration::from_millis(50), never).await;
        assert!(never.is_err());
    }
}
