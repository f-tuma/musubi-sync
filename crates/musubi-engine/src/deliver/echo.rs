//! Edits of the echo of our own create.
//!
//! Where the provider names a created object itself (Google Tasks, People),
//! an ingest may see it before our create's answer and make an entity of it,
//! which a client may edit. Recording the answer ends that entity and moves
//! its key to our item, so the answer waits until every edit of the echo is
//! settled: they reach the provider as what they are, edits of the object at
//! that key, and are reported as they end. Then the object is read again and
//! comes in on our entity, with those edits.
//!
//! The answer is kept meanwhile as a new durable `Sent` that names the
//! provider's key ([`Sent::answered`]): `locate` finds a create by its
//! content and would miss the edited object, and the create would go out twice.
//!
//! Until then, while the create's answer is lost, that search is all there
//! is: edits and deletes of an item that still is what such a create sent
//! wait for it ([`Engine::may_be_unlocated`]).

use std::sync::Arc;

use musubi_model::patch;
use musubi_model::remote::{CollectionRef, RemoteRef};
use musubi_model::store::{DeliveryState, DueDelivery, Include};
use musubi_model::write::{WriteOp, WriteRequest};
use musubi_model::{
    CollectionId, EntityKind, ItemId, PlacementId, RemoteKey, RemoteObject, Storage, StoreError,
    SyncError, TenantId, TenantStore, Validator,
};
use serde_json::json;

use super::{Ready, Seen, Sent, SentWrite, Step, Target, Worker, lock, projected, unstamped};
use crate::asof::AsOf;
use crate::jobs::Cx;
use crate::{Engine, EngineError, ingest, overlay};

/// Stands for the version our create made when only a later one was seen;
/// no provider's validator starts with `musubi:`.
const UNKNOWN: &str = "musubi:created";

pub(super) fn unknown() -> Validator {
    Validator(UNKNOWN.into())
}

/// The key the provider gave the object of our create.
pub(super) struct Named {
    pub col: CollectionId,
    pub key: RemoteKey,
    /// Our provisional item.
    pub ours: ItemId,
    /// The version of the other item at `key` that is taken in already.
    pub known: Validator,
}

/// The other item at the key of our created object.
enum Echo {
    None,
    /// Edits of it are on their way.
    Busy,
    /// At this version, deleted ones included.
    At(Validator),
}

impl Named {
    /// Our item may take the key: no edit of an echo is on its way, and the
    /// echo is not past the version known. The caller holds the tenant's
    /// accept lock (`st`).
    pub(super) fn free<T: TenantStore>(
        &self,
        s: &T,
        st: &overlay::State,
        worker: &Worker,
        tenant: TenantId,
    ) -> Result<bool, StoreError> {
        Ok(
            match find(s, st, worker, tenant, self.col, &self.key, self.ours)? {
                Echo::None => true,
                Echo::Busy => false,
                Echo::At(v) => v == self.known,
            },
        )
    }
}

fn find<T: TenantStore>(
    s: &T,
    st: &overlay::State,
    worker: &Worker,
    tenant: TenantId,
    col: CollectionId,
    key: &RemoteKey,
    ours: ItemId,
) -> Result<Echo, StoreError> {
    let at = s.items_by_remote(col, std::slice::from_ref(key))?;
    let Some(echo) = at.into_iter().find(|e| e.item != ours) else {
        return Ok(Echo::None);
    };
    if echo.tombstone {
        return Ok(Echo::At(echo.validator));
    }
    if st.last(echo.entity).is_some() {
        return Ok(Echo::Busy);
    }
    let inc = Include {
        placements: true,
        raw: false,
    };
    let placements = s
        .entity(echo.entity, inc)?
        .map(|e| e.placements)
        .unwrap_or_default();
    let p = placements.iter().find(|p| p.item == echo.item);
    for m in s.outstanding(echo.entity)? {
        let of = s.deliveries_of(m.pos)?;
        let seen = lock(&worker.seen);
        if !p.is_some_and(|p| settled(&of, p.id, |p| seen.get(&(tenant, m.pos, p)))) {
            return Ok(Echo::Busy);
        }
    }
    Ok(Echo::At(echo.validator))
}

