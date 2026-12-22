//! What a delivery leaves in `main.db`: the provider's state of the item and
//! the projection it was sent, before its outcome goes to the accept log.

use musubi_model::patch;
use musubi_model::placement::Delivery;
use musubi_model::store::{
    DeliveryState, Include, PlacementWrite, Pos, ProjectionWrite, StoredObject,
};
use musubi_model::{
    PlacementId, RemoteObject, Storage, StoreError, TenantId, TenantStore, Validator,
};

use super::{BATCH, Step, Stored, Target, echo, version};
use crate::asof::{AsOf, written};
use crate::jobs::Cx;
use crate::{Engine, EngineError, blocking, ingest};

impl<S: Storage + 'static> Engine<S> {
    /// Records the delivery: the provider's state of the item (`object`, or
    /// `gone`), `delivered_hash` = the projection sent, then `synced`. Where
    /// a sync recorded another state of the item since `t` was read, the
    /// answer comes in as a page does, merged with what was accepted since,
    /// and the item is read directly after it (`crate::asof`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn delivered(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        object: Option<RemoteObject>,
        gone: bool,
        target: Option<&patch::Map>,
        cx: &Cx,
    ) -> Result<Step, EngineError> {
        let answer = object
            .as_ref()
            .map(|o| (o.key.clone(), o.validator.clone()));
        let mut done = self
            .store_state(tenant, p, t, object.clone(), gone, target, cx, true, None)
            .await?;
        let mut rest = None;
        if let (Stored::Raced, Some(item), Some(col)) = (done, &t.item, &t.col) {
            let asof = AsOf::wrote(version(item));
            let lost = match object {
                Some(o) => self.incoming(tenant, cx, col, o, asof).await?,
                None => self.removed(tenant, cx, col, item, asof).await?,
            };
            let t = self.superseded(tenant, p, t, &lost).await?;
            done = self
                .store_state(tenant, p, &t, None, gone, target, cx, true, None)
                .await?;
            rest = Some(t);
        }
        let t = rest.as_ref().unwrap_or(t);
        match done {
            Stored::Yes | Stored::Raced => {}
            Stored::PlacementGone => {
                return self.fail(tenant, p, t, "placement_gone", None).await;
            }
            Stored::Echo => {
                let (key, made) =
                    answer.ok_or_else(|| StoreError::Corrupt("an echo of no object".into()))?;
                return self.answered(tenant, p, t, key, made).await;
            }
        }
        self.settle(tenant, p, &t.rows, DeliveryState::Synced, None)
            .await?;
        Ok(Step::Done)
    }

    /// [`Engine::delivered`]'s record of the provider's state, unless a sync
    /// recorded one since `t` was read ([`Stored::Raced`]). `synced` lets it
    /// mark the placement synced when no other mutation waits for it;
    /// without, its delivery state stays as it is. `known` is the version of
    /// the item at the object's key that the caller has taken in; `None`:
    /// the object's own.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn store_state(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        object: Option<RemoteObject>,
        gone: bool,
        target: Option<&patch::Map>,
        cx: &Cx,
        synced: bool,
        known: Option<Validator>,
    ) -> Result<Stored, EngineError> {
        let stored = match object {
            Some(o) => {
                let (codecs, index) = (cx.codecs, self.index());
                let (mut w, _) =
                    blocking(move || Ok(ingest::prepare(vec![o], Vec::new(), &codecs, index)))
                        .await?;
                w.pop().map(|w| StoredObject {
                    key: w.key,
                    validator: w.validator,
                    raw: w.raw,
                    schema_version: w.schema_version,
                    mapping_version: w.mapping_version,
                })
            }
            None => None,
        };
        let hash = target.map(|m| {
            let v = serde_json::to_vec(m).unwrap_or_default();
            musubi_model::Raw {
                media_type: musubi_model::remote::MediaType::Json,
                body: v,
            }
            .hash()
        });
        // The provider named the object of our create itself.
        let named = match (&stored, &t.item) {
            (Some(o), Some(item)) if o.key != item.key => Some(echo::Named {
                col: item.collection,
                key: o.key.clone(),
                ours: item.id,
                known: known.unwrap_or_else(|| o.validator.clone()),
            }),
            _ => None,
        };
        let (ov, worker) = (self.inner.overlays.of(tenant), self.inner.delivery.clone());
        let ours: Vec<Pos> = t.rows.iter().map(|r| r.mutation).collect();
        let e = t.entity.id;
        let was = t.item.as_ref().map(|i| (i.id, i.validator.clone()));
        // What the answer says of the item: its key there, the version it
        // had when we sent, and the one it has now.
        let answer = t.item.as_ref().and_then(|i| {
            let (key, new) = match &stored {
                Some(o) => (o.key.clone(), o.validator.clone()),
                None if gone => (i.key.clone(), Validator(String::new())),
                None => return None,
            };
            Some((i.collection, key, version(i), new))
        });
        let col = t.item.as_ref().map(|i| i.collection);
        let now = self.now();
        let (done, check) = self
            .write(tenant, move |s| {
                // The placement went while we sent (deleted at the provider):
                // the answer is late and records nothing.
                let inc = Include {
                    placements: true,
                    raw: false,
                };
                let on = s
                    .entity(e, inc)?
                    .is_some_and(|v| v.placements.iter().any(|x| x.id == p));
                if !gone && !on {
                    return Ok((Stored::PlacementGone, None));
                }
                if let Some((id, was)) = was
                    && (stored.is_some() || gone)
                {
                    let inc = Include {
                        placements: false,
                        raw: false,
                    };
                    let to = stored.as_ref().map(|o| &o.validator);
                    let is = s.item(id, inc)?.filter(|i| !i.tombstone);
                    if is.is_some_and(|i| i.validator != was && Some(&i.validator) != to) {
                        return Ok((Stored::Raced, None));
                    }
                }
                // Held to the commit: no edit of the echo is accepted between
                // the check and its end.
                let st = named.as_ref().map(|_| ov.lock());
                if let (Some(n), Some(st)) = (&named, &st)
                    && !n.free(s, st, &worker, tenant)?
                {
                    return Ok((Stored::Echo, None));
                }
                // Synced unless newer mutations wait for the placement.
                let done = synced
                    && !s
                        .due_deliveries(BATCH)?
                        .iter()
                        .any(|r| r.placement == p && !ours.contains(&r.mutation));
                let versions = match answer {
                    Some((col, key, was, new)) => {
                        let st = s.items_by_remote(col, &[key])?;
                        Some(written(st.first(), &was, &new, now))
                    }
                    None => None,
                };
                let check = versions.as_ref().and_then(|v| v.check_at);
                let w = ProjectionWrite {
                    through: None,
                    entities: Vec::new(),
                    conflicts: Vec::new(),
                    placements: vec![PlacementWrite {
                        placement: p,
                        stored,
                        gone,
                        versions,
                        delivered_hash: hash,
                        delivery: done.then_some(Delivery::Synced),
                    }],
                };
                s.project(&w).map(|_| (Stored::Yes, check))
            })
            .await?;
        if let (Some(col), Some(at)) = (col, check) {
            self.check_at(tenant, cx, col, at).await?;
        }
        Ok(done)
    }
}
