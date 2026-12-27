//! What a delivery leaves in `main.db`: the provider's state of the item and
//! the projection it was sent, before its outcome goes to the accept log.

use std::collections::HashMap;
use std::sync::Arc;

use musubi_model::patch;
use musubi_model::placement::Delivery;
use musubi_model::store::{
    Answer, CanonicalJson, Cmd, CmdKind, DeliveryState, DueDelivery, Include, OutcomeBody,
    PlacementWrite, Pos, ProjectionWrite, Settled, StoredObject,
};
use musubi_model::{
    PlacementId, RemoteKey, RemoteObject, Storage, StoreError, SyncError, TenantId, TenantStore,
    Validator,
};

use serde_json::Value;
use serde_json::value::RawValue;

use super::{BATCH, Seen, Step, Stored, Target, echo, lock, version};
use crate::asof::{self, AsOf, written};
use crate::jobs::Cx;
use crate::{Engine, EngineError, blocking, ingest, restore};

/// When a record the engine appends must be durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durable {
    /// Before the append returns.
    Now,
    /// With the log's next sync: only for the `Outcome` of a delivery whose
    /// [`Settled`] `main.db` has, which proves it alone after a power loss.
    Later,
}

/// Appends a `Sent` or `Outcome` record to the accept log and returns once it
/// is as [`Durable`] as asked (`Acceptor::record` and `Acceptor::record_later`
/// of `musubi-store-sqlite`). Blocking.
pub type RecordLog = Arc<dyn Fn(Cmd, Durable) -> Result<Pos, EngineError> + Send + Sync>;

/// Whether this process recorded the outcome of the delivery.
pub(super) fn outcome_seen(
    seen: &HashMap<(TenantId, Pos, PlacementId), Seen>,
    tenant: TenantId,
    mutation: Pos,
    p: PlacementId,
) -> bool {
    matches!(seen.get(&(tenant, mutation, p)), Some(Seen::Done(_)))
}