/// Of the deliveries of a mutation, the one to `p` will not reach the
/// provider any more; those to other placements write other objects. A
/// failed one may be revived.
fn settled<'a>(
    of: &[DueDelivery],
    p: PlacementId,
    seen: impl Fn(PlacementId) -> Option<&'a Seen>,
) -> bool {
    let state = match seen(p) {
        // Recorded; the outbox may not show it yet.
        Some(Seen::Done(s)) => Some(*s),
        Some(Seen::Sent { .. }) => None,
        None => of.iter().find(|d| d.placement == p).map(|d| d.state),
    };
    matches!(
        state,
        Some(DeliveryState::Synced | DeliveryState::Conflict | DeliveryState::Cancelled)
    )
}

impl<S: Storage + 'static> Engine<S> {
    /// The item may be the object of a create of ours whose answer is lost,
    /// at a provider that names objects itself: its content is what the
    /// create sent. A write to it would hide the object from the create's
    /// `locate`, which finds it by that content, so it waits until the create
    /// is located or left to the application (`uncertain`).
    pub(super) async fn may_be_unlocated(&self, r: &Ready<'_>) -> Result<bool, EngineError> {
        let kind = r.item.kind;
        let descriptor = r.provider.descriptor();
        let named = descriptor.kinds.iter().find(|k| k.kind == kind);
        if named.is_some_and(|k| k.client_id.is_some()) {
            return Ok(false);
        }
        // `None` for a provisional item: nothing at the provider to hide.
        let Some(content) = ingest::provider_state(r.item, &r.codecs, self.index())
            .and_then(|doc| projected(&r.wf, &doc))
            .map(unstamped)
        else {
            return Ok(false);
        };
        let lost = self.lost_creates(r.tenant, r.p, kind).await?;
        Ok(lost.into_iter().any(|(col, target)| {
            col == r.col.remote.remote && target.map(unstamped).as_ref() == Some(&content)
        }))
    }

    /// Where the creates of `kind` to other placements than `p` that may have
    /// reached the provider without an answer went, and what they carried.
    /// They are other entities', so nothing of `p`'s own leads to them: read
    /// are what this process sent and the outbox's `sent` rows. One that
    /// cannot be read is left out: its delivery fails on it and sends nothing.
    async fn lost_creates(
        &self,
        tenant: TenantId,
        p: PlacementId,
        kind: EntityKind,
    ) -> Result<Vec<(CollectionRef, Option<patch::Map>)>, EngineError> {
        // Before `seen`: what is sent meanwhile is there.
        let sent = self.read(tenant, move |s| s.sent_deliveries(kind)).await?;
        let seen = lock(&self.inner.delivery.seen);
        let before = sent
            .iter()
            .filter(|d| d.placement != p && !seen.contains_key(&(tenant, d.mutation, d.placement)))
            .filter_map(|d| serde_json::from_str::<SentWrite>(d.sent.as_deref()?).ok())
            .filter(|w| w.op == "create" && w.validator.is_none())
            .map(|w| (w.collection, w.target));
        let here = seen.iter().filter_map(|((t, _, q), s)| match s {
            Seen::Sent {
                clean: false,
                write: Some(w),
            } if *t == tenant && *q != p && w.req.kind == kind && w.answered.is_none() => {
                match &w.req.op {
                    WriteOp::Create { collection, .. } => {
                        Some((collection.clone(), w.target.clone()))
                    }
                    _ => None,
                }
            }
            _ => None,
        });
        Ok(before.chain(here).collect())
    }

    /// Our create `t.rows` made the object at `key`, in version `made`, and
    /// an echo may hold that key or the object has changed since: recorded,
    /// and the rows wait, `sent`, for [`Engine::rejoin`].
    pub(super) async fn answered(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        key: RemoteKey,
        made: Validator,
    ) -> Result<Step, EngineError> {
        let item = t.item.as_ref().ok_or(StoreError::NotFound)?;
        let sent = self.sent_write(tenant, p, &t.rows, t, item)?;
        let WriteOp::Create {
            collection, body, ..
        } = sent.req.op
        else {
            let why = format!("the write to placement {p} is no create, but has an echo");
            return Err(StoreError::Corrupt(why).into());
        };
        let op = WriteOp::create(collection, key, body);
        let write = Sent {
            req: WriteRequest::new(sent.req.kind, op, sent.req.sent_at),
            target: sent.target,
            answered: Some(made),
        };
        self.sent(tenant, p, &t.rows, Some(Arc::new(write)))
            .await?
            .map_err(|why| StoreError::Backend(why.into()))?;
        Ok(Step::Answered)
    }

    /// Records the create `sent`, which the provider answered with version
    /// `made`, once its echo is settled: our item takes the key with what we
    /// created, and what the object is now comes in as a change over it.
    pub(super) async fn rejoin(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        sent: &Sent,
        made: &Validator,
        rows: Vec<DueDelivery>,
    ) -> Result<Step, EngineError> {
        let (tenant, p) = (r.tenant, r.p);
        let WriteOp::Create {
            collection,
            client_key: key,
            body,
            ..
        } = &sent.req.op
        else {
            return Err(StoreError::Corrupt(format!("placement {p}: no create")).into());
        };
        let (ov, worker) = (self.inner.overlays.of(tenant), self.inner.delivery.clone());
        let (col, ours, k) = (r.item.collection, r.item.id, key.clone());
        let echo = self
            .read(tenant, move |s| {
                find(s, &ov.lock(), &worker, tenant, col, &k, ours)
            })
            .await?;
        // Taken before the read, so an edit that lands during it is noticed.
        let known = match echo {
            Echo::Busy => return Ok(Step::Wait),
            Echo::At(v) => v,
            Echo::None => made.clone(),
        };
        let (stale, live): (Vec<DueDelivery>, Vec<DueDelivery>) =
            rows.into_iter().partition(|row| row.stale);
        let at = RemoteRef {
            collection: collection.clone(),
            key: key.clone(),
        };
        let created = RemoteObject::new(key.clone(), sent.req.kind, made.clone(), body.clone());
        let now = match self.read_applied(r, cx, vec![at]).await {
            Ok(mut v) => v.pop(),
            // Created for certain: the next sync brings what it is now.
            Err(EngineError::Sync(SyncError::Permanent(m))) => {
                tracing::warn!(tenant = %tenant, placement = %p, error = %m, "a created object cannot be read back; recorded as sent");
                Some(created.clone())
            }
            Err(e) => {
                let sub = r.t.with(live.into_iter().chain(stale).collect());
                return self.locate_error(r, &sub, e).await;
            }
        };
        let gone = now.is_none();
        if let Some(o) = now {
            let same = o.validator == *made || self.matches(&r.wf, cx, &o, sent.target.as_ref());
            let first = if same { o.clone() } else { created };
            if !self.bind_created(r, cx, first, Some(known)).await? {
                return Ok(Step::Wait);
            }
            if !same {
                let asof = AsOf::over(o.key.clone(), made.clone());
                self.incoming(tenant, cx, r.col, o, asof).await?;
            }
        }
        if !live.is_empty() {
            let (sub, target) = (r.t.with(live), sent.target.as_ref());
            let step = self
                .delivered(tenant, p, &sub, None, gone, target, cx)
                .await?;
            if !matches!(step, Step::Done) {
                return Ok(step);
            }
        }
        if !stale.is_empty() {
            let o = json!({ "reason": "merge" });
            self.settle(tenant, p, &stale, DeliveryState::Conflict, Some(o))
                .await?;
        }
        Ok(Step::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musubi_model::EntityId;
    use musubi_model::store::Pos;

    /// An edit delivered to another placement is still on its way to `P`.
    #[test]
    fn a_mutation_is_settled_by_its_delivery_to_the_placement() {
        let (p, q) = (PlacementId::from_u128(1), PlacementId::from_u128(2));
        let row = |placement, state| DueDelivery {
            id: 1,
            mutation: Pos(1),
            placement,
            remote_key: None,
            state,
            sent: None,
            outcome: None,
            stale: false,
            attempts: 0,
            sent_at: None,
            entity: EntityId::from_u128(3),
            kind: EntityKind::Task,
        };
        use DeliveryState::{Failed, Pending, Synced};
        let done = Seen::Done(Synced);
        let none = |_| None;
        assert!(!settled(&[row(p, Pending), row(q, Synced)], p, none));
        assert!(settled(&[row(p, Synced), row(q, Pending)], p, none));
        assert!(!settled(&[row(p, Failed)], p, none));
        assert!(!settled(&[row(q, Synced)], p, none));
        // What this process recorded goes before the outbox.
        let of = [row(p, Pending), row(q, Pending)];
        assert!(!settled(&of, p, |x| (x == q).then_some(&done)));
        assert!(settled(&of, p, |x| (x == p).then_some(&done)));
        let sent = Seen::Sent {
            clean: false,
            write: None,
        };
        assert!(!settled(&[row(p, Synced)], p, |_| Some(&sent)));
    }
}
