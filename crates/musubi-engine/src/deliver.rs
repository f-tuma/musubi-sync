//! The delivery worker (docs/plan/phase3.md 5.1–5.3): sends the projected
//! mutations of each placement to its provider and records what happened.
//!
//! A projection that inserted deliveries wakes it (plus a pass every 15 s
//! that recovers what a wake missed and retries what failed in passing, each
//! placement after its own growing delay, `retry`).
//! Placements run concurrently, each serially; contacts of one account one
//! at a time (Google People O8); at most `max_concurrency_per_account`
//! deliveries of an account at once.
//!
//! A delivery is stateful: the placement's due mutations leave as one write,
//! the patch from the item's last observed state to the projection of the
//! entity, encoded by the codec over the item's last raw state. `Sent`, with
//! the write itself, is durable in the accept log before `apply`; a `sent`
//! delivery this process did not see answered (a restart, `Uncertain`, a
//! credential error) resumes with `locate` of that write, never `apply`, and
//! only once it is resolved is the entity's current state diffed again. A `Conflict` brings the provider's state in as an incoming change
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
use musubi_model::remote::{MediaType, RemoteRef};
use musubi_model::store::{
    CanonicalJson, CollectionState, DeliveryState, DueDelivery, EntityView, Include, ItemView,
    MAX_CMD_BODY, MutationOp, OutcomeBody, PlacementWrite, Pos, ProjectionWrite, SentBody,
};
use musubi_model::store::{Cmd, CmdKind, reserved_key};
use musubi_model::write::{ApplyOutcome, Located, Rejection, WriteBase, WriteOp, WriteRequest};
use musubi_model::{
    AccountId, CollectionRef, EntityKind, MutationError, PlacementId, Raw, RemoteKey, RemoteObject,
    Storage, StoreError, SyncError, TenantId, TenantStore, Validator,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

mod candidates;
mod echo;
pub(crate) mod flight;
mod record;
pub mod resolve;
mod retry;
pub mod status;
mod unlisted;

use crate::asof::{self, AsOf, page};
use crate::jobs::Cx;
use crate::{
    Engine, EngineError, MISSING_SCOPE, WriteFn, blocking, gone_ok, ingest, merge, project,
};
use candidates::Since;

/// Reason of a delivery refused because its account needs a sign-in; one of
/// `musubi_model::store::REVIVABLE`.
const REAUTH_REQUIRED: &str = "reauth_required";

/// Appends a `Sent` or `Outcome` record to the accept log and returns once it
/// is durable (`Ticket::wait` of `musubi-store-sqlite`). Blocking.
pub type RecordLog = Arc<dyn Fn(Cmd) -> Result<Pos, EngineError> + Send + Sync>;

/// Conflict rounds of one placement before its deliveries are `conflict`.
pub(crate) const ROUNDS: u32 = 3;

/// Refusals in a row, each retried after the placement's delay (three
/// quarters of an hour in all), of a write over the version the provider
/// still shows. More than the direct reads take that settle a stale answer
/// (`crate::asof`).
const LAGS: u32 = 8;
/// The recovery pass.
const RECOVERY: Duration = Duration::from_secs(15);
/// Due deliveries read per tenant pass.
const BATCH: u32 = 1000;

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
    seen: Mutex<HashMap<(TenantId, Pos, PlacementId), Seen>>,
    /// Placements whose last attempt failed in passing.
    retries: Mutex<retry::Retries>,
    /// Placements whose create waits for its collection's first listing.
    unlisted: Mutex<HashMap<(TenantId, PlacementId), unlisted::Unlisted>>,
    /// Contact deliveries of an account, one at a time.
    people: Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<()>>>>,
    /// Creates of an account that are found by content: shared by those being
    /// sent, exclusive for one being located (`candidates`).
    naming: Mutex<HashMap<AccountId, Arc<tokio::sync::RwLock<()>>>>,
    /// Woken after every outcome recorded ([`Engine::wait_delivered`]).
    settled: Notify,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// `Sent` of `write` recorded; `clean`: the provider is known not to
    /// have it (a refusal or a `Conflict`), so no `locate` is needed.
    Sent {
        clean: bool,
        write: Option<Arc<Sent>>,
    },
    /// The outcome `state` recorded.
    Done(DeliveryState),
}

/// A write handed to the provider, with the codec's projection of what it
/// carries (`None` for a delete).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    req: WriteRequest,
    target: Option<patch::Map>,
    /// For a create the provider is known to have made under the key `req`
    /// names, while the item at that key was not ours to take yet
    /// ([`echo`]): the version our create made, [`echo::UNKNOWN`] if only a
    /// later one was seen. Nothing is left to locate.
    answered: Option<Validator>,
    /// Where the search for a create found by its content starts.
    since: Option<Since>,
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

/// Forgets what `tenant`'s outbox shows now (`listed`: its due and revivable
/// deliveries): an outcome it has applied, a delivery it no longer lists
/// (settled). A `Sent` stays while the delivery is listed. Other tenants'
/// entries stay: their outbox was not read.
fn forget_shown(
    seen: &mut HashMap<(TenantId, Pos, PlacementId), Seen>,
    tenant: TenantId,
    listed: &[DueDelivery],
) {
    seen.retain(|(t, m, p), seen| {
        *t != tenant
            || listed
                .iter()
                .any(|r| (r.mutation, r.placement) == (*m, *p) && *seen != Seen::Done(r.state))
    });
}

/// What one attempt at a placement left.
enum Step {
    /// Delivered or settled; more may be due.
    Done,
    /// The provider had a newer state, merged in: send again.
    Again,
    /// Nothing to do now (waits for a retry or a sign-in).
    Wait,
    /// Recorded as failed or uncertain: not sent again unless it is revived
    /// or the application decides.
    GivenUp,
    /// Our create's answer is recorded and waits for its echo ([`echo`]):
    /// again from a fresh read, not a round of a conflict.
    Answered,
    /// The provider asked to wait ([`crate::AccountRt::blocked_until`]).
    Limited,
    /// Failed in passing: tried again after the placement's delay.
    Down(EngineError),
}

/// What [`Engine::store_state`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stored {
    Yes,
    /// Nothing: the placement went while we sent.
    PlacementGone,
    /// Nothing: an ingest made an entity of our created object, and that
    /// entity has edits on their way or moved past the object's version.
    Echo,
}

/// A placement's state for one attempt.
struct Target {
    rows: Vec<DueDelivery>,
    entity: EntityView,
    item: Option<ItemView>,
    col: Option<CollectionState>,
    /// The version a write sent in an earlier attempt replaced, once it is
    /// known applied: a page that showed the write since has moved `item` on.
    replaced: Option<Validator>,
}

impl Target {
    /// The same placement with only `rows`.
    fn with(&self, rows: Vec<DueDelivery>) -> Target {
        Target {
            rows,
            entity: self.entity.clone(),
            item: self.item.clone(),
            col: self.col.clone(),
            replaced: self.replaced.clone(),
        }
    }
}

/// One attempt at a placement whose account and provider are ready.
struct Ready<'a> {
    tenant: TenantId,
    p: PlacementId,
    t: &'a Target,
    item: &'a ItemView,
    col: &'a CollectionState,
    rec: AccountRecord,
    /// The account's reconnect revision, taken before the provider calls.
    rev: u64,
    provider: Arc<dyn musubi_model::Provider>,
    codecs: crate::Codecs,
    wf: WriteFn,
}

