//! The delivery worker (docs/plan/phase3.md 5.1–5.3): sends the projected
//! mutations of each placement to its provider and records what happened.
//!
//! A projection that inserted deliveries wakes it (plus a 15 s pass that
//! recovers what a wake missed, such as a retry after a transient error).
//! Placements run concurrently, each serially; contacts of one account one
//! at a time (Google People O8); at most `max_concurrency_per_account`
//! deliveries of an account at once.
//!
//! A delivery is stateful: the placement's due mutations leave as one write,
//! the patch from the item's last observed state to the projection of the
//! entity, encoded by the codec over the item's last raw state. `Sent` is
//! durable in the accept log before `apply`; a `sent` delivery this process
//! did not see answered (a restart, `Uncertain`) resumes with `locate`, never
//! `apply`. A `Conflict` brings the provider's state in as an incoming change
//! (merged with ours, `project::rebase_page`) and sends again, at most
//! [`ROUNDS`] times.
//!
//! Revival of `failed` deliveries (the `failed → sent` transition): a pass
//! sends a delivery that failed with `reauth_required` again once its account
//! is `Active` (a new sign-in), and one that failed with `missing_scope` once
//! its collection no longer carries the `missing_scope` error (a discovery
//! found the kind authorised again).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use musubi_model::control::{AccountRecord, AccountState};
use musubi_model::patch;
use musubi_model::placement::Delivery;
use musubi_model::remote::RemoteRef;
use musubi_model::store::DeliveryState;
use musubi_model::store::{
    CanonicalJson, CollectionState, DueDelivery, EntityView, Include, ItemView, OutcomeBody,
    PageWrite, PlacementWrite, Pos, ProjectionWrite, SentBody, StoredObject,
};
use musubi_model::store::{Cmd, CmdKind};
use musubi_model::write::{ApplyOutcome, Located, Rejection, WriteBase, WriteOp, WriteRequest};
use musubi_model::{
    AccountId, EntityKind, PlacementId, RemoteObject, Storage, StoreError, SyncError, TenantId,
    TenantStore,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::jobs::Cx;
use crate::{Engine, EngineError, MISSING_SCOPE, WriteFn, blocking, ingest};

/// Appends a `Sent` or `Outcome` record to the accept log and returns once it
/// is durable (`Ticket::wait` of `musubi-store-sqlite`). Blocking.
pub type RecordLog = Arc<dyn Fn(Cmd) -> Result<Pos, EngineError> + Send + Sync>;

/// Conflict rounds of one placement before its deliveries are `conflict`.
pub(crate) const ROUNDS: u32 = 3;
/// The recovery pass.
const RECOVERY: Duration = Duration::from_secs(15);
/// Due deliveries read per tenant pass.
const BATCH: u32 = 1000;
/// Failure reasons a new sign-in or consent revives.
const REVIVABLE: &[&str] = &["reauth_required", MISSING_SCOPE];

/// The worker's shared state.
#[derive(Default)]
pub(crate) struct Worker {
    log: Mutex<Option<RecordLog>>,
    dirty: Mutex<HashSet<TenantId>>,
    notify: Notify,
    /// Placements with a delivery task running.
    busy: Mutex<HashSet<PlacementId>>,
    /// What this process recorded of deliveries the outbox may not show yet
    /// (the applier applies records after they are durable).
    seen: Mutex<HashMap<(Pos, PlacementId), Seen>>,
    /// Contact deliveries of an account, one at a time.
    people: Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// `Sent` recorded; `clean`: the provider is known not to have it (a
    /// refusal before sending), so it is applied again without a new `Sent`.
    Sent { clean: bool },
    /// An outcome recorded.
    Done,
}

impl Worker {
    /// Marks `tenant` for the next pass and wakes the worker.
    pub(crate) fn wake(&self, tenant: TenantId) {
        lock(&self.dirty).insert(tenant);
        self.notify.notify_one();
    }

    fn log(&self) -> Option<RecordLog> {
        lock(&self.log).clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one attempt at a placement left.
enum Step {
    /// Delivered or settled; more may be due.
    Done,
    /// The provider had a newer state, merged in: send again.
    Again,
    /// Nothing to do now (waits for a retry, the application or a sign-in).
    Wait,
}

/// A placement's state for one attempt.
struct Target {
    rows: Vec<DueDelivery>,
    entity: EntityView,
    item: Option<ItemView>,
    col: Option<CollectionState>,
}

impl<S: Storage + 'static> Engine<S> {
    /// Sets where deliveries record `Sent` and outcomes: the accept log.
    /// Without it nothing is delivered.
    pub fn record_log(&self, log: RecordLog) {
        *lock(&self.inner.delivery.log) = Some(log);
    }

    /// Starts the delivery worker (after [`Engine::record_log`]).
    pub fn start_delivery(&self) -> crate::Running {
        let e = self.clone();
        crate::Running {
            tasks: vec![tokio::spawn(async move { e.delivery_loop().await })],
        }
    }

    pub(crate) fn wake_delivery(&self, tenant: TenantId) {
        self.inner.delivery.wake(tenant);
    }

    async fn delivery_loop(self) {
        loop {
            let d = &self.inner.delivery;
            let woken = tokio::time::timeout(RECOVERY, d.notify.notified())
                .await
                .is_ok();
            let mut tenants: Vec<TenantId> = lock(&d.dirty).drain().collect();
            if !woken {
                // Every tenant with an open writer: replayed, so its deliveries are known.
                for t in lock(&self.inner.writers).keys() {
                    if !tenants.contains(t) {
                        tenants.push(*t);
                    }
                }
            }
            for t in tenants {
                match self.delivery_pass(t).await {
                    // Each task that left more due wakes the worker again.
                    Ok(tasks) => {
                        for task in tasks {
                            let e = self.clone();
                            tokio::spawn(async move {
                                if task.await.unwrap_or(false) {
                                    e.wake_delivery(t);
                                }
                            });
                        }
                    }
                    Err(e) => tracing::warn!(tenant = %t, error = %e, "delivery pass failed"),
                }
            }
        }
    }

    /// Delivers everything due for `tenant` now and returns when no delivery
    /// is left to make (the rest waits for a retry, a sign-in or the
    /// application). The worker does the same in the background.
    pub async fn deliver(&self, tenant: TenantId) -> Result<(), EngineError> {
        loop {
            let mut more = false;
            for t in self.delivery_pass(tenant).await? {
                more |= t.await.map_err(|e| StoreError::Backend(e.into()))?;
            }
            if !more {
                return Ok(());
            }
        }
    }

    /// Starts a task for every placement of `tenant` with due deliveries
    /// (one with a task running is skipped). Each task yields `true` if more
    /// may be due.
    async fn delivery_pass(
        &self,
        tenant: TenantId,
    ) -> Result<Vec<tokio::task::JoinHandle<bool>>, EngineError> {
        let (due, revivable) = self
            .read(tenant, |s| {
                Ok((s.due_deliveries(BATCH)?, s.revivable(REVIVABLE)?))
            })
            .await?;
        let d = &self.inner.delivery;
        // Forget what the outbox shows now.
        lock(&d.seen).retain(|k, _| due.iter().any(|r| (r.mutation, r.placement) == *k));
        let mut placements: Vec<PlacementId> = Vec::new();
        for r in due.iter().chain(&revivable) {
            if !placements.contains(&r.placement) {
                placements.push(r.placement);
            }
        }
        let mut tasks = Vec::new();
        for p in placements {
            if !lock(&d.busy).insert(p) {
                continue;
            }
            let e = self.clone();
            tasks.push(tokio::spawn(async move {
                let r = e.deliver_placement(tenant, p).await;
                lock(&e.inner.delivery.busy).remove(&p);
                match r {
                    Ok(more) => more,
                    Err(err) => {
                        tracing::warn!(tenant = %tenant, placement = %p, error = %err, "delivery failed");
                        false
                    }
                }
            }));
        }
        Ok(tasks)
    }

    /// Delivers the placement's due mutations; `true` if more may be due.
    async fn deliver_placement(
        &self,
        tenant: TenantId,
        p: PlacementId,
    ) -> Result<bool, EngineError> {
        let mut conflicts = 0;
        loop {
            let Some(t) = self.target(tenant, p).await? else {
                return Ok(false);
            };
            match self.attempt(tenant, p, &t).await? {
                Step::Done => return Ok(true),
                Step::Wait => return Ok(false),
                Step::Again if conflicts + 1 >= ROUNDS => {
                    let reason = json!({ "reason": "merge_rounds" });
                    self.settle(tenant, p, &t.rows, DeliveryState::Conflict, Some(reason))
                        .await?;
                    self.mark(tenant, p, Delivery::Conflict).await?;
                    return Ok(false);
                }
                Step::Again => conflicts += 1,
            }
        }
    }

    /// The placement's state now; `None` without a delivery to make.
    async fn target(
        &self,
        tenant: TenantId,
        p: PlacementId,
    ) -> Result<Option<Target>, EngineError> {
        let seen = lock(&self.inner.delivery.seen).clone();
        let t = self
            .read(tenant, move |s| {
                let mut rows: Vec<DueDelivery> = s
                    .due_deliveries(BATCH)?
                    .into_iter()
                    .chain(s.revivable(REVIVABLE)?)
                    .filter(|r| r.placement == p)
                    .filter(|r| seen.get(&(r.mutation, p)) != Some(&Seen::Done))
                    .collect();
                rows.sort_by_key(|r| r.mutation);
                rows.dedup_by_key(|r| r.mutation);
                let Some(first) = rows.first() else {
                    return Ok(None);
                };
                let Some(entity) = s.entity(
                    first.entity,
                    Include {
                        placements: true,
                        raw: false,
                    },
                )?
                else {
                    return Ok(None);
                };
                let item = match entity.placements.iter().find(|pl| pl.id == p) {
                    Some(pl) => s.item(
                        pl.item,
                        Include {
                            placements: false,
                            raw: true,
                        },
                    )?,
                    None => None,
                };
                let col = item.as_ref().and_then(|i| {
                    s.collections()
                        .ok()?
                        .into_iter()
                        .find(|c| c.id == i.collection)
                });
                Ok(Some(Target {
                    rows,
                    entity,
                    item,
                    col,
                }))
            })
            .await?;
        // An uncertain delivery waits for the application (K9): nothing of
        // the placement is sent past it.
        Ok(t.filter(|t| !t.rows.iter().any(|r| r.state == DeliveryState::Uncertain)))
    }

    async fn attempt(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
    ) -> Result<Step, EngineError> {
        let (Some(item), Some(col)) = (&t.item, &t.col) else {
            return self.fail(tenant, p, t, "placement_gone", None).await;
        };
        if col.gone {
            return self.fail(tenant, p, t, "collection_gone", None).await;
        }
        let Some(rec) = self.account(col.account).await? else {
            return self.fail(tenant, p, t, "collection_gone", None).await;
        };
        let failed: Vec<&DueDelivery> = t
            .rows
            .iter()
            .filter(|r| r.state == DeliveryState::Failed)
            .collect();
        let missing_scope = col
            .status
            .error
            .as_ref()
            .is_some_and(|e| e.message == MISSING_SCOPE);
        if rec.state != AccountState::Active || (!failed.is_empty() && missing_scope) {
            return Ok(Step::Wait);
        }
        if self.rt(&rec).blocked_until.is_some_and(|u| u > self.now()) {
            return Ok(Step::Wait);
        }
        let Some((provider, codecs)) = self.inner.providers.get(&rec.provider).cloned() else {
            return Ok(Step::Wait);
        };
        let kind = t.entity.kind;
        let (Some(wf), true) = (codecs.writer(kind), provider.writer().is_some()) else {
            return Ok(Step::Wait);
        };
        let req = match self.request(&wf, &codecs, t, item, col) {
            Ok(r) => r,
            Err(why) => return self.fail(tenant, p, t, "unsupported", Some(why)).await,
        };
        let Some((req, target)) = req else {
            // Nothing the provider does not have: settled without a write.
            let gone = t.entity.tombstone;
            return self.delivered(tenant, p, t, None, gone, None, &rec).await;
        };

        // Account-wide limits, held across the provider calls.
        let _slot = match self.rt(&rec).running {
            Some(s) => Some(s.acquire_owned().await.map_err(|_| EngineError::Stopped)?),
            None => None,
        };
        let people = (kind == EntityKind::Contact).then(|| {
            lock(&self.inner.delivery.people)
                .entry(rec.id)
                .or_default()
                .clone()
        });
        let _people = match &people {
            Some(m) => Some(m.lock().await),
            None => None,
        };

        let rev = self.revision(rec.id);
        let mut cx = match self.cx(&rec, rev, false).await {
            Ok(cx) => cx,
            Err(e) => return self.provider_error(tenant, p, t, &rec, rev, e, false).await,
        };
        let seen = lock(&self.inner.delivery.seen).clone();
        let resume = t.rows.iter().any(|r| match seen.get(&(r.mutation, p)) {
            Some(Seen::Sent { clean }) => !clean,
            _ => r.state == DeliveryState::Sent,
        });
        let writer = || provider.writer().expect("checked");

        if resume {
            match self.resume(&cx, writer(), &req, &target, &wf).await {
                Ok(Resume::Applied(obj)) => {
                    return self
                        .delivered(tenant, p, t, obj, false, target.as_ref(), &rec)
                        .await;
                }
                Ok(Resume::Deleted) => {
                    return self.delivered(tenant, p, t, None, true, None, &rec).await;
                }
                Ok(Resume::Collision) => {
                    return self.fail(tenant, p, t, "remote_id_collision", None).await;
                }
                Ok(Resume::Ambiguous(c)) => {
                    let cands: Vec<String> = c.iter().map(|r| r.key.0.clone()).collect();
                    let o = json!({ "reason": "ambiguous", "candidates": cands });
                    self.settle(tenant, p, &t.rows, DeliveryState::Uncertain, Some(o))
                        .await?;
                    self.mark(tenant, p, Delivery::Uncertain).await?;
                    return Ok(Step::Wait);
                }
                Ok(Resume::Send) => {}
                // An error of `locate` never fails a delivery (plan 5.2).
                Ok(Resume::Later) | Err(_) => return Ok(Step::Wait),
            }
        }

        let clean = t
            .rows
            .iter()
            .all(|r| seen.get(&(r.mutation, p)) == Some(&Seen::Sent { clean: true }));
        if !clean {
            self.sent(tenant, p, &t.rows, false).await?;
        }
        let mut refreshed = false;
        let outcome = loop {
            match writer().apply(&cx, &req).await {
                Err(SyncError::Unauthorized) if !refreshed && cx.provider.oauth().is_some() => {
                    refreshed = true;
                    cx = match self.cx(&rec, rev, true).await {
                        Ok(cx) => cx,
                        Err(e) => {
                            self.sent(tenant, p, &t.rows, true).await?;
                            return self.provider_error(tenant, p, t, &rec, rev, e, true).await;
                        }
                    };
                }
                Err(e) => {
                    // Refused before anything was written (the contract of
                    // `ProviderWrite::apply`): sent again without a new `Sent`.
                    self.sent(tenant, p, &t.rows, true).await?;
                    return self
                        .provider_error(tenant, p, t, &rec, rev, e.into(), refreshed)
                        .await;
                }
                Ok(o) => break o,
            }
        };
        match outcome {
            ApplyOutcome::Applied {
                object,
                validator,
                refetch,
                ..
            } => {
                if matches!(req.op, WriteOp::Delete { .. }) {
                    return self.delivered(tenant, p, t, None, true, None, &rec).await;
                }
                let object = match object {
                    Some(o) if !refetch => Some(o),
                    _ => {
                        let key = object.map(|o| o.key).unwrap_or_else(|| item.key.clone());
                        let r = RemoteRef {
                            collection: col.remote.remote.clone(),
                            key,
                        };
                        let got = self.fetch(&cx, vec![r]).await.unwrap_or_default().pop();
                        match (got, validator) {
                            // Changed by someone else since our write: an incoming change.
                            (Some(o), Some(v)) if o.validator != v => {
                                self.incoming(tenant, &cx, col, o).await?;
                                None
                            }
                            (o, _) => o,
                        }
                    }
                };
                self.delivered(tenant, p, t, object, false, target.as_ref(), &rec)
                    .await
            }
            ApplyOutcome::Conflict { current, .. } => {
                let current = match current {
                    Some(o) => Some(o),
                    None => {
                        let r = RemoteRef {
                            collection: col.remote.remote.clone(),
                            key: item.key.clone(),
                        };
                        self.fetch(&cx, vec![r]).await?.pop()
                    }
                };
                let stale = match current {
                    Some(o) => self.incoming(tenant, &cx, col, o).await?,
                    None => self.removed(tenant, &cx, col, item).await?,
                };
                // Lost whole to the provider's state (a delete against an
                // update): nothing left to send, the conflict rows have it.
                let lost: Vec<DueDelivery> = t
                    .rows
                    .iter()
                    .filter(|r| stale.contains(&r.mutation))
                    .cloned()
                    .collect();
                if !lost.is_empty() {
                    let o = json!({ "reason": "merge" });
                    self.settle(tenant, p, &lost, DeliveryState::Conflict, Some(o))
                        .await?;
                    return Ok(Step::Done);
                }
                // Known not applied: the next round writes a new `Sent`.
                self.forget(p, &t.rows);
                Ok(Step::Again)
            }
            ApplyOutcome::KeyTaken { .. } => match writer().locate(&cx, &req).await {
                Ok(Located::Found { object, .. })
                    if self.matches(&wf, &cx, &object, target.as_ref()) =>
                {
                    self.delivered(tenant, p, t, Some(object), false, target.as_ref(), &rec)
                        .await
                }
                Ok(Located::Found { .. } | Located::Absent) => {
                    self.fail(tenant, p, t, "remote_id_collision", None).await
                }
                _ => Ok(Step::Wait),
            },
            ApplyOutcome::Rejected { rejection, .. } => {
                let (reason, msg) = match rejection {
                    Rejection::RemoteIdCollision => ("remote_id_collision", None),
                    Rejection::Other(m) => ("rejected", Some(m)),
                    _ => ("rejected", None),
                };
                let step = self.fail(tenant, p, t, reason, msg).await?;
                if t.entity.placements.len() == 1 {
                    let settled: Vec<Pos> = t.rows.iter().map(|r| r.mutation).collect();
                    self.compensate_settled(tenant, t.entity.id, settled)
                        .await?;
                }
                Ok(step)
            }
            // The write may have gone through: find out, never apply again.
            ApplyOutcome::Uncertain | _ => match self
                .resume(&cx, writer(), &req, &target, &wf)
                .await
            {
                Ok(Resume::Applied(obj)) => {
                    self.delivered(tenant, p, t, obj, false, target.as_ref(), &rec)
                        .await
                }
                Ok(Resume::Deleted) => self.delivered(tenant, p, t, None, true, None, &rec).await,
                Ok(Resume::Collision) => self.fail(tenant, p, t, "remote_id_collision", None).await,
                _ => Ok(Step::Wait),
            },
        }
    }

    /// The write that brings the provider to the projection of the entity,
    /// with that projection (`None` for a delete); `None` if it has it.
    #[allow(clippy::type_complexity)]
    fn request(
        &self,
        wf: &WriteFn,
        codecs: &crate::Codecs,
        t: &Target,
        item: &ItemView,
        col: &CollectionState,
    ) -> Result<Option<(WriteRequest, Option<patch::Map>)>, String> {
        let now = self.now();
        let kind = t.entity.kind;
        let target = || remote(col, item);
        // A provisional item has an empty validator: the provider never had it.
        let provisional = item.validator.0.is_empty();
        let doc = t.entity.canonical.as_ref().filter(|_| !t.entity.tombstone);
        let Some(doc) = doc else {
            if provisional || item.tombstone {
                return Ok(None);
            }
            let op = WriteOp::delete(target(), item.validator.clone());
            return Ok(Some((WriteRequest::new(kind, op, now), None)));
        };
        // `updated` is the engine's to set: the provider's (or the one our
        // create carried) is no change of ours.
        let strip = |mut m: patch::Map| {
            m.remove("updated");
            m
        };
        let ours = strip(projected(wf, doc).ok_or("the entity does not project")?);
        // The provider's last state is the raw layer (`observed` is the entity's).
        let base = match provisional {
            false => {
                let o = ingest::provider_state(item, codecs, self.index())
                    .ok_or("the item does not decode")?;
                strip(projected(wf, &o).ok_or("the item does not project")?)
            }
            true => patch::Map::new(),
        };
        let mut p = patch::diff(&base, &ours);
        if p.is_empty() && !provisional {
            return Ok(None);
        }
        let mut sent = ours;
        // The codec has no clock and iCalendar needs a DTSTAMP (K4).
        if provisional {
            let at = serde_json::to_value(now).map_err(|e| e.to_string())?;
            p.insert("updated".into(), at.clone());
            sent.insert("updated".into(), at);
        }
        let raw = (!provisional).then(|| item.raw.clone()).flatten();
        let body = (wf.encode)(raw.as_ref(), &p).map_err(|e| e.to_string())?;
        let op = match raw {
            None => WriteOp::create(col.remote.remote.clone(), item.key.clone(), body),
            Some(raw) => {
                WriteOp::update(target(), WriteBase::new(item.validator.clone(), raw), body)
            }
        };
        Ok(Some((WriteRequest::new(kind, op, now), Some(sent))))
    }

    /// `locate` of a write whose answer is unknown (plan 5.3).
    async fn resume(
        &self,
        cx: &Cx,
        writer: &dyn musubi_model::write::ProviderWrite,
        req: &WriteRequest,
        target: &Option<patch::Map>,
        wf: &WriteFn,
    ) -> Result<Resume, SyncError> {
        let delete = matches!(req.op, WriteOp::Delete { .. });
        let create = matches!(req.op, WriteOp::Create { .. });
        Ok(match writer.locate(cx, req).await? {
            Located::Found { .. } if delete => Resume::Send,
            Located::Absent if delete => Resume::Deleted,
            Located::Found { object, .. } if self.matches(wf, cx, &object, target.as_ref()) => {
                Resume::Applied(Some(object))
            }
            // Someone else's object on our key; an update that did not go through.
            Located::Found { .. } if create => Resume::Collision,
            Located::Found { .. } | Located::Absent => Resume::Send,
            Located::Ambiguous { candidates, .. } => Resume::Ambiguous(candidates),
            _ => Resume::Later,
        })
    }

    /// The object has the content we sent (projections without `updated`).
    fn matches(
        &self,
        wf: &WriteFn,
        cx: &Cx,
        o: &RemoteObject,
        target: Option<&patch::Map>,
    ) -> bool {
        let (Some(target), Some(doc)) = (target, decode(cx, o, self.index())) else {
            return false;
        };
        let strip = |mut m: patch::Map| {
            m.remove("updated");
            m
        };
        projected(wf, &doc).map(strip) == Some(strip(target.clone()))
    }

    /// The provider's state `o` of an item, as an incoming change.
    async fn incoming(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        o: RemoteObject,
    ) -> Result<Vec<Pos>, EngineError> {
        let keys = vec![o.key.clone()];
        let id = col.id;
        let known = self
            .read(tenant, move |s| s.items_by_remote(id, &keys))
            .await?;
        let (codecs, index) = (cx.codecs, self.index());
        let (upserts, unchanged) =
            blocking(move || Ok(ingest::prepare(vec![o], known, &codecs, index))).await?;
        let w = page(col, upserts, unchanged, Vec::new());
        Ok(self.commit_page(tenant, codecs, w).await?.1)
    }

    /// The provider no longer has the item: an incoming deletion.
    async fn removed(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        item: &ItemView,
    ) -> Result<Vec<Pos>, EngineError> {
        let w = page(col, Vec::new(), Vec::new(), vec![item.key.clone()]);
        Ok(self.commit_page(tenant, cx.codecs, w).await?.1)
    }

    /// Records the delivery: the provider's state of the item (`object`, or
    /// `gone`), `delivered_hash` = the projection sent, then `synced`.
    #[allow(clippy::too_many_arguments)]
    async fn delivered(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        object: Option<RemoteObject>,
        gone: bool,
        target: Option<&patch::Map>,
        rec: &AccountRecord,
    ) -> Result<Step, EngineError> {
        let stored = match object {
            Some(o) => {
                let codecs = self
                    .inner
                    .providers
                    .get(&rec.provider)
                    .map(|(_, c)| *c)
                    .unwrap_or_default();
                let index = self.index();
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
        if t.rows.iter().any(|r| r.state != DeliveryState::Sent) {
            self.sent(tenant, p, &t.rows, false).await?;
        }
        let ours: Vec<Pos> = t.rows.iter().map(|r| r.mutation).collect();
        self.write(tenant, move |s| {
            // Synced unless newer mutations wait for the placement.
            let more = s
                .due_deliveries(BATCH)?
                .iter()
                .any(|r| r.placement == p && !ours.contains(&r.mutation));
            let w = ProjectionWrite {
                through: None,
                entities: Vec::new(),
                conflicts: Vec::new(),
                placements: vec![PlacementWrite {
                    placement: p,
                    stored,
                    gone,
                    delivered_hash: hash,
                    delivery: (!more).then_some(Delivery::Synced),
                }],
            };
            s.project(&w)
        })
        .await?;
        self.settle(tenant, p, &t.rows, DeliveryState::Synced, None)
            .await?;
        Ok(Step::Done)
    }

    /// The deliveries failed with `reason` (plan 5.2).
    async fn fail(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        reason: &str,
        message: Option<String>,
    ) -> Result<Step, EngineError> {
        let mut o = json!({ "reason": reason });
        if let Some(m) = message {
            o["message"] = Value::String(m);
        }
        self.settle(tenant, p, &t.rows, DeliveryState::Failed, Some(o))
            .await?;
        if t.item.is_some() {
            self.mark(tenant, p, Delivery::Failed).await?;
        }
        Ok(Step::Wait)
    }

    /// A provider error of `apply` (or of the credentials before it).
    #[allow(clippy::too_many_arguments)]
    async fn provider_error(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        rec: &AccountRecord,
        rev: u64,
        e: EngineError,
        refreshed: bool,
    ) -> Result<Step, EngineError> {
        match e {
            EngineError::Sync(SyncError::Unauthorized) if !refreshed && rec_oauth(self, rec) => {
                Ok(Step::Wait)
            }
            EngineError::Sync(SyncError::Unauthorized | SyncError::ReauthRequired { .. }) => {
                self.require_reauth(rec, rev, &e).await?;
                self.fail(tenant, p, t, "reauth_required", None).await
            }
            EngineError::Sync(SyncError::MissingScope { .. }) => {
                if let Some(c) = &t.col {
                    self.record_error(tenant, Some(c.id), MISSING_SCOPE.into(), true)
                        .await;
                }
                self.enqueue(crate::discover_job(tenant, rec.id, self.now()))
                    .await?;
                self.fail(tenant, p, t, MISSING_SCOPE, None).await
            }
            EngineError::Sync(SyncError::RateLimited { retry_after }) => {
                let until =
                    crate::after(self.now(), retry_after.unwrap_or(Duration::from_secs(30)));
                self.with_rt(rec, |rt| rt.blocked_until = Some(until));
                Ok(Step::Wait)
            }
            EngineError::Sync(SyncError::Rediscover) => {
                self.enqueue(crate::discover_job(tenant, rec.id, self.now()))
                    .await?;
                Ok(Step::Wait)
            }
            // shortcut: retried by the 15 s recovery pass, without a
            // per-placement backoff; add one if a provider outage floods the log.
            EngineError::Sync(SyncError::Transient(_))
            | EngineError::Store(_)
            | EngineError::Stopped => Ok(Step::Wait),
            e => {
                self.fail(tenant, p, t, "rejected", Some(e.to_string()))
                    .await
            }
        }
    }

    /// Records `Sent` for `rows` (`clean`: only in memory, see [`Seen`]).
    async fn sent(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        clean: bool,
    ) -> Result<(), EngineError> {
        if !clean {
            let at = self.now();
            for r in rows {
                let body = SentBody {
                    mutation: r.mutation,
                    placement: p,
                    at,
                }
                .encode()?;
                self.record(Cmd {
                    tenant,
                    kind: CmdKind::Sent,
                    body,
                })
                .await?;
            }
        }
        let mut seen = lock(&self.inner.delivery.seen);
        for r in rows {
            seen.insert((r.mutation, p), Seen::Sent { clean });
        }
        Ok(())
    }

    /// `rows` were answered and not applied (a `Conflict`): the next `Sent` is new.
    fn forget(&self, p: PlacementId, rows: &[DueDelivery]) {
        let mut seen = lock(&self.inner.delivery.seen);
        for r in rows {
            seen.insert((r.mutation, p), Seen::Sent { clean: true });
        }
    }

    /// Records the outcome `state` of `rows`. A pending row (a refusal
    /// before sending) may only fail.
    async fn settle(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        state: DeliveryState,
        outcome: Option<Value>,
    ) -> Result<(), EngineError> {
        let outcome: Option<CanonicalJson> =
            outcome.and_then(|v| serde_json::value::to_raw_value(&v).ok());
        let seen = lock(&self.inner.delivery.seen).clone();
        for r in rows {
            let recorded = matches!(seen.get(&(r.mutation, p)), Some(Seen::Sent { .. }));
            if !recorded && r.state != DeliveryState::Sent && state != DeliveryState::Failed {
                self.sent(tenant, p, std::slice::from_ref(r), false).await?;
            }
            let body = OutcomeBody {
                mutation: r.mutation,
                placement: p,
                state,
                outcome: outcome.clone(),
            }
            .encode()?;
            self.record(Cmd {
                tenant,
                kind: CmdKind::Outcome,
                body,
            })
            .await?;
            lock(&self.inner.delivery.seen).insert((r.mutation, p), Seen::Done);
        }
        Ok(())
    }

    /// Sets the placement's delivery state in `main.db` (journalled).
    async fn mark(&self, tenant: TenantId, p: PlacementId, d: Delivery) -> Result<(), EngineError> {
        self.write(tenant, move |s| {
            s.project(&ProjectionWrite {
                through: None,
                entities: Vec::new(),
                conflicts: Vec::new(),
                placements: vec![PlacementWrite {
                    placement: p,
                    stored: None,
                    gone: false,
                    delivered_hash: None,
                    delivery: Some(d),
                }],
            })
        })
        .await?;
        Ok(())
    }

    async fn record(&self, cmd: Cmd) -> Result<Pos, EngineError> {
        let log = self
            .inner
            .delivery
            .log()
            .ok_or_else(|| StoreError::Backend("delivery without a record log".into()))?;
        blocking(move || log(cmd)).await
    }
}

/// What `locate` found out.
enum Resume {
    Applied(Option<RemoteObject>),
    Deleted,
    Collision,
    Ambiguous(Vec<RemoteRef>),
    Send,
    Later,
}

fn rec_oauth<S: Storage + 'static>(e: &Engine<S>, rec: &AccountRecord) -> bool {
    e.inner
        .providers
        .get(&rec.provider)
        .is_some_and(|(p, _)| p.oauth().is_some())
}

fn remote(col: &CollectionState, item: &ItemView) -> RemoteRef {
    RemoteRef {
        collection: col.remote.remote.clone(),
        key: item.key.clone(),
    }
}

/// The codec's projection of `doc`, as a JSON object.
fn projected(wf: &WriteFn, doc: &CanonicalJson) -> Option<patch::Map> {
    let v: Value = serde_json::from_str(doc.get()).ok()?;
    match (wf.project)(&v)? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn decode(cx: &Cx, o: &RemoteObject, index: ingest::Index) -> Option<CanonicalJson> {
    let (mut w, _) = ingest::prepare(vec![o.clone()], Vec::new(), &cx.codecs, index);
    w.pop()?.canonical
}

fn page(
    col: &CollectionState,
    upserts: Vec<musubi_model::store::ItemWrite>,
    unchanged: Vec<musubi_model::RemoteKey>,
    removals: Vec<musubi_model::RemoteKey>,
) -> PageWrite {
    PageWrite {
        collection: col.id,
        pass: musubi_model::provider::Pass::Delta,
        read: None,
        last: false,
        cursor: None,
        upserts,
        unchanged,
        removals,
        conflicts: Vec::new(),
        merged: Vec::new(),
    }
}
