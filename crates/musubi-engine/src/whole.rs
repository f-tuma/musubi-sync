//! When a collection read by delta is read whole again.
//!
//! A delta says what the provider chose to report. Google drops past events
//! from its holiday calendars without a word in the delta, and a deleted task
//! or a server's sync token may be forgotten the same way, so what a
//! collection no longer has shows only in a full read.
//!
//! Deltas go on while such a read is unfinished, however long it fails:
//!
//! - The stored cursor of a collection read whole before is the one of its
//!   deltas until the last page of the read replaces it. The position inside
//!   the read is kept in memory, so a restart begins the read again.
//! - The read goes on from its position only while no delta brought a change.
//!   Else it begins again: the rest of an older listing could undo the change.
//! - The cursor the read ends with is of its own listing, so the next delta
//!   brings what changed meanwhile once more.

use std::time::Duration;

use jiff::Timestamp;
use musubi_model::provider::Start;
use musubi_model::remote::Cursor;
use musubi_model::store::{CollectionState, Coverage};
use musubi_model::{CollectionId, ReadId, Storage, SyncError, TenantId};

use crate::jobs::Cx;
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

/// Whether the stored cursor of `col` stays the one of its deltas during a
/// full read. The first read of a collection has no delta to keep: its position
/// is stored, so it goes on after a restart.
pub(crate) fn keeps_delta(col: &CollectionState) -> bool {
    col.status.coverage == Coverage::Full
}

/// Where the read `read` of `col` goes on after a page with `cursor`, if that
/// is kept in memory instead of stored with the page.
pub(crate) fn position(
    col: &CollectionState,
    read: Option<ReadId>,
    last: bool,
    cursor: &Option<Cursor>,
) -> Option<(ReadId, Cursor)> {
    let read = read.filter(|_| !last && keeps_delta(col))?;
    Some((read, cursor.clone()?))
}

impl<S: Storage + 'static> Engine<S> {
    /// Goes on with the unfinished full read `r` of `col`, or begins it again
    /// under a new id where its position is not known or no longer valid.
    /// Returns the id of the read that got to its end.
    pub(crate) async fn resume_full(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        r: ReadId,
    ) -> Result<ReadId, EngineError> {
        let at = match keeps_delta(col) {
            false => col.cursor.clone(),
            true => match self.with_col(col.id, |rt| rt.reading.clone()) {
                Some((read, at)) if read == r => Some(at),
                _ => return self.full_read(tenant, cx, col).await,
            },
        };
        match self
            .read_pass(tenant, cx, col, at, Start::Full, Some(r))
            .await
        {
            Err(EngineError::Sync(SyncError::CursorExpired)) => {
                self.full_read(tenant, cx, col).await
            }
            res => res.map(|_| r),
        }
    }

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

    /// Queues the full read of `col` in the background lane if it is due or
    /// unfinished (a restart, a read given up). Called after a delta that
    /// worked.
    pub(crate) async fn whole_again(
        &self,
        tenant: TenantId,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let now = self.now();
        let asked = self.with_col(col.id, |rt| rt.whole_asked);
        let wanted = col.active_read.is_some() || self.whole_due(col);
        if !wanted || asked.is_some_and(|at| after(at, ASK_AGAIN) > now) {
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