impl Ready<'_> {
    fn writer(&self) -> &dyn musubi_model::write::ProviderWrite {
        self.provider.writer().expect("checked by `attempt`")
    }
}

/// [`SentBody::write`]: what `locate` needs of a write after a restart.
#[derive(Serialize, Deserialize)]
struct SentWrite {
    /// `create`, `update` or `delete`.
    op: String,
    collection: CollectionRef,
    /// A create's: the reserved key, or the provider's once it answered.
    key: RemoteKey,
    /// The update's base or the delete's `If-Match`; on a create only
    /// [`Sent::answered`].
    validator: Option<Validator>,
    media_type: Option<MediaType>,
    body: Option<String>,
    /// [`Sent::target`].
    target: Option<patch::Map>,
    /// [`Sent::since`]; `None` as well in what older versions recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<Since>,
}

impl SentWrite {
    /// `None` for a write it cannot keep: a body that is not UTF-8 (every
    /// codec writes text), an operation it does not know.
    fn of(s: &Sent) -> Option<SentWrite> {
        let (op, target, validator, body) = match &s.req.op {
            WriteOp::Create {
                collection,
                client_key,
                body,
                ..
            } => {
                let t = RemoteRef {
                    collection: collection.clone(),
                    key: client_key.clone(),
                };
                ("create", t, s.answered.clone(), Some(body))
            }
            WriteOp::Update {
                target, base, body, ..
            } => (
                "update",
                target.clone(),
                Some(base.validator.clone()),
                Some(body),
            ),
            WriteOp::Delete {
                target, validator, ..
            } => ("delete", target.clone(), Some(validator.clone()), None),
            _ => return None,
        };
        let text = match body {
            Some(b) => Some(String::from_utf8(b.body.clone()).ok()?),
            None => None,
        };
        Some(SentWrite {
            op: op.into(),
            collection: target.collection,
            key: target.key,
            validator,
            media_type: body.map(|b| b.media_type),
            body: text,
            target: s.target.clone(),
            since: s.since.clone(),
        })
    }
}

