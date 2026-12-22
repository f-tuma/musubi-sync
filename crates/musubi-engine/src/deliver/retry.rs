//! Retries of deliveries that failed in passing (the provider unreachable,
//! our own store failing): each placement waits longer after every failure in
//! a row, and an account's outage shows in the log once when it starts and
//! once when it ends.
//!
//! A request of the account that works shows the provider is back: it brings
//! [`EASE`] of the account's waiting placements due, and each delivery of
//! theirs that works the next ones, so a recovered provider gets them as fast
//! as it answers and never all at once. A placement brought forward is so
//! again only when its own delay ran out and a read of the account failed
//! after that, so a write the provider refuses keeps its growing delay however
//! often reads fail and work. A `Retry-After` still running holds them all.
//!
//! In memory, like every runtime backoff of the engine: a restart tries each
//! placement once more at once. A provider's own `Retry-After` replaces the
//! placement's delay.

use std::collections::HashMap;
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::store::DueDelivery;
use musubi_model::{AccountId, PlacementId, Storage, TenantId};

use super::{RECOVERY, Step, lock};
use crate::Engine;
use crate::jobs::backoff;

/// Longest delay between two attempts at a placement: how late, at most, an
/// edit leaves after a long outage ended (plus one recovery pass).
const RETRY_CAP: Duration = Duration::from_secs(15 * 60);

/// Waiting placements one working request of their account brings due.
const EASE: usize = 2;

/// The placements whose last attempt failed in passing.
pub(super) type Retries = HashMap<(TenantId, PlacementId), Retry>;

/// A placement's failures in a row.
pub(super) struct Retry {
    account: AccountId,
    failures: u32,
    /// `None`: the next pass may try, unless the account is blocked.
    until: Option<Timestamp>,
    /// Already brought forward; a failed read ends that once the placement's
    /// own delay ran out.
    eased: bool,
}

/// The delay after the `n`th failure in a row; the first retry is the next pass's.
fn delay(n: u32) -> Option<Duration> {
    (n > 1).then(|| backoff(RECOVERY, n - 1).min(RETRY_CAP))
}

fn failing(m: &Retries, a: AccountId) -> bool {
    m.values().any(|r| r.account == a)
}

fn ended(account: AccountId) {
    tracing::warn!(%account, "no delivery of the account fails in passing any more");
}

impl<S: Storage + 'static> Engine<S> {
    /// The placement's delay after its last failure still runs.
    pub(super) fn backing_off(&self, tenant: TenantId, p: PlacementId) -> bool {
        lock(&self.inner.delivery.retries)
            .get(&(tenant, p))
            .and_then(|r| r.until)
            .is_some_and(|u| u > self.now())
    }

    /// The placement's failures in a row.
    pub(super) fn failures(&self, tenant: TenantId, p: PlacementId) -> u32 {
        let m = lock(&self.inner.delivery.retries);
        m.get(&(tenant, p)).map_or(0, |r| r.failures)
    }

    /// The application asked for the placement: its delay is over.
    pub(super) fn retry_now(&self, tenant: TenantId, p: PlacementId) {
        if let Some(r) = lock(&self.inner.delivery.retries).get_mut(&(tenant, p)) {
            r.until = None;
        }
    }

    /// A request of the account worked: the next of its waiting placements
    /// are due now, the one due soonest first.
    pub(crate) fn account_answers(&self, tenant: TenantId, account: AccountId) {
        let mut m = lock(&self.inner.delivery.retries);
        let mut waiting: Vec<_> = m
            .iter_mut()
            .filter(|((t, _), r)| *t == tenant && r.account == account && !r.eased)
            .map(|((_, p), r)| (r.until, *p, r))
            .collect();
        if waiting.is_empty() {
            return;
        }
        waiting.sort_unstable_by_key(|(until, p, _)| (*until, *p));
        for (_, _, r) in waiting.into_iter().take(EASE) {
            r.until = None;
            r.eased = true;
        }
        drop(m);
        self.wake_delivery(tenant);
    }

    /// A read of the account failed in passing: the next request that works is
    /// news again to the placements whose delay after their last attempt ran
    /// out. For the others it is not: a write refused time after time would
    /// follow the failures of the reads instead of its own delay.
    pub(crate) fn account_fails(&self, account: AccountId) {
        let now = self.now();
        for r in lock(&self.inner.delivery.retries).values_mut() {
            if r.account == account && r.until.is_some_and(|u| u <= now) {
                r.eased = false;
            }
        }
    }

    /// Takes in how an attempt that got to the provider calls ended.
    pub(super) fn note_attempt(
        &self,
        tenant: TenantId,
        p: PlacementId,
        account: AccountId,
        step: &Step,
    ) {
        let mut m = lock(&self.inner.delivery.retries);
        match step {
            Step::Down(e) => {
                if !failing(&m, account) {
                    tracing::warn!(%account, error = %e, "deliveries of the account fail in passing; each is retried with a growing delay");
                }
                let r = m.entry((tenant, p)).or_insert(Retry {
                    account,
                    failures: 0,
                    until: None,
                    eased: false,
                });
                r.failures = r.failures.saturating_add(1);
                r.until = delay(r.failures).map(|d| crate::after(self.now(), d));
            }
            Step::Limited => {
                if let Some(r) = m.get_mut(&(tenant, p)) {
                    r.until = None;
                }
            }
            // Neither delivered nor given up: an outage goes on.
            Step::Wait => {}
            Step::Done | Step::Again | Step::Answered | Step::GivenUp => {
                if m.remove(&(tenant, p)).is_some() && !failing(&m, account) {
                    ended(account);
                }
            }
        }
        drop(m);
        if matches!(step, Step::Done | Step::Answered) {
            self.account_answers(tenant, account);
        }
    }

    /// Drops the retries of `tenant`'s placements that have nothing due any
    /// more (`listed`: everything it has due), so an outage ends with them.
    pub(super) fn keep_retries(&self, tenant: TenantId, listed: &[DueDelivery]) {
        let mut m = lock(&self.inner.delivery.retries);
        let mut left: Vec<AccountId> = Vec::new();
        m.retain(|&(t, p), r| {
            let keep = t != tenant || listed.iter().any(|d| d.placement == p);
            if !keep && !left.contains(&r.account) {
                left.push(r.account);
            }
            keep
        });
        for a in left {
            if !failing(&m, a) {
                ended(a);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_from_the_recovery_pass_to_the_cap() {
        let secs: Vec<u64> = (1..=8)
            .map(|n| delay(n).map_or(0, |d| d.as_secs()))
            .collect();
        assert_eq!(secs, [0, 30, 60, 120, 240, 480, 900, 900]);
        assert_eq!(delay(u32::MAX), Some(RETRY_CAP));
    }
}
