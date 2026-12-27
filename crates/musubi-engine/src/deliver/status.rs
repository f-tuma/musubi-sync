//! What became of a mutation (docs/plan/phase3.md K9): its deliveries as the
//! outbox and this process know them, and waiting for them to end.

use futures_util::future::{Either, select};
use musubi_model::store::{DeliveryState, DueDelivery, MutationOp, Pos};
use musubi_model::{
    EntityId, EntityKind, MutationError, PlacementId, Storage, TenantId, TenantStore,
};
use tokio::time::Instant;

use super::{Seen, lock};
use crate::{Engine, EngineError, blocking};

/// A mutation as `GET /v1/mutations/{id}` shows it.
#[derive(Debug, Clone)]
pub struct MutationStatus {
    /// Its entity.
    pub entity: EntityId,
    /// The entity's kind.
    pub kind: EntityKind,
    /// What it does.
    pub op: MutationOp,
    /// The outbox has it; until then only the overlay does, and it has no
    /// deliveries yet.
    pub applied: bool,
    /// Its deliveries, one per placement, as the outbox has them; `sent`
    /// once this process recorded it, before the applier applied it. The
    /// outcome of one that waits for its collection's first listing says so.
    pub deliveries: Vec<DueDelivery>,
}

impl MutationStatus {
    /// Every delivery to one of `placements` (all of them when empty) has
    /// ended: nothing more happens to it without the application or a
    /// sign-in.
    pub fn delivered(&self, placements: &[PlacementId]) -> bool {
        self.applied
            && self
                .deliveries
                .iter()
                .filter(|d| placements.is_empty() || placements.contains(&d.placement))
                .all(|d| !matches!(d.state, DeliveryState::Pending | DeliveryState::Sent))
    }
}

impl<S: Storage + 'static> Engine<S> {
    /// The durable mutation at `pos` of `tenant`; `None` if the tenant has
    /// none there (never accepted, another tenant's, pruned), and
    /// `LostInRestore` for a position of the tenant a restore lost (plan 3.5).
    pub async fn mutation(
        &self,
        tenant: TenantId,
        pos: Pos,
    ) -> Result<Option<MutationStatus>, EngineError> {
        self.replay(tenant).await?;
        let ov = self.inner.overlays.of(tenant);
        let storage = self.inner.storage.clone();
        let found = blocking(move || {
            // The overlay first: what it drains, the outbox has by then.
            let pending = ov.lock().find(pos).map(|(entity, x)| MutationStatus {
                entity,
                kind: x.kind,
                op: x.change.op,
                applied: false,
                deliveries: Vec::new(),
            });
            let store = storage.open(tenant)?;
            if let Some(m) = store.mutation(pos)? {
                return Ok(Some(MutationStatus {
                    entity: m.entity,
                    kind: m.kind,
                    op: m.op,
                    applied: true,
                    deliveries: store.deliveries_of(pos)?,
                }));
            }
            if pending.is_some() {
                return Ok(pending);
            }
            if store.lost_in_restore(pos)? {
                return Err(MutationError::LostInRestore.into());
            }
            Ok(None)
        })
        .await?;
        // An outcome with a reason shows once applied (the applier cues a
        // projection then, which wakes `wait_delivered`); `synced`, which has
        // none, and a `Sent` at once.
        Ok(found.map(|mut m| {
            let seen = lock(&self.inner.delivery.seen);
            for d in &mut m.deliveries {
                match seen.get(&(tenant, pos, d.placement)) {
                    Some(Seen::Sent { .. }) if d.state == DeliveryState::Pending => {
                        d.state = DeliveryState::Sent;
                    }
                    Some(Seen::Done(DeliveryState::Synced))
                        if matches!(d.state, DeliveryState::Pending | DeliveryState::Sent) =>
                    {
                        d.state = DeliveryState::Synced;
                    }
                    _ => {}
                }
                if matches!(d.state, DeliveryState::Pending | DeliveryState::Sent)
                    && let Some(why) = self.unlisted(tenant, d)
                {
                    d.outcome = Some(why);
                }
            }
            m
        }))
    }

    /// Waits until the deliveries of the mutation at `pos` to `placements`
    /// (all when empty) ended ([`MutationStatus::delivered`]) or `until`
    /// passed, and returns the mutation as it is then.
    pub async fn wait_delivered(
        &self,
        tenant: TenantId,
        pos: Pos,
        placements: &[PlacementId],
        until: Instant,
    ) -> Result<Option<MutationStatus>, EngineError> {
        let mut projected = self.inner.overlays.of(tenant).watch();
        loop {
            // Registered before the read, so an outcome between them wakes it.
            let settled = self.inner.delivery.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            projected.borrow_and_update();
            let m = self.mutation(tenant, pos).await?;
            match &m {
                Some(s) if !s.delivered(placements) => {}
                _ => return Ok(m),
            }
            // A projection applies a mutation without deliveries, too.
            let changed = std::pin::pin!(projected.changed());
            match tokio::time::timeout_at(until, select(settled, changed)).await {
                // The overlay's sender is gone with its tenant: nothing projects any more.
                Ok(Either::Right((Err(_), _))) | Err(_) => return Ok(m),
                Ok(_) => {}
            }
        }
    }
}
