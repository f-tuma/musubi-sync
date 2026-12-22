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
    CollectionId, ItemId, PlacementId, RemoteKey, RemoteObject, Storage, StoreError, SyncError,
    TenantId, TenantStore, Validator,
};
use serde_json::json;

use super::{Ready, Seen, Sent, SentWrite, Step, Target, Worker, lock, projected, unstamped};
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
    let due = s.outstanding(echo.entity)?;
    let seen = lock(&worker.seen);
    // An outcome recorded that the outbox does not show yet. A failed one
    // may be revived: the outbox tells.
    let settled = |m| {
        placements.iter().any(|p| {
            matches!(
                seen.get(&(tenant, m, p.id)),
                Some(Seen::Done(DeliveryState::Synced | DeliveryState::Conflict))
            )
        })
    };
    Ok(match due.iter().all(|m| settled(m.pos)) {
        true => Echo::At(echo.validator),
        false => Echo::Busy,
    })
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
        // All of them: one left out would let the write through.
        let due = self.read(r.tenant, |s| s.due_deliveries(u32::MAX)).await?;
        Ok(due
            .iter()
            .filter(|d| d.placement != r.p && d.kind == kind)
            .filter(|d| self.unsure(r.tenant, d.placement, d))
            .filter_map(|d| self.unanswered_create(r.tenant, d))
            .any(|(col, target)| {
                col == r.col.remote.remote && target.map(unstamped).as_ref() == Some(&content)
            }))
    }

    /// Where the create last sent for `d` went and what it carried; `None`
    /// for another write, an answered create, or one that cannot be read
    /// (that delivery fails on it and sends nothing).
    fn unanswered_create(
        &self,
        tenant: TenantId,
        d: &DueDelivery,
    ) -> Option<(CollectionRef, Option<patch::Map>)> {
        if let Some(Seen::Sent { write: Some(w), .. }) =
            lock(&self.inner.delivery.seen).get(&(tenant, d.mutation, d.placement))
        {
            return match &w.req.op {
                WriteOp::Create { collection, .. } if w.answered.is_none() => {
                    Some((collection.clone(), w.target.clone()))
                }
                _ => None,
            };
        }
        let w: SentWrite = serde_json::from_str(d.sent.as_deref()?).ok()?;
        (w.op == "create" && w.validator.is_none()).then_some((w.collection, w.target))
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
            if !self.bind_created(r, first, Some(known)).await? {
                return Ok(Step::Wait);
            }
            if !same {
                self.incoming(tenant, cx, r.col, o).await?;
            }
        }
        if !live.is_empty() {
            let (sub, target) = (r.t.with(live), sent.target.as_ref());
            let step = self
                .delivered(tenant, p, &sub, None, gone, target, &r.rec)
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