/// An error that `apply` or `locate` gives before anything is known of the
/// write, and that a new sign-in resolves: the delivery waits for it. A
/// missing scope is not one: the delivery fails `missing_scope` and resumes
/// once a discovery clears the collection's marker (plan 3.5, K9).
fn credentials(e: &SyncError) -> bool {
    matches!(
        e,
        SyncError::Unauthorized | SyncError::ReauthRequired { .. }
    )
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
        // A fixed deadline, not a timeout per wait: frequent wakes do not
        // postpone the recovery pass.
        let mut recovery = tokio::time::Instant::now() + RECOVERY;
        loop {
            let d = &self.inner.delivery;
            let woken = tokio::time::timeout_at(recovery, d.notify.notified())
                .await
                .is_ok();
            if !woken {
                recovery = tokio::time::Instant::now() + RECOVERY;
            }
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
        let (listed, all) = self
            .read(tenant, |s| {
                let mut v = s.due_deliveries(BATCH)?;
                let all = v.len() < BATCH as usize;
                v.extend(s.revivable()?);
                Ok((v, all))
            })
            .await?;
        let d = &self.inner.delivery;
        forget_shown(&mut lock(&d.seen), tenant, &listed);
        if all {
            self.keep_retries(tenant, &listed);
            self.keep_unlisted(tenant, &listed);
        }
        let mut placements: Vec<PlacementId> = Vec::new();
        for r in &listed {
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
        // An answered create lets the edits of its echo go, which another
        // pass sends ([`Engine::may_be_unlocated`]).
        let mut answered = false;
        loop {
            let Some(t) = self.target(tenant, p).await? else {
                return Ok(answered);
            };
            match self.attempt(tenant, p, &t).await? {
                Step::Done => return Ok(true),
                Step::Wait | Step::GivenUp | Step::Limited | Step::Down(_) => {
                    return Ok(answered);
                }
                Step::Answered => answered = true,
                Step::Again if conflicts + 1 >= ROUNDS => {
                    self.merge_rounds(tenant, p, &t).await?;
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
        let t = self.load(tenant, p).await?;
        // An uncertain delivery waits for the application (K9): nothing of
        // the placement is sent past it. A `Resend` recorded a `Sent` that
        // the applier may not have applied yet: that delivery waits no more.
        let seen = lock(&self.inner.delivery.seen);
        let waits = |r: &DueDelivery| {
            r.state == DeliveryState::Uncertain
                && !matches!(seen.get(&(tenant, r.mutation, p)), Some(Seen::Sent { .. }))
        };
        Ok(t.filter(|t| !t.rows.iter().any(waits)))
    }

    /// The placement's due deliveries (uncertain ones too) with its entity,
    /// item and collection; `None` without a due delivery.
    async fn load(&self, tenant: TenantId, p: PlacementId) -> Result<Option<Target>, EngineError> {
        let seen = lock(&self.inner.delivery.seen).clone();
        self.read(tenant, move |s| {
            let mut rows: Vec<DueDelivery> = s
                .due_deliveries(BATCH)?
                .into_iter()
                .chain(s.revivable()?)
                .filter(|r| r.placement == p)
                .filter(|r| !matches!(seen.get(&(tenant, r.mutation, p)), Some(Seen::Done(_))))
                .collect();
            rows.sort_by_key(|r| r.mutation);
            rows.dedup_by_key(|r| r.mutation);
            // A conflict row settles its mutation's delivery without the
            // stale mark, which a crash after `main.db` loses (`TenantStore::conflicted`).
            let unmarked: Vec<Pos> = rows
                .iter()
                .filter(|r| !r.stale)
                .map(|r| r.mutation)
                .collect();
            let conflicted = s.conflicted(&unmarked)?;
            for r in &mut rows {
                r.stale |= conflicted.contains(&r.mutation);
            }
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
            // A read error is no missing collection: it fails the pass, not the delivery.
            let col = match &item {
                Some(i) => s.collections()?.into_iter().find(|c| c.id == i.collection),
                None => None,
            };
            Ok(Some(Target {
                rows,
                entity,
                item,
                col,
                replaced: None,
            }))
        })
        .await
    }

    async fn attempt(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
    ) -> Result<Step, EngineError> {
        // A stale mutation the provider is known not to have, or whose object
        // the provider removed (nothing left to locate): lost now
        // (`TenantStore::insert_deliveries`).
        let gone = t.item.is_none();
        let lost: Vec<DueDelivery> = t
            .rows
            .iter()
            .filter(|r| r.stale && (gone || !self.unsure(tenant, p, r)))
            .cloned()
            .collect();
        if !lost.is_empty() {
            let o = json!({ "reason": "merge" });
            self.settle(tenant, p, &lost, DeliveryState::Conflict, Some(o))
                .await?;
            return Ok(Step::Done);
        }
        let (Some(item), Some(col)) = (&t.item, &t.col) else {
            // First: whether the store dropped the collection because its
            // objects are gone or because access to it is, nothing tells.
            if self.read(tenant, move |s| s.collection_gone(p)).await? {
                return self.fail(tenant, p, t, "collection_gone", None).await;
            }
            // Our deletion whose answer was lost, seen by a sync first, or
            // one the provider had already: it holds what we asked for.
            let e = t.entity.id;
            let last = self
                .read(tenant, move |s| Ok(s.outstanding(e)?.pop()))
                .await?;
            if t.entity.tombstone && last.is_some_and(|m| m.op == MutationOp::Delete) {
                self.settle(tenant, p, &t.rows, DeliveryState::Synced, None)
                    .await?;
                return Ok(Step::Done);
            }
            return self.fail(tenant, p, t, "placement_gone", None).await;
        };
        if col.gone {
            return self.fail(tenant, p, t, "collection_gone", None).await;
        }
        let Some(rec) = self.account(col.account).await? else {
            return self.fail(tenant, p, t, "collection_gone", None).await;
        };
        // Nothing goes out before a new sign-in, so what surely was not sent
        // ends now, as if the credentials had failed it; the sign-in revives it.
        if rec.state == AccountState::ReauthRequired {
            let mut refused = t.rows.clone();
            refused.retain(|r| r.state != DeliveryState::Failed && !self.unsure(tenant, p, r));
            if refused.is_empty() {
                return Ok(Step::Wait);
            }
            let sub = t.with(refused);
            return self.fail(tenant, p, &sub, REAUTH_REQUIRED, None).await;
        }
        let failed = t.rows.iter().any(|r| r.state == DeliveryState::Failed);
        let missing_scope = col
            .status
            .error
            .as_ref()
            .is_some_and(|e| e.message == MISSING_SCOPE);
        if rec.state != AccountState::Active || (failed && missing_scope) {
            return Ok(Step::Wait);
        }
        if self.rt(&rec).blocked_until.is_some_and(|u| u > self.now()) {
            return Ok(Step::Wait);
        }
        if self.backing_off(tenant, p) {
            return Ok(Step::Wait);
        }
        let Some((provider, codecs)) = self.inner.providers.get(&rec.provider).cloned() else {
            return Ok(Step::Wait);
        };
        let kind = t.entity.kind;
        let (Some(wf), true) = (codecs.writer(kind), provider.writer().is_some()) else {
            return Ok(Step::Wait);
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

        let r = Ready {
            tenant,
            p,
            t,
            item,
            col,
            rev: self.revision(rec.id),
            rec,
            provider,
            codecs,
            wf,
        };
        let step = self.exchange(&r).await?;
        self.note_attempt(tenant, p, r.rec.id, &step);
        Ok(step)
    }

    /// The provider calls of one attempt.
    async fn exchange(&self, r: &Ready<'_>) -> Result<Step, EngineError> {
        let mut cx = match self.cx(&r.rec, r.rev, false).await {
            Ok(cx) => cx,
            Err(e) => {
                return self
                    .provider_error(r.tenant, r.p, r.t, &r.rec, r.rev, e, false)
                    .await;
            }
        };
        // What may have reached the provider is resolved first, by `locate`
        // of the write that was sent; only then is the entity diffed again.
        let step = match self.resolve_unsure(r, &mut cx).await {
            Ok(Some(step)) => Ok(step),
            Ok(None) if self.may_be_unlocated(r).await? => Ok(Step::Wait),
            Ok(None) => self.send(r, cx).await,
            Err(e) => Err(e),
        };
        match step {
            // Reading an object again failed: what may have been written
            // stays `sent`, resumed by `locate`, which refreshes the token.
            Err(e @ EngineError::Sync(SyncError::Unauthorized)) => {
                self.provider_error(r.tenant, r.p, r.t, &r.rec, r.rev, e, false)
                    .await
            }
            Err(e @ EngineError::Sync(_)) => self.locate_error(r, r.t, e).await,
            step => step,
        }
    }

    /// Resolves the rows that may have reached the provider by `locate` of
    /// the write last sent; `None` if no row may have, or none is left of it.
    async fn resolve_unsure(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
    ) -> Result<Option<Step>, EngineError> {
        let (tenant, p, t) = (r.tenant, r.p, r.t);
        let unsure: Vec<DueDelivery> = t
            .rows
            .iter()
            .filter(|row| self.unsure(tenant, p, row))
            .cloned()
            .collect();
        if unsure.is_empty() {
            return Ok(None);
        }
        let sent = self.sent_write(tenant, p, &unsure, t, r.item)?;
        if let Some(v) = &sent.answered {
            return self.rejoin(r, cx, &sent, v, unsure).await.map(Some);
        }
        let _turn = self
            .locating(&*r.provider, r.rec.id, r.item.kind, &sent.req.op)
            .await;
        let found = self.locate(r, cx, &sent).await;
        let (applied, object) = match found {
            Ok(Resume::Applied(o)) => (true, o),
            Ok(Resume::Deleted) => (true, None),
            Ok(Resume::Send) => (false, None),
            Ok(Resume::Collision) => {
                let sub = t.with(unsure);
                let step = self.fail(tenant, p, &sub, "remote_id_collision", None);
                return step.await.map(Some);
            }
            Ok(Resume::Ambiguous(c)) => {
                return self.ambiguous(tenant, p, &unsure, &c).await.map(Some);
            }
            Ok(Resume::Changed(key)) => {
                let sub = t.with(unsure);
                let step = self.answered(tenant, p, &sub, key, echo::unknown());
                return step.await.map(Some);
            }
            Ok(Resume::Later) => return Ok(Some(Step::Wait)),
            Err(e) => {
                let sub = t.with(unsure);
                return self.locate_error(r, &sub, e).await.map(Some);
            }
        };
        let (stale, live): (Vec<DueDelivery>, Vec<DueDelivery>) =
            unsure.into_iter().partition(|row| row.stale);
        if !applied {
            if stale.is_empty() {
                // Not applied: the current state goes out next, under a new `Sent`.
                self.forget(tenant, p, &live);
                return Ok(None);
            }
            let o = json!({ "reason": "merge" });
            self.settle(tenant, p, &stale, DeliveryState::Conflict, Some(o))
                .await?;
            return Ok(Some(Step::Done));
        }
        let gone = matches!(sent.req.op, WriteOp::Delete { .. });
        let replaced = replaced(&sent.req.op);
        if !live.is_empty() {
            // The write's exceptions, rebuilt from it, are handed over
            // first, as after `apply`.
            let mut sub = t.with(live);
            sub.replaced = Some(replaced);
            if let Some(step) = self.hand_over(r, cx, &sent.req, &sub).await? {
                return Ok(Some(step));
            }
            let target = sent.target.as_ref();
            let step = self
                .delivered(tenant, p, &sub, object, gone, target, cx)
                .await?;
            if !matches!(step, Step::Done) {
                return Ok(Some(step));
            }
        } else if let Some(o) = object {
            // Applied after the entity moved on: the provider's state comes in.
            if !self.bind_created(r, cx, o.clone(), None).await? {
                let sub = t.with(stale);
                let step = self.answered(tenant, p, &sub, o.key, o.validator);
                return step.await.map(Some);
            }
            let asof = AsOf::wrote(Some(replaced), version(r.item));
            self.incoming(tenant, cx, r.col, o, asof).await?;
        }
        if !stale.is_empty() {
            let o = json!({ "reason": "merge" });
            self.settle(tenant, p, &stale, DeliveryState::Conflict, Some(o))
                .await?;
        }
        // The rest (a revert, a delete after our create) is diffed anew.
        Ok(Some(Step::Done))
    }

    /// Sends the write that brings the provider to the projection of the
    /// entity and records what came of it.
    async fn send(&self, r: &Ready<'_>, mut cx: Cx) -> Result<Step, EngineError> {
        let (tenant, p, t) = (r.tenant, r.p, r.t);
        let req = match self.request(&r.wf, &r.codecs, p, t, r.item, r.col) {
            Ok(req) => req,
            Err(why) => return self.fail(tenant, p, t, "unsupported", Some(why)).await,
        };
        let Some((req, target)) = req else {
            // Nothing the provider does not have: settled without a write.
            let gone = t.entity.tombstone;
            return self.delivered(tenant, p, t, None, gone, None, &cx).await;
        };
        // Before `Sent`: a create that waits here is not lost to a search.
        let turn = self.creating(r, &req.op).await;
        let since = match turn {
            Some(_) => match self.since(r).await? {
                Some(since) => Some(since),
                None => return self.await_listing(r).await,
            },
            None => None,
        };
        let sent = Arc::new(Sent {
            req,
            target,
            answered: None,
            since,
        });
        if let Err(why) = self.sent(tenant, p, &t.rows, Some(sent.clone())).await? {
            return self.fail(tenant, p, t, "unsupported", Some(why)).await;
        }
        let mut refreshed = false;
        let outcome = loop {
            match r.writer().apply(&cx, &sent.req).await {
                Err(SyncError::Unauthorized) if !refreshed && cx.provider.oauth().is_some() => {
                    refreshed = true;
                    cx = match self.cx(&r.rec, r.rev, true).await {
                        Ok(cx) => cx,
                        Err(e) => {
                            return self
                                .provider_error(tenant, p, t, &r.rec, r.rev, e, true)
                                .await;
                        }
                    };
                }
                Err(e) => {
                    // Refused before anything was written (the contract of
                    // `ProviderWrite::apply`). A credential error leaves the
                    // delivery `sent`, resumed by `locate` (plan 5.2).
                    if !credentials(&e) {
                        self.forget(tenant, p, &t.rows);
                    }
                    return self
                        .provider_error(tenant, p, t, &r.rec, r.rev, e.into(), refreshed)
                        .await;
                }
                Ok(o) => break o,
            }
        };
        // Names the path a live check cannot see otherwise: a `Conflict`
        // from the write, not from a read before it (K11 8.3).
        tracing::debug!(tenant = %tenant, placement = %p, outcome = outcome_name(&outcome), "write answered");
        let target = sent.target.as_ref();
        match outcome {
            ApplyOutcome::Applied {
                object,
                validator,
                refetch,
                ..
            } => {
                self.on_applied(r, &mut cx, &sent, object, validator, refetch)
                    .await
            }
            ApplyOutcome::Conflict { current, .. } => {
                self.on_conflict(r, &cx, current, refreshed).await
            }
            ApplyOutcome::KeyTaken { .. } => match self.locate(r, &mut cx, &sent).await {
                Ok(Resume::Applied(object)) => {
                    self.delivered(tenant, p, t, object, false, target, &cx)
                        .await
                }
                Ok(Resume::Collision | Resume::Send) => {
                    self.fail(tenant, p, t, "remote_id_collision", None).await
                }
                Err(e) => self.locate_error(r, t, e).await,
                Ok(_) => Ok(Step::Wait),
            },
            ApplyOutcome::Rejected { rejection, .. } => {
                let (reason, msg) = match rejection {
                    Rejection::RemoteIdCollision => ("remote_id_collision", None),
                    Rejection::Other(m) => ("rejected", Some(m)),
                    _ => ("rejected", None),
                };
                self.reject(tenant, p, t, reason, msg).await
            }
            // The write may have gone through: find out, never apply again.
            ApplyOutcome::Uncertain | _ => {
                drop(turn);
                let _turn = self
                    .locating(&*r.provider, r.rec.id, r.item.kind, &sent.req.op)
                    .await;
                match self.locate(r, &mut cx, &sent).await {
                    Ok(Resume::Applied(obj)) => {
                        if let Some(step) = self.hand_over(r, &mut cx, &sent.req, t).await? {
                            return Ok(step);
                        }
                        self.delivered(tenant, p, t, obj, false, target, &cx).await
                    }
                    Ok(Resume::Deleted) => {
                        self.delivered(tenant, p, t, None, true, None, &cx).await
                    }
                    Ok(Resume::Collision) => {
                        self.fail(tenant, p, t, "remote_id_collision", None).await
                    }
                    Ok(Resume::Ambiguous(c)) => self.ambiguous(tenant, p, &t.rows, &c).await,
                    Ok(Resume::Changed(key)) => {
                        self.answered(tenant, p, t, key, echo::unknown()).await
                    }
                    Err(e) => self.locate_error(r, t, e).await,
                    _ => Ok(Step::Wait),
                }
            }
        }
    }

    /// `apply` took `sent`: records the provider's state of the item, read
    /// back when the answer has none. A failed read goes the way of an error
    /// of `locate` (`locate_error`, one token refresh first); one that will
    /// not pass (`Permanent`, logged) delivers the write without its state.
    async fn on_applied(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        sent: &Sent,
        object: Option<RemoteObject>,
        validator: Option<Validator>,
        refetch: bool,
    ) -> Result<Step, EngineError> {
        let (tenant, p, t) = (r.tenant, r.p, r.t);
        let target = sent.target.as_ref();
        if matches!(sent.req.op, WriteOp::Delete { .. }) {
            return self.delivered(tenant, p, t, None, true, None, cx).await;
        }
        let object = match object {
            Some(o) if !refetch => o,
            _ => {
                let key = object.map(|o| o.key).unwrap_or_else(|| r.item.key.clone());
                // What the provider holds for certain: the body we sent, at
                // the version it answered.
                let wrote = match (&sent.req.op, &validator) {
                    (WriteOp::Create { body, .. } | WriteOp::Update { body, .. }, Some(v)) => {
                        let (kind, v) = (sent.req.kind, v.clone());
                        Some(RemoteObject::new(key.clone(), kind, v, body.clone()))
                    }
                    _ => None,
                };
                let at = asof::refs(r.col, [key]);
                let o = match self.read_applied(r, cx, at).await {
                    Ok(mut v) => v.pop(),
                    // The write is applied: delivered as sent, its state read
                    // by a later sync.
                    Err(EngineError::Sync(SyncError::Permanent(m))) => {
                        tracing::warn!(tenant = %tenant, placement = %p, error = %m, "an applied write cannot be read back; delivered as sent");
                        return self.delivered(tenant, p, t, wrote, false, target, cx).await;
                    }
                    Err(e) => return self.locate_error(r, t, e).await,
                };
                // Applied but not found: stays `sent`, resumed by `locate`.
                let Some(o) = o else {
                    return Ok(Step::Wait);
                };
                let was = version(r.item);
                match wrote {
                    // Another version than ours: a change of someone else over
                    // what we wrote, or a read that lags behind it.
                    Some(ours) if o.validator != ours.validator => {
                        let v = ours.validator.clone();
                        let mut lost = Vec::new();
                        if was.0.is_empty() {
                            if !self.bind_created(r, cx, ours.clone(), None).await? {
                                return self.answered(tenant, p, t, ours.key, v).await;
                            }
                        } else {
                            let asof = AsOf::wrote(None, was);
                            lost = self.incoming(tenant, cx, r.col, ours, asof).await?;
                        }
                        let asof = AsOf::over(o.key.clone(), v);
                        lost.extend(self.incoming(tenant, cx, r.col, o, asof).await?);
                        let t = &self.superseded(tenant, p, t, &lost).await?;
                        return self.delivered(tenant, p, t, None, false, target, cx).await;
                    }
                    // The state our write replaced: the read lags behind it.
                    None if o.validator == was && !self.matches(&r.wf, cx, &o, target) => {
                        return Ok(Step::Wait);
                    }
                    _ => {}
                }
                o
            }
        };
        if let Some(step) = self.hand_over(r, cx, &sent.req, t).await? {
            return Ok(step);
        }
        // The update changed more than we sent (Google asks every attendee
        // of a moved meeting again, T9): the rest is an incoming change.
        if matches!(sent.req.op, WriteOp::Update { .. })
            && !self.matches(&r.wf, cx, &object, target)
        {
            let asof = AsOf::wrote(None, version(r.item));
            let lost = self.incoming(tenant, cx, r.col, object, asof).await?;
            let t = &self.superseded(tenant, p, t, &lost).await?;
            return self.delivered(tenant, p, t, None, false, target, cx).await;
        }
        self.delivered(tenant, p, t, Some(object), false, target, cx)
            .await
    }

    /// The occurrences the applied series update `req` made exceptions of
    /// their own at the provider ([`crate::Codecs::exceptions`]) come in as
    /// their own items, as an ingest makes them, and leave the series entity
    /// ([`project::hand_over`]) once every accepted mutation of it is
    /// projected, so none escapes its check; `t` holds the deliveries `req`
    /// carried (in `resolve_unsure` the live ones). An exception the provider
    /// does not have, or that a read failing for good (`Permanent`, logged)
    /// cannot bring, is none: its occurrence stays in the series. `None` once
    /// handed over; else the step the rows take, storing neither the
    /// exceptions nor the series' change. Any other failed read of the
    /// exceptions goes the way of an error of `locate` (`locate_error`, one
    /// token refresh first). The projection lagging, or an edit of the series
    /// accepted between the wait and the write on both attempts, waits: the
    /// rows stay `sent`, and `resolve_unsure` hands the exceptions of the
    /// sent write (kept in the accept log) over again once `locate` finds it
    /// applied.
    // shortcut: until that retry, and for an exception the read missed or could not read but a later page lists, a sync ingests the exceptions as items while our overrides stay in the series, so such an occurrence shows twice; and where `locate` finds no match (Google reads the series without its instances) the write is resent, which Google refuses if an instance changed since (`patch_instances`). Record the pending hand-over in `main.db` for ingest to apply if either is seen in practice.
    async fn hand_over(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        req: &WriteRequest,
        t: &Target,
    ) -> Result<Option<Step>, EngineError> {
        let handed = cx.codecs.exceptions.map(|f| f(req)).unwrap_or_default();
        if handed.is_empty() {
            return Ok(None);
        }
        let keys: Vec<RemoteKey> = handed.iter().map(|(key, _)| key.clone()).collect();
        let refs = asof::refs(r.col, keys.iter().cloned());
        let (tenant, id, e) = (r.tenant, r.col.id, r.t.entity.id);
        let ours: Vec<Pos> = t.rows.iter().map(|x| x.mutation).collect();
        // Once more when a sync recorded an exception since it was asked for,
        // or an edit was accepted between the wait and the write; a second
        // one leaves the delivery `sent` for the next round.
        for _ in 0..2 {
            let at = keys.clone();
            let known = self
                .read(tenant, move |s| s.items_by_remote(id, &at))
                .await?;
            let asof = AsOf::known(&known);
            let objects = match self.read_applied(r, cx, refs.clone()).await {
                Ok(v) => v,
                // The write is applied: its occurrences stay in the series, as
                // for an exception the provider does not have.
                Err(EngineError::Sync(SyncError::Permanent(m))) => {
                    tracing::warn!(%tenant, placement = %r.p, error = %m, "the exceptions of an applied write cannot be read; they stay in the series");
                    return Ok(None);
                }
                Err(e) => return self.locate_error(r, t, e).await.map(Some),
            };
            let rids: Vec<String> = handed
                .iter()
                .filter(|(key, _)| objects.iter().any(|o| o.key == *key))
                .map(|(_, rid)| rid.clone())
                .collect();
            if rids.is_empty() {
                return Ok(None);
            }
            let (codecs, index, now) = (cx.codecs, self.index(), self.now());
            let (upserts, unchanged) =
                blocking(move || Ok(ingest::prepare(objects, known, &codecs, index))).await?;
            let mut w = page(r.col.id, upserts, unchanged, Vec::new());
            let ov = self.inner.overlays.of(tenant);
            let last = ov.lock().last(e).map(|x| x.pos);
            if let Some(pos) = last {
                match self.wait_projected(tenant, pos).await {
                    Ok(()) => {}
                    Err(EngineError::Mutation(MutationError::ProjectionLagging { .. })) => {
                        return Ok(Some(Step::Wait));
                    }
                    Err(e) => return Err(e),
                }
            }
            let (ours, flight) = (ours.clone(), self.in_flight(tenant));
            let done = self
                .write(tenant, move |s| {
                    if !asof::judge(s, &mut w, &asof, now)?.is_empty() {
                        return Ok(None);
                    }
                    let done = project::hand_over(
                        s, tenant, e, &rids, &ours, &mut w, &codecs, &ov, &flight, now, index,
                    )?;
                    Ok(done.then(|| asof::next_check(&w)))
                })
                .await?;
            if let Some(check) = done {
                if let Some(at) = check {
                    self.check_at(tenant, cx, id, at).await?;
                }
                return Ok(None);
            }
            tracing::debug!(%tenant, placement = %r.p, "changed while its exceptions were read");
        }
        Ok(Some(Step::Wait))
    }

    /// Reads `refs` after a write the provider applied, refreshing the token
    /// once on `Unauthorized`.
    async fn read_applied(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        refs: Vec<RemoteRef>,
    ) -> Result<Vec<RemoteObject>, EngineError> {
        match self.fetch(cx, refs.clone()).await {
            Err(EngineError::Sync(SyncError::Unauthorized)) if cx.provider.oauth().is_some() => {
                *cx = self.cx(&r.rec, r.rev, true).await?;
                self.fetch(cx, refs).await
            }
            read => read,
        }
    }

    /// Our create's object is `state`: the provisional item is recorded with
    /// it first, under its key (the provider may have named it, Google Tasks,
    /// People), so a page of that key lands on our item as a change over what
    /// we wrote, not as the echo of our create, and makes no second entity of
    /// it. The rows stay as they are. `false` when nothing was recorded for
    /// [`Stored::Echo`]; `known` as in [`Engine::store_state`].
    async fn bind_created(
        &self,
        r: &Ready<'_>,
        cx: &Cx,
        state: RemoteObject,
        known: Option<Validator>,
    ) -> Result<bool, EngineError> {
        if !r.item.validator.0.is_empty() {
            return Ok(true);
        }
        // Never `synced`: the create's own answer is recorded after this.
        let none = r.t.with(Vec::new());
        // A newer state it met stays: the caller brings in what it read.
        self.store_state(
            r.tenant,
            r.p,
            &none,
            Some(state),
            false,
            None,
            cx,
            false,
            known,
        )
        .await
        .map(|s| s != Stored::Echo)
    }

    /// `apply` met a newer state (`current`, read back when the answer has
    /// none): it comes in as an incoming change, merged with ours.
    async fn on_conflict(
        &self,
        r: &Ready<'_>,
        cx: &Cx,
        current: Option<RemoteObject>,
        refreshed: bool,
    ) -> Result<Step, EngineError> {
        let (tenant, p, t) = (r.tenant, r.p, r.t);
        let current = match current {
            Some(o) => Some(o),
            None => match self.fetch(cx, vec![remote(r.col, r.item)]).await {
                Ok(mut v) => v.pop(),
                // Not applied, the provider's state unknown: the next round,
                // once the error allows (a rate limit blocks the account).
                // Handled while the rows are still unsure, so it only waits:
                // the provider never refused our write.
                Err(e) => {
                    let step = self
                        .provider_error(tenant, p, t, &r.rec, r.rev, e, refreshed)
                        .await;
                    self.forget(tenant, p, &t.rows);
                    return step;
                }
            },
        };
        let stale = match current {
            Some(o) => self.incoming(tenant, cx, r.col, o, since(r.item)).await?,
            None => {
                let asof = since(r.item);
                self.removed(tenant, cx, r.col, r.item, asof).await?
            }
        };
        // Known not applied: what is left goes out in a new `Sent`.
        self.forget(tenant, p, &t.rows);
        // Lost to the provider's state (a delete against an update, the same
        // field): nothing left of it to send, the conflict rows have it.
        let lost: Vec<DueDelivery> = t
            .rows
            .iter()
            .filter(|row| stale.contains(&row.mutation))
            .cloned()
            .collect();
        if !lost.is_empty() {
            let o = json!({ "reason": "merge" });
            self.settle(tenant, p, &lost, DeliveryState::Conflict, Some(o))
                .await?;
            return Ok(Step::Done);
        }
        // Refused over the version that is still stored: what we read lags
        // behind the refusal, and a round now would only repeat it.
        let (id, sent) = (r.item.id, version(r.item));
        let inc = Include {
            placements: false,
            raw: false,
        };
        let now = self.read(tenant, move |s| s.item(id, inc)).await?;
        if !now.is_some_and(|i| version(&i) == sent) {
            return Ok(Step::Again);
        }
        if self.failures(tenant, p) >= LAGS {
            return self.merge_rounds(tenant, p, t).await;
        }
        let e = "the provider refused the write over the version it shows".into();
        Ok(Step::Down(SyncError::Transient(e).into()))
    }

    /// The provider's state could not be merged with ours in any round.
    async fn merge_rounds(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
    ) -> Result<Step, EngineError> {
        let reason = json!({ "reason": "merge_rounds" });
        self.settle(tenant, p, &t.rows, DeliveryState::Conflict, Some(reason))
            .await?;
        // Settled, it may be pruned by now.
        gone_ok(self.mark(tenant, p, Delivery::Conflict).await)?;
        Ok(Step::GivenUp)
    }

    /// An error of `locate`, or of the read after a write it may have made,
    /// which never fails a delivery (plan 5.2). One of `locate` that will not
    /// pass (`Permanent`) leaves the rows to the application as `uncertain`,
    /// with the error; the rest waits like any provider error.
    async fn locate_error(
        &self,
        r: &Ready<'_>,
        t: &Target,
        e: EngineError,
    ) -> Result<Step, EngineError> {
        if let EngineError::Sync(SyncError::Permanent(m)) = &e {
            let o = json!({ "reason": "locate_failed", "message": m.to_string() });
            return self.uncertain(r.tenant, r.p, &t.rows, o).await;
        }
        self.provider_error(r.tenant, r.p, t, &r.rec, r.rev, e, true)
            .await
    }

    /// `locate` cannot tell whether `rows` went through: the application
    /// decides (K9); nothing of the placement is sent meanwhile.
    async fn uncertain(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        outcome: Value,
    ) -> Result<Step, EngineError> {
        self.settle(tenant, p, rows, DeliveryState::Uncertain, Some(outcome))
            .await?;
        self.mark(tenant, p, Delivery::Uncertain).await?;
        Ok(Step::GivenUp)
    }

    /// `locate` found objects that may be the write of `rows`: the
    /// application picks one or sends again (K9). It is told which of them
    /// are deleted: of those it has nothing to show.
    async fn ambiguous(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        candidates: &[Candidate],
    ) -> Result<Step, EngineError> {
        let key = |c: &Candidate| c.key.0.clone();
        let keys: Vec<String> = candidates.iter().map(key).collect();
        let deleted: Vec<String> = candidates.iter().filter(|c| c.deleted).map(key).collect();
        let o = json!({ "reason": "ambiguous", "candidates": keys, "deleted": deleted });
        self.uncertain(tenant, p, rows, o).await
    }

    /// `r` may have reached the provider: `Sent` of a write recorded and not
    /// known clean. A durable `Sent` without a write (`settle`'s, before an
    /// outcome a crash kept from the log) sent nothing.
    fn unsure(&self, tenant: TenantId, p: PlacementId, r: &DueDelivery) -> bool {
        match lock(&self.inner.delivery.seen).get(&(tenant, r.mutation, p)) {
            Some(Seen::Sent { clean, .. }) => !clean,
            Some(Seen::Done(_)) => false,
            None => r.state == DeliveryState::Sent && r.sent.is_some(),
        }
    }

    /// The write last sent for `rows`: as this process sent it, or as the
    /// accept log keeps it (`DueDelivery::sent`, at the durable `sent_at`).
    /// `rows` are [`Self::unsure`]: each has one or the other. A create's
    /// answer ([`Sent::answered`]) goes before what other rows still hold.
    fn sent_write(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        t: &Target,
        item: &ItemView,
    ) -> Result<Sent, EngineError> {
        {
            let seen = lock(&self.inner.delivery.seen);
            let mine = || {
                rows.iter()
                    .filter_map(|r| match seen.get(&(tenant, r.mutation, p)) {
                        Some(Seen::Sent { write: Some(w), .. }) => Some(w),
                        _ => None,
                    })
            };
            if let Some(w) = mine().find(|w| w.answered.is_some()).or(mine().next()) {
                return Ok((**w).clone());
            }
        }
        let bad = |why: String| StoreError::Corrupt(format!("the `Sent` to placement {p}: {why}"));
        let answered = |r: &DueDelivery| {
            let w: Option<SentWrite> = r.sent.as_deref().and_then(|j| serde_json::from_str(j).ok());
            w.is_some_and(|w| w.op == "create" && w.validator.is_some())
        };
        let last = rows
            .iter()
            .max_by_key(|r| (answered(r), r.sent_at))
            .ok_or_else(|| bad("no delivery".into()))?;
        let json = last.sent.as_deref().ok_or_else(|| bad("no write".into()))?;
        let w: SentWrite = serde_json::from_str(json).map_err(|e| bad(e.to_string()))?;
        let at = last.sent_at.ok_or_else(|| bad("no time".into()))?;
        let body = |w: &SentWrite| Raw {
            media_type: w.media_type.unwrap_or(MediaType::Json),
            body: w.body.clone().unwrap_or_default().into_bytes(),
        };
        let target = RemoteRef {
            collection: w.collection.clone(),
            key: w.key.clone(),
        };
        let validator = w
            .validator
            .clone()
            .unwrap_or_else(|| item.validator.clone());
        let op = match w.op.as_str() {
            "create" => WriteOp::create(w.collection.clone(), w.key.clone(), body(&w)),
            "delete" => WriteOp::delete(target, validator),
            // `locate` looks for the object, not at the base: the item's raw stands in.
            _ => WriteOp::update(
                target,
                WriteBase::new(validator, item.raw.clone().unwrap_or_else(|| body(&w))),
                body(&w),
            ),
        };
        let answered = matches!(op, WriteOp::Create { .. })
            .then_some(w.validator)
            .flatten();
        Ok(Sent {
            req: WriteRequest::new(t.entity.kind, op, at),
            target: w.target,
            answered,
            since: w.since,
        })
    }

    /// The deliveries failed for good: `reason`, and the entity goes back to
    /// the provider's state when nothing else of it is on its way.
    async fn reject(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        reason: &str,
        msg: Option<String>,
    ) -> Result<Step, EngineError> {
        let step = self.fail(tenant, p, t, reason, msg).await?;
        if t.entity.placements.len() == 1 {
            let settled: Vec<Pos> = t.rows.iter().map(|r| r.mutation).collect();
            // Settled, an entity the provider deleted may be pruned by now.
            gone_ok(self.compensate_settled(tenant, t.entity.id, settled).await)?;
        }
        Ok(step)
    }

    /// The write that brings the provider to the projection of the entity,
    /// with that projection (`None` for a delete); `None` if it has it.
    #[allow(clippy::type_complexity)]
    fn request(
        &self,
        wf: &WriteFn,
        codecs: &crate::Codecs,
        placement: PlacementId,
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
        let object = |d: &CanonicalJson| match serde_json::from_str(d.get()) {
            Ok(Value::Object(m)) => Some(unstamped(m)),
            _ => None,
        };
        let ours = unstamped(projected(wf, doc).ok_or("the entity does not project")?);
        let whole = object(doc).ok_or("the entity is not an object")?;
        // The provider's last state is the raw layer (`observed` is the entity's).
        let (base, mut edits) = match provisional {
            false => {
                let o = ingest::provider_state(item, codecs, self.index())
                    .ok_or("the item does not decode")?;
                let base = unstamped(projected(wf, &o).ok_or("the item does not project")?);
                let state = object(&o).ok_or("the item is not an object")?;
                (base, patch::diff(&state, &whole))
            }
            true => (patch::Map::new(), whole),
        };
        let p = patch::diff(&base, &ours);
        if edits.is_empty() && !provisional {
            return Ok(None);
        }
        let mut sent = ours;
        // The codec has no clock and iCalendar needs a DTSTAMP (K4), which
        // holds whole seconds.
        if provisional {
            let at = jiff::Timestamp::from_second(now.as_second()).map_err(|e| e.to_string())?;
            let at = serde_json::to_value(at).map_err(|e| e.to_string())?;
            edits.insert(merge::STAMP.into(), at.clone());
            sent.insert(merge::STAMP.into(), at);
        }
        let raw = (!provisional).then(|| item.raw.clone()).flatten();
        // The codec gets our edits as the entity has them, not their
        // projection: it refuses one the provider would lose a part of
        // (`Unsupported`), and writes the projection of the rest.
        let body = (wf.encode)(raw.as_ref(), &edits).map_err(|e| e.to_string())?;
        // Edits of what the provider does not carry at all change nothing there.
        if p.is_empty() && !provisional {
            return Ok(None);
        }
        let op = match raw {
            // The item may be stored under the provider's key of the object
            // already (`Codecs::created_key`); the create carries the reserved one.
            None => WriteOp::create(col.remote.remote.clone(), reserved_key(placement), body),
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
            // Named by the provider and found all the same: by our marker
            // (People), changed since, or by its content as the adapter
            // compares it (Tasks), but decoded it differs from what we sent.
            Located::Found { object, .. } if matches!(&req.op, WriteOp::Create { client_key, .. } if *client_key != object.key) => {
                Resume::Changed(object.key)
            }
            // Someone else's object on our key; an update that did not go through.
            Located::Found { .. } if create => Resume::Collision,
            Located::Found { .. } | Located::Absent => Resume::Send,
            Located::Ambiguous { candidates, .. } => {
                let live = |c: RemoteRef| Candidate {
                    key: c.key,
                    deleted: false,
                };
                Resume::Ambiguous(candidates.into_iter().map(live).collect())
            }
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
        // The target may be of a `Sent` recorded by an older version, whose
        // codec projected otherwise: both sides under today's projection.
        let target = match (wf.project)(&Value::Object(target.clone())) {
            Some(Value::Object(m)) => m,
            _ => target.clone(),
        };
        projected(wf, &doc).map(unstamped) == Some(unstamped(target))
    }

    /// The provider's state `o`, an answer as `asof` says, as an incoming
    /// change. Returns the mutations that lost to it.
    async fn incoming(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        o: RemoteObject,
        asof: AsOf,
    ) -> Result<Vec<Pos>, EngineError> {
        let (codecs, index) = (cx.codecs, self.index());
        let (upserts, _) =
            blocking(move || Ok(ingest::prepare(vec![o], Vec::new(), &codecs, index))).await?;
        let w = page(col.id, upserts, Vec::new(), Vec::new());
        let done = self.commit_page(tenant, cx, col, w, asof).await?;
        Ok(done.1)
    }

    /// The provider no longer has the item: an incoming deletion.
    async fn removed(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        item: &ItemView,
        asof: AsOf,
    ) -> Result<Vec<Pos>, EngineError> {
        let w = page(col.id, Vec::new(), Vec::new(), vec![item.key.clone()]);
        let done = self.commit_page(tenant, cx, col, w, asof).await?;
        Ok(done.1)
    }

    /// `t` without the rows of `lost`: applied, but the provider's state read
    /// since has nothing of them. They end `conflict`, never `synced`.
    async fn superseded(
        &self,
        tenant: TenantId,
        p: PlacementId,
        t: &Target,
        lost: &[Pos],
    ) -> Result<Target, EngineError> {
        let rows = t.rows.iter().cloned();
        let (lost, rest): (Vec<DueDelivery>, Vec<DueDelivery>) =
            rows.partition(|r| lost.contains(&r.mutation));
        let o = json!({ "reason": "merge" });
        self.settle(tenant, p, &lost, DeliveryState::Conflict, Some(o))
            .await?;
        Ok(t.with(rest))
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
            // Settled, it may be pruned by now.
            gone_ok(self.mark(tenant, p, Delivery::Failed).await)?;
        }
        Ok(Step::GivenUp)
    }

    /// A provider error of `apply`, of `locate` or of the credentials before
    /// them. A delivery that may have reached the provider never fails here:
    /// the account is marked and the delivery waits, to resume with `locate`.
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
        let unsure = t.rows.iter().any(|r| self.unsure(tenant, p, r));
        let fail = |reason: &'static str| async move {
            match unsure {
                true => Ok(Step::Wait),
                false => self.fail(tenant, p, t, reason, None).await,
            }
        };
        match e {
            EngineError::Sync(SyncError::Unauthorized) if !refreshed && rec_oauth(self, rec) => {
                Ok(Step::Wait)
            }
            EngineError::Sync(SyncError::Unauthorized | SyncError::ReauthRequired { .. }) => {
                self.require_reauth(rec, rev, &e).await?;
                fail(REAUTH_REQUIRED).await
            }
            EngineError::Sync(SyncError::MissingScope { .. }) => {
                if let Some(c) = &t.col {
                    self.record_error(tenant, Some(c.id), MISSING_SCOPE.into(), true)
                        .await;
                }
                self.enqueue(crate::discover_job(tenant, rec.id, self.now()))
                    .await?;
                fail(MISSING_SCOPE).await
            }
            EngineError::Sync(SyncError::RateLimited { retry_after }) => {
                let until =
                    crate::after(self.now(), retry_after.unwrap_or(Duration::from_secs(30)));
                self.with_rt(rec, |rt| rt.blocked_until = Some(until));
                Ok(Step::Limited)
            }
            // The discovery wakes the delivery. A collection it still lists,
            // though it answers as gone, is asked again with a growing delay.
            e @ EngineError::Sync(SyncError::Rediscover) => {
                self.enqueue(crate::discover_job(tenant, rec.id, self.now()))
                    .await?;
                Ok(Step::Down(e))
            }
            EngineError::Stopped => Ok(Step::Wait),
            e @ (EngineError::Sync(SyncError::Transient(_)) | EngineError::Store(_)) => {
                Ok(Step::Down(e))
            }
            _ if unsure => Ok(Step::Wait),
            // `Permanent` and the rest: refused like `Rejected` (`ProviderWrite::apply`).
            e => {
                self.reject(tenant, p, t, "rejected", Some(e.to_string()))
                    .await
            }
        }
    }

    /// Records `Sent` of `write` for `rows`, durably, before it goes out.
    /// `Err` with why nothing was recorded: `locate` could not ask about the
    /// write after a restart ([`SentWrite::of`]), or the accept log refuses a
    /// record that large. A `Sent` without a write (`settle`'s, before an
    /// outcome) hands nothing over: its rows are clean.
    async fn sent(
        &self,
        tenant: TenantId,
        p: PlacementId,
        rows: &[DueDelivery],
        write: Option<Arc<Sent>>,
    ) -> Result<Result<(), String>, EngineError> {
        let at = write.as_ref().map_or_else(|| self.now(), |w| w.req.sent_at);
        let json = match write.as_deref().map(SentWrite::of) {
            None => None,
            Some(Some(w)) => {
                Some(serde_json::to_string(&w).map_err(|e| StoreError::Backend(e.into()))?)
            }
            Some(None) => return Ok(Err("the write cannot be kept for `locate`".into())),
        };
        let mut bodies = Vec::with_capacity(rows.len());
        for r in rows {
            let body = SentBody {
                mutation: r.mutation,
                placement: p,
                at,
                write: json.clone(),
            }
            .encode()?;
            if body.len() > MAX_CMD_BODY {
                let n = body.len();
                return Ok(Err(format!(
                    "the write is too large to record ({n} bytes, at most {MAX_CMD_BODY})"
                )));
            }
            bodies.push(body);
        }
        for body in bodies {
            self.record(Cmd {
                tenant,
                kind: CmdKind::Sent,
                body,
            })
            .await?;
        }
        let mut seen = lock(&self.inner.delivery.seen);
        for r in rows {
            let s = Seen::Sent {
                clean: write.is_none(),
                write: write.clone(),
            };
            seen.insert((tenant, r.mutation, p), s);
        }
        Ok(Ok(()))
    }

    /// The provider is known not to have `rows` (refused, a `Conflict`, or
    /// `locate` found it absent): no `locate` before the next `Sent`.
    fn forget(&self, tenant: TenantId, p: PlacementId, rows: &[DueDelivery]) {
        let mut seen = lock(&self.inner.delivery.seen);
        for r in rows {
            let s = Seen::Sent {
                clean: true,
                write: None,
            };
            seen.insert((tenant, r.mutation, p), s);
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
            }
            .encode()?;
            self.record(Cmd {
                tenant,
                kind: CmdKind::Outcome,
                body,
            })
            .await?;
            lock(&self.inner.delivery.seen).insert((tenant, r.mutation, p), Seen::Done(state));
            self.inner.delivery.settled.notify_waiters();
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
                    versions: None,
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

/// The version of `item` ([`musubi_model::store::Versions`]).
fn version(item: &ItemView) -> Validator {
    match item.tombstone {
        true => Validator(String::new()),
        false => item.validator.clone(),
    }
}

/// The version the write `op` was sent over.
fn replaced(op: &WriteOp) -> Validator {
    match op {
        WriteOp::Update { base, .. } => base.validator.clone(),
        WriteOp::Delete { validator, .. } => validator.clone(),
        _ => Validator(String::new()),
    }
}

/// An answer about `item`, asked for since it was read.
fn since(item: &ItemView) -> AsOf {
    AsOf::over(item.key.clone(), version(item))
}

/// What `locate` found out.
enum Resume {
    Applied(Option<RemoteObject>),
    /// Our create made the object at this key; its content changed since.
    Changed(RemoteKey),
    Deleted,
    Collision,
    Ambiguous(Vec<Candidate>),
    Send,
    Later,
}

/// An object that may be a write of ours.
struct Candidate {
    key: RemoteKey,
    /// The provider no longer has it.
    deleted: bool,
}

fn rec_oauth<S: Storage + 'static>(e: &Engine<S>, rec: &AccountRecord) -> bool {
    e.inner
        .providers
        .get(&rec.provider)
        .is_some_and(|(p, _)| p.oauth().is_some())
}

/// The variant of `o`, for the log: never its object, which carries user data.
fn outcome_name(o: &ApplyOutcome) -> &'static str {
    match o {
        ApplyOutcome::Applied { .. } => "applied",
        ApplyOutcome::Conflict { .. } => "conflict",
        ApplyOutcome::KeyTaken { .. } => "key_taken",
        ApplyOutcome::Rejected { .. } => "rejected",
        ApplyOutcome::Uncertain => "uncertain",
        _ => "other",
    }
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

/// A projection without the time of the last change, which every write moves.
fn unstamped(mut m: patch::Map) -> patch::Map {
    m.remove(merge::STAMP);
    m
}

fn decode(cx: &Cx, o: &RemoteObject, index: ingest::Index) -> Option<CanonicalJson> {
    let (mut w, _) = ingest::prepare(vec![o.clone()], Vec::new(), &cx.codecs, index);
    w.pop()?.canonical
}

#[cfg(test)]
mod tests {
    use super::*;
    use musubi_model::EntityId;

    fn row(m: u64, p: PlacementId, state: DeliveryState) -> DueDelivery {
        DueDelivery {
            id: m,
            mutation: Pos(m),
            placement: p,
            remote_key: None,
            state,
            sent: None,
            outcome: None,
            stale: false,
            attempts: 0,
            sent_at: None,
            entity: EntityId::from_u128(1),
            kind: EntityKind::Event,
        }
    }

    /// The applier is held: tenant `a`'s outbox still lists a delivery as
    /// `pending` that this process settled, and only `seen` knows. A pass of
    /// tenant `b` must keep that, or `a`'s next pass sends it again.
    #[test]
    fn a_pass_keeps_the_seen_of_other_tenants() {
        let (a, b) = (TenantId::from_u128(1), TenantId::from_u128(2));
        let p = PlacementId::from_u128(3);
        let key = (a, Pos(1), p);
        let mut seen = HashMap::from([(key, Seen::Done(DeliveryState::Synced))]);
        forget_shown(&mut seen, b, &[]);
        assert!(seen.contains_key(&key), "b's pass dropped a's entry");
        forget_shown(&mut seen, a, &[row(1, p, DeliveryState::Pending)]);
        assert!(seen.contains_key(&key), "the outcome is not applied yet");
        // Applied: the outbox no longer lists it.
        forget_shown(&mut seen, a, &[]);
        assert!(seen.is_empty());
    }
}
