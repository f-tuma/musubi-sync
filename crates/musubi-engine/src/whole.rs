//! When a collection read by delta is read whole again.
//!
//! A delta says what the provider chose to report. Google drops past events
//! from its holiday calendars without a word in the delta, and a deleted task
//! or a server's sync token may be forgotten the same way, so what a
//! collection no longer has shows only in a full read.

use std::time::Duration;

use jiff::Timestamp;
use musubi_model::CollectionId;
use musubi_model::store::CollectionState;
use musubi_model::{Storage, TenantId};

use crate::{Engine, EngineError, after};

/// How long after a full read was asked for the next delta may ask again. Until
/// then the one asked for runs or waits for its own retry, which a second
/// request would pull forward.
const ASK_AGAIN: Duration = Duration::from_secs(3600);

/// Whether a collection last read whole at `read` is due at `now` on a node
/// that runs since `started`.
///
/// Each collection has one slot per `every`, at an offset given by its id, and
/// is due from a slot that began while the node ran. So the collections of a
/// node spread over the interval, also when all of them are overdue at once (a
/// node updated, or off for long). A restart between a slot and the next delta
/// costs that slot only. A read younger than half the interval makes the slot
/// pass.
fn due(
    id: CollectionId,
    read: Option<Timestamp>,
    started: Timestamp,
    now: Timestamp,
    every: Duration,
) -> bool {
    let every = i128::try_from(every.as_nanos()).unwrap_or(i128::MAX).max(1);
    let [.., a, b, c, d, e, f, g, h] = id.to_bytes();
    let offset = i128::from(u64::from_be_bytes([a, b, c, d, e, f, g, h])) % every;
    let now = now.as_nanosecond();
    let slot = now - (now - offset).rem_euclid(every);
    let read = read.unwrap_or(Timestamp::MIN).as_nanosecond();
    slot > read.max(started.as_nanosecond()) && now - read >= every / 2
}

impl<S: Storage + 'static> Engine<S> {
    /// Whether `col` is to be read whole although its delta works.
    pub(crate) fn whole_due(&self, col: &CollectionState) -> bool {
        let every = self.inner.config.full_read_every;
        due(
            col.id,
            col.status.full_read_at,
            self.inner.started,
            self.now(),
            every,
        )
    }

    /// Queues the full read of `col` in the background lane if it is due.
    /// Called after a delta that worked.
    pub(crate) async fn whole_again(
        &self,
        tenant: TenantId,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let now = self.now();
        let asked = self.with_col(col.id, |rt| rt.whole_asked);
        if !self.whole_due(col) || asked.is_some_and(|at| after(at, ASK_AGAIN) > now) {
            return Ok(());
        }
        tracing::info!(collection = %col.id, last = ?col.status.full_read_at, "reading the whole collection again");
        self.ensure_full(tenant, col.account, col.id).await?;
        self.with_col(col.id, |rt| rt.whole_asked = Some(now));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    fn at(hours: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + hours * 3600).expect("in range")
    }

    /// Hours from `at(0)`, when the node started, at which a collection polled
    /// hourly is read whole.
    fn reads(id: u128, mut read: Option<Timestamp>, hours: i64) -> Vec<i64> {
        let id = CollectionId::from_u128(id);
        let mut out = Vec::new();
        for h in 0..hours {
            if due(id, read, at(0), at(h), DAY) {
                read = Some(at(h));
                out.push(h);
            }
        }
        out
    }

    #[test]
    fn overdue_collections_spread_over_the_interval_and_then_keep_their_slot() {
        for read in [Some(at(-24 * 30)), None] {
            let mut per_hour = [0; 24];
            // Ids as random as real ones are (SplitMix64's multiplier).
            for n in 1..=240u128 {
                let got = reads(n * 0x9e37_79b9_7f4a_7c15 % (1 << 64), read, 24 * 5);
                assert!(got[0] <= 24, "{got:?}");
                assert!(got.windows(2).all(|w| w[1] - w[0] == 24), "{got:?}");
                per_hour[got[0] as usize % 24] += 1;
            }
            let even = per_hour.iter().all(|n| (1..=30).contains(n));
            assert!(even, "{per_hour:?}");
        }
    }

    #[test]
    fn a_collection_just_read_whole_waits_at_least_half_the_interval() {
        for n in 0..24u128 {
            let first = reads(n * 3_600_000_000_000, Some(at(0)), 48)[0];
            assert!((12..=36).contains(&first), "{first}");
        }
    }
}
