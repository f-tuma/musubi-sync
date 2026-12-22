//! Retries of deliveries that failed in passing (the provider unreachable,
//! our own store failing): each placement waits longer after every failure in
//! a row, and an account's outage shows in the log once when it starts and
//! once when it ends.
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

/// The placements whose last attempt failed in passing.
pub(super) type Retries = HashMap<(TenantId, PlacementId), Retry>;

/// A placement's failures in a row.
pub(super) struct Retry {
    account: AccountId,
    failures: u32,
    /// `None`: the next pass may try, unless the account is blocked.
    until: Option<Timestamp>,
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
