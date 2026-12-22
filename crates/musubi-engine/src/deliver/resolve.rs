//! The application's answer to an `uncertain` delivery and to a conflict
//! (docs/plan/phase3.md K9, 5.3).

use std::collections::HashSet;
use std::sync::Mutex;

use musubi_model::remote::RemoteRef;
use musubi_model::store::{DeliveryState, DueDelivery, Pos};
use musubi_model::write::WriteOp;
use musubi_model::{PlacementId, RemoteKey, Storage, StoreError, TenantId, TenantStore};
use serde_json::Value;

use super::echo::unknown;
use super::{Seen, lock};
use crate::{Engine, EngineError};

/// What to do with an `uncertain` delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolve {
    /// The candidate with this key is our write: pair the delivery with it.
    Adopt(RemoteKey),
    /// Send the write again; the provider may then have it twice.
    Resend,
}

/// What [`Engine::resolve`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Adopted, or sent again (the delivery worker sends it).
    Done,
    /// The mutation has no `uncertain` delivery.
    NotUncertain,
    /// `Adopt` of a key that is no candidate of the delivery, or that the
    /// provider no longer has.
    NoSuchCandidate,
    /// A delivery task holds the placement; ask again.
    Busy,
}

/// Holds a placement against delivery tasks while it is resolved.
struct Held<'a>(&'a Mutex<HashSet<PlacementId>>, PlacementId);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

/// The candidates of an `uncertain` outcome (`{"reason": "ambiguous", "candidates": [key, …]}`).
pub fn candidates(outcome: Option<&str>) -> Vec<String> {
    let v: Option<Value> = outcome.and_then(|o| serde_json::from_str(o).ok());
    v.as_ref()
        .and_then(|v| v["candidates"].as_array())
        .map(|c| {
            c.iter()
                .filter_map(|k| k.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

impl<S: Storage + 'static> Engine<S> {
    /// Resolves the `uncertain` deliveries of the mutation at `pos` as the
    /// application decided (`POST /v1/mutations/{id}/resolve`). The other
    /// uncertain deliveries of the same placement shared the write and are
    /// resolved with it.
    pub async fn resolve(
        &self,
        tenant: TenantId,
        pos: Pos,
        how: Resolve,
    ) -> Result<Resolved, EngineError> {
        self.replay(tenant).await?;
        let rows = self.read(tenant, move |s| s.deliveries_of(pos)).await?;
        let mut placements: Vec<PlacementId> = rows
            .iter()
            .filter(|r| r.state == DeliveryState::Uncertain)
            .map(|r| r.placement)
            .collect();
        placements.dedup();
        if placements.is_empty() {
            return Ok(Resolved::NotUncertain);
        }
        for p in placements {
            let r = self.resolve_placement(tenant, p, &how).await?;
            if r != Resolved::Done {
                return Ok(r);
            }
        }
        self.wake_delivery(tenant);
        Ok(Resolved::Done)
    }

    async fn resolve_placement(
        &self,
        tenant: TenantId,
        p: PlacementId,
        how: &Resolve,
    ) -> Result<Resolved, EngineError> {
        let busy = &self.inner.delivery.busy;
        if !lock(busy).insert(p) {
            return Ok(Resolved::Busy);
        }
        let _held = Held(busy, p);
        self.retry_now(tenant, p);
        // The outbox shows the `uncertain` outcomes: what this process
        // remembers of them adds nothing, and would hide them from `load`.
        let done = Seen::Done(DeliveryState::Uncertain);
        lock(&self.inner.delivery.seen).retain(|&(t, _, q), s| (t, q) != (tenant, p) || *s != done);
        let Some(t) = self.load(tenant, p).await? else {
            return Ok(Resolved::NotUncertain);
        };
        let rows: Vec<DueDelivery> = t
            .rows
            .iter()
            .filter(|r| r.state == DeliveryState::Uncertain)
            .cloned()
            .collect();
        if rows.is_empty() {
            return Ok(Resolved::NotUncertain);
        }
        let key = match how {
            Resolve::Resend => {
                // A `Sent` without a write: clean, so the next attempt sends anew.
                self.sent(tenant, p, &rows, None)
                    .await?
                    .map_err(|why| StoreError::Backend(why.into()))?;
                return Ok(Resolved::Done);
            }
            Resolve::Adopt(key) => key,
        };
        let listed = rows
            .iter()
            .any(|r| candidates(r.outcome.as_deref()).contains(&key.0));
        let (true, Some(item), Some(col)) = (listed, &t.item, &t.col) else {
            return Ok(Resolved::NoSuchCandidate);
        };
        let rec = self
            .account(col.account)
            .await?
            .ok_or(StoreError::NotFound)?;
        let cx = self.cx(&rec, self.revision(rec.id), false).await?;
        let want = RemoteRef {
            collection: col.remote.remote.clone(),
            key: key.clone(),
        };
        let Some(object) = self
            .fetch(&cx, vec![want])
            .await?
            .into_iter()
            .find(|o| &o.key == key)
        else {
            return Ok(Resolved::NoSuchCandidate);
        };
        // Adopted either way: while an echo of the object has edits on their
        // way, the delivery worker finishes the record (`echo`).
        let sub = t.with(rows);
        let sent = self.sent_write(tenant, p, &sub.rows, &sub, item)?;
        let wf = cx.codecs.writer(object.kind);
        let named =
            matches!(&sent.req.op, WriteOp::Create { client_key, .. } if *client_key != object.key);
        let same = wf.is_some_and(|wf| self.matches(&wf, &cx, &object, sent.target.as_ref()));
        if named && !same {
            // Changed since our create made it (an edit of its echo landed).
            self.answered(tenant, p, &sub, object.key, unknown())
                .await?;
            return Ok(Resolved::Done);
        }
        self.delivered(
            tenant,
            p,
            &sub,
            Some(object),
            false,
            sent.target.as_ref(),
            &rec,
        )
        .await?;
        Ok(Resolved::Done)
    }

    /// Marks the conflict `id` of `tenant` resolved; `false` if it is not open.
    pub async fn resolve_conflict(&self, tenant: TenantId, id: u64) -> Result<bool, EngineError> {
        self.write(tenant, move |s| s.resolve_conflict(id)).await
    }
}