impl<S: Storage + 'static> Engine<S> {
    /// Records the delivery: the provider's state of the item (`object`, or
    /// `gone`), `delivered_hash` = the projection sent, then `synced`. Where
    /// a sync recorded another state of the item since `t` was read, the item
    /// is read directly after it, and that answer decides
    /// ([`crate::asof::written`]).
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
        let confirmed = self.confirms(tenant, p, &t.rows);
        let settled = Some(confirmed.clone());
        let done = self
            .store_state(tenant, p, t, object, gone, target, cx, settled, None)
            .await?;
        match done {
            Stored::Yes if gone => self.cancelled(tenant, p, t, cx).await?,
            Stored::Yes => {}
            Stored::PlacementGone => {
                return self.fail(tenant, p, t, "placement_gone", None).await;
            }
            Stored::Echo => {
                let (key, made) =
                    answer.ok_or_else(|| StoreError::Corrupt("an echo of no object".into()))?;
                return self.answered(tenant, p, t, key, made).await;
            }
        }
        for r in &t.rows {
            if confirmed.iter().any(|s| s.mutation == r.mutation) {
                self.confirmed(tenant, r.mutation, p, DeliveryState::Synced, None)
                    .await?;
            } else {
                self.settle(
                    tenant,
                    p,
                    std::slice::from_ref(r),
                    DeliveryState::Synced,
                    None,
                )
                .await?;
            }
        }
        Ok(Step::Done)
    }

    /// After our deletion of `t`: a provider that keeps the changed
    /// occurrences of a series as objects of their own keeps a deleted one,
    /// cancelled. Where a conflict of the series is about it, that one comes
    /// in before the deletion is reported, so that our version can be restored
    /// at once. Without a conflict, or after a failed read, the next sync
    /// brings it: the deletion stands without it.
    async fn cancelled(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        cx: &Cx,
    ) -> Result<(), EngineError> {
        let (Some(item), Some(col)) = (&t.item, &t.col) else {
            return Ok(());
        };
        let series = item.correlation.as_ref();
        let series = series.filter(|c| c.recurrence_id.is_some() && c.uid != item.key.0);
        let (Some(series), Some(_)) = (series, cx.codecs.exceptions) else {
            return Ok(());
        };
        let (id, master, at) = (
            col.id,
            [RemoteKey(series.uid.clone())],
            series.recurrence_id,
        );
        let asked = self.read(tenant, move |s| {
            let master = s.items_by_remote(id, &master)?.pop();
            let (Some(m), Some(at)) = (master.filter(|m| !m.tombstone), at) else {
                return Ok(false);
            };
            let rows = s.conflicts(m.entity)?;
            let e = s.entity(m.entity, Include::default())?;
            Ok(e.is_some_and(|e| restore::about(&e, &rows, at)))
        });
        if !asked.await? {
            return Ok(());
        }
        let refs = asof::refs(col, [item.key.clone()]);
        let read = async {
            // The version we deleted: the read lags behind the deletion.
            let left = self.fetch(cx, refs).await?.pop();
            if let Some(o) = left.filter(|o| o.validator != item.validator) {
                let asof = AsOf::over(item.key.clone(), Validator(String::new()));
                self.incoming(tenant, cx, col, o, asof).await?;
            }
            Ok(())
        };
        match read.await {
            Err(EngineError::Sync(e)) => {
                if let SyncError::RateLimited { retry_after } = &e
                    && let Some(rec) = self.account(cx.account).await?
                {
                    self.rate_limited(&rec, *retry_after);
                }
                tracing::warn!(tenant = %tenant, placement = %p, error = %e, "a deleted occurrence cannot be read back; the next sync brings it");
                Ok(())
            }
            done => done,
        }
    }

    /// [`Engine::delivered`]'s record of the provider's state. `settled`: the
    /// provider has all of `t.rows`, those named there by an answer to their
    /// `Sent`; the placement is marked synced when no other mutation waits for
    /// it. `None`: its delivery state stays as it is. `known` is the version of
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
        settled: Option<Vec<Settled>>,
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
        let replaced = t.replaced.clone();
        // What the answer says of the item: its key there, the version it
        // had before this attempt, and the one it has now.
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
                // Held to the commit: no edit of the echo is accepted between
                // the check and its end.
                let st = named.as_ref().map(|_| ov.lock());
                if let (Some(n), Some(st)) = (&named, &st)
                    && !n.free(s, st, &worker, tenant)?
                {
                    return Ok((Stored::Echo, None));
                }
                // Synced unless newer mutations wait for the placement.
                let done = settled.is_some()
                    && !s
                        .due_deliveries(BATCH)?
                        .iter()
                        .any(|r| r.placement == p && !ours.contains(&r.mutation));
                let versions = match answer {
                    Some((col, key, was, new)) => {
                        let st = s.items_by_remote(col, &[key])?;
                        Some(written(st.first(), replaced, &was, &new, now))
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
                        settled: settled.unwrap_or_default(),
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

    /// The rows of `rows` whose recorded `Sent` the provider has now answered.
    /// Not one it is known not to have got a write for: nothing proves that
    /// one but its outcome.
    fn confirms(&self, tenant: TenantId, p: PlacementId, rows: &[DueDelivery]) -> Vec<Settled> {
        let seen = lock(&self.inner.delivery.seen);
        let sent_at = |r: &DueDelivery| match seen.get(&(tenant, r.mutation, p)) {
            Some(Seen::Sent { write, .. }) => write.as_ref().map(|w| w.req.sent_at),
            Some(Seen::Done(_)) => None,
            None if r.state == DeliveryState::Sent => r.sent_at,
            None => None,
        };
        rows.iter()
            .filter_map(|r| {
                let sent_at = sent_at(r)?;
                Some(Settled {
                    mutation: r.mutation,
                    answer: Answer::Applied { sent_at },
                })
            })
            .collect()
    }

    /// Records the end of deliveries to `p` that `main.db` has and a crash left
    /// without their `Outcome`. Nothing is asked of the provider.
    /// The caller holds `p` busy.
    pub(super) async fn record_confirmed(
        &self,
        tenant: TenantId,
        p: PlacementId,
    ) -> Result<(), EngineError> {
        for r in self.read(tenant, |s| s.unrecorded()).await? {
            let m = r.mutation;
            if r.placement == p && !outcome_seen(&lock(&self.inner.delivery.seen), tenant, m, p) {
                let o = (r.outcome.map(RawValue::from_string).transpose()).map_err(|e| {
                    StoreError::Corrupt(format!("outcome of mutation {}: {e}", m.0))
                })?;
                self.confirmed(tenant, m, p, r.state, o).await?;
            }
        }
        Ok(())
    }

    /// Records the end of a delivery `main.db` has the [`Settled`] of.
    async fn confirmed(
        &self,
        tenant: TenantId,
        mutation: Pos,
        placement: PlacementId,
        state: DeliveryState,
        outcome: Option<CanonicalJson>,
    ) -> Result<(), EngineError> {
        let body = OutcomeBody {
            mutation,
            placement,
            state,
            outcome,
        };
        self.outcome(tenant, body, Durable::Later).await
    }

    async fn outcome(
        &self,
        tenant: TenantId,
        o: OutcomeBody,
        durable: Durable,
    ) -> Result<(), EngineError> {
        let cmd = Cmd {
            tenant,
            kind: CmdKind::Outcome,
            body: o.encode()?,
        };
        self.record(cmd, durable).await?;
        lock(&self.inner.delivery.seen)
            .insert((tenant, o.mutation, o.placement), Seen::Done(o.state));
        self.inner.delivery.settled.notify_waiters();
        Ok(())
    }

    /// Records the outcome `state` of `rows`. A pending row (a refusal
    /// before sending) may only fail.
    pub(super) async fn settle(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        state: DeliveryState,
        outcome: Option<Value>,
    ) -> Result<(), EngineError> {
        let outcome: Option<CanonicalJson> =
            outcome.and_then(|v| serde_json::value::to_raw_value(&v).ok());
        for r in rows {
            let recorded = matches!(
                lock(&self.inner.delivery.seen).get(&(tenant, r.mutation, p)),
                Some(Seen::Sent { .. })
            );
            if !recorded && r.state != DeliveryState::Sent && state != DeliveryState::Failed {
                self.sent(tenant, p, std::slice::from_ref(r), None)
                    .await?
                    .map_err(|why| StoreError::Backend(why.into()))?;
            }
            let body = OutcomeBody {
                mutation: r.mutation,
                placement: p,
                state,
                outcome: outcome.clone(),
            };
            self.outcome(tenant, body, Durable::Now).await?;
        }
        Ok(())
    }

    /// Sets the placement's delivery state in `main.db` (journalled).
    pub(super) async fn mark(
        &self,
        tenant: TenantId,
        p: PlacementId,
        d: Delivery,
    ) -> Result<(), EngineError> {
        self.write(tenant, move |s| {
            s.project(&ProjectionWrite {
                through: None,
                entities: Vec::new(),
                conflicts: Vec::new(),
                placements: vec![PlacementWrite {
                    placement: p,
                    stored: None,
                    gone: false,
                    versions: None,
                    delivered_hash: None,
                    delivery: Some(d),
                    settled: Vec::new(),
                }],
            })
        })
        .await?;
        Ok(())
    }

    pub(super) async fn record(&self, cmd: Cmd, durable: Durable) -> Result<Pos, EngineError> {
        let log = self
            .inner
            .delivery
            .log()
            .ok_or_else(|| StoreError::Backend("delivery without a record log".into()))?;
        blocking(move || log(cmd, durable)).await
    }
}
