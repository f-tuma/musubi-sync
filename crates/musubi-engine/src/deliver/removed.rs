//! The deliveries of an account being removed: each one that has not ended
//! ends `failed` with reason [`ACCOUNT_REMOVED`], and none is sent again.

use std::collections::BTreeMap;

use musubi_model::store::{DeliveryState, DueDelivery, Include};
use musubi_model::{CollectionId, PlacementId, Storage, TenantId, TenantStore};
use serde_json::json;

use super::{Seen, lock};
use crate::{Engine, EngineError};

/// Reason of a delivery ended by the removal of its account.
pub(crate) const ACCOUNT_REMOVED: &str = "account_removed";

/// Message of a delivery ended by the removal after its write was sent.
pub(crate) const MAY_HAVE_IT: &str =
    "the account was removed after the write was sent; the provider may have it";

impl<S: Storage + 'static> Engine<S> {
    /// Ends every delivery to `cols` (the collections of an account marked
    /// `Removing`) that is pending, sent or uncertain, or failed in a way a
    /// sign-in would revive: `failed` with reason [`ACCOUNT_REMOVED`]. A placement with a delivery task running is
    /// waited for, so a write on its way is answered before its delivery
    /// ends; the task's next attempt finds the account `Removing` and sends
    /// nothing. Without a record log nothing is delivered and nothing ends.
    pub(crate) async fn end_deliveries(
        &self,
        tenant: TenantId,
        cols: Vec<CollectionId>,
    ) -> Result<(), EngineError> {
        let d = &self.inner.delivery;
        if d.log().is_none() || cols.is_empty() {
            return Ok(());
        }
        loop {
            let idle = d.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            let seen = lock(&d.seen).clone();
            let cols = cols.clone();
            let open = self
                .read(tenant, move |s| {
                    let mut by: BTreeMap<PlacementId, Vec<DueDelivery>> = BTreeMap::new();
                    for r in s
                        .due_deliveries(u32::MAX)?
                        .into_iter()
                        .chain(s.revivable()?)
                    {
                        // Recorded by this process, not applied yet.
                        if matches!(
                            seen.get(&(tenant, r.mutation, r.placement)),
                            Some(Seen::Done(_))
                        ) {
                            continue;
                        }
                        by.entry(r.placement).or_default().push(r);
                    }
                    let mut open = Vec::new();
                    for (p, rows) in by {
                        let inc = Include {
                            placements: true,
                            raw: false,
                        };
                        let Some(e) = s.entity(rows[0].entity, inc)? else {
                            continue;
                        };
                        if e.placements
                            .iter()
                            .any(|pl| pl.id == p && cols.contains(&pl.collection))
                        {
                            open.push((p, rows));
                        }
                    }
                    Ok(open)
                })
                .await?;
            if open.is_empty() {
                return Ok(());
            }
            let mut waits = false;
            for (p, rows) in open {
                if !lock(&d.busy).insert(p) {
                    waits = true;
                    continue;
                }
                let r = self.end_removed(tenant, p, rows).await;
                lock(&d.busy).remove(&p);
                d.idle.notify_waiters();
                r?;
            }
            if waits {
                idle.await;
            }
        }
    }

    /// Fails `rows` of placement `p` (a revivable failure takes the new
    /// reason); a sent or uncertain one may have
    /// reached the provider, and its message says so.
    async fn end_removed(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: Vec<DueDelivery>,
    ) -> Result<(), EngineError> {
        let (unsure, pending): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|r| matches!(r.state, DeliveryState::Sent | DeliveryState::Uncertain));
        let o = json!({ "reason": ACCOUNT_REMOVED });
        self.settle(tenant, p, &pending, DeliveryState::Failed, Some(o))
            .await?;
        let o = json!({
            "reason": ACCOUNT_REMOVED,
            "message": MAY_HAVE_IT,
        });
        self.settle(tenant, p, &unsure, DeliveryState::Failed, Some(o))
            .await
    }
}
