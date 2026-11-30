//! The write API (docs/plan/phase3.md K9): mutations through the accept log,
//! what became of their deliveries, and conflicts.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use musubi_engine::{
    Body, EngineError, MutationStatus, Proposal, Resolve, Resolved, Submitted, candidates,
};
use musubi_model::control::Scope;
use musubi_model::event::PatchObject;
use musubi_model::store::{DeliveryState, DueDelivery, MutationOp, Pos};
use musubi_model::{
    CollectionId, EntityId, EntityKind, MutationError, RemoteKey, Storage, StoreError, TenantId,
    TenantStore,
};
use musubi_store_sqlite::acceptlog::{AcceptLogError, Accepted, Acceptor, AcceptorOptions, Ticket};
use musubi_store_sqlite::{SqliteControl, SqliteStorage};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::Config;
use crate::crypto::{random, sha256};
use crate::{ApiError, App, Caller, SyncEngine};

/// Longest `timeout_ms` of `?wait=`.
pub(crate) const WAIT_MAX: Duration = Duration::from_secs(30);
/// How long a request waits for its tenant's replay before `503`.
const REPLAY_WAIT: Duration = Duration::from_secs(2);
/// Longest `Idempotency-Key`.
const KEY_MAX: usize = 255;

type Out = Result<(StatusCode, Json<Value>), ApiError>;

/// Opens the node's accept log over `<data>/tenants`, makes it the outboxes'
/// writer and the engine's record log, and cues a projection after each
/// applier commit. The log holds the engine (the cue); the engine holds the
/// log weakly, so dropping the node closes the log.
pub(crate) fn open_acceptor(
    c: &Config,
    control: &Arc<SqliteControl>,
    storage: &Arc<SqliteStorage>,
    engine: &SyncEngine,
) -> Result<Arc<Acceptor>, String> {
    let rt = tokio::runtime::Handle::try_current()
        .map_err(|e| format!("the accept log needs the async runtime: {e}"))?;
    let mut o = AcceptorOptions::new(c.accept_log_dir(), c.data_dir.join("tenants"));
    let cue = engine.clone();
    o.on_applied = Some(Arc::new(move |tenant, _| {
        let e = cue.clone();
        // The applier's thread does not wait for the projection.
        rt.spawn(async move {
            if let Err(err) = e.project(tenant).await {
                tracing::error!(%tenant, error = %err, "projecting applied mutations");
            }
        });
    }));
    let acceptor = Arc::new(Acceptor::open(control.clone(), o).map_err(|e| e.to_string())?);
    storage.set_outbox_writer(acceptor.outbox_writer());
    let log = Arc::downgrade(&acceptor);
    engine.record_log(Arc::new(move |cmd| {
        let a = log.upgrade().ok_or(EngineError::Stopped)?;
        a.log()
            .and_then(|l| l.submit(cmd))
            .and_then(Ticket::wait)
            .map_err(|e| StoreError::Backend(e.into()).into())
    }));
    Ok(acceptor)
}

/// The accept log's position of the last acknowledged record: a backup's
/// `meta.backup_log_head` (plan 3.5).
pub(crate) fn acked_head(app: &App) -> Result<u64, ApiError> {
    Ok(app.acceptor.log().map_err(ApiError::from)?.acked().0)
}

/// Waits for the replay of `tenant`'s outbox, at most [`REPLAY_WAIT`]; then
/// `503 replaying` while it goes on in the background (plan K9).
pub(crate) async fn replayed(app: &App, tenant: TenantId) -> Result<(), ApiError> {
    let e = app.engine.clone();
    let replay = tokio::spawn(async move { e.replay(tenant).await });
    match tokio::time::timeout(REPLAY_WAIT, replay).await {
        Ok(r) => Ok(r.map_err(|e| ApiError::internal(&e))??),
        Err(_) => Err(ApiError {
            retry_after: Some(1),
            ..ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "replaying",
                "the tenant's accepted mutations are being replayed; retry",
            )
        }),
    }
}

impl From<EngineError> for ApiError {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::Store(e) => e.into(),
            EngineError::Mutation(m) => m.into(),
            EngineError::Stopped => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "stopping",
                "the node is stopping",
            ),
            e => Self::internal(&e),
        }
    }
}

impl From<MutationError> for ApiError {
    fn from(m: MutationError) -> Self {
        let status = match &m {
            MutationError::StaleRevision { .. } => StatusCode::CONFLICT,
            MutationError::LostInRestore => StatusCode::GONE,
            MutationError::ProjectionLagging { .. } | MutationError::AcceptBackpressure => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        };
        let mut e = Self::new(status, m.code(), m.to_string());
        match m {
            MutationError::StaleRevision { current } => {
                e.extra = Some(Box::new(("current", json!(current))))
            }
            MutationError::UnsupportedField { fields } => {
                e.extra = Some(Box::new(("fields", json!(fields))))
            }
            MutationError::ProjectionLagging { retry_after } => {
                e.retry_after = Some(retry_after.as_secs().max(1));
            }
            MutationError::AcceptBackpressure => e.retry_after = Some(1),
            _ => {}
        }
        e
    }
}

impl From<AcceptLogError> for ApiError {
    fn from(e: AcceptLogError) -> Self {
        match e {
            AcceptLogError::IdemKeyReused { .. } => MutationError::IdempotencyKeyReused.into(),
            AcceptLogError::LostInRestore { .. } => MutationError::LostInRestore.into(),
            AcceptLogError::UnknownTenant { .. } => Self::not_found(),
            AcceptLogError::TooLarge(_) => Self::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "the mutation does not fit the accept log",
            ),
            e => Self::internal(&e),
        }
    }
}

/// The error of an accept: the engine's checks or the log's answer.
enum SubmitError {
    Engine(EngineError),
    Log(AcceptLogError),
}

impl From<EngineError> for SubmitError {
    fn from(e: EngineError) -> Self {
        SubmitError::Engine(e)
    }
}

impl From<AcceptLogError> for SubmitError {
    fn from(e: AcceptLogError) -> Self {
        SubmitError::Log(e)
    }
}

impl From<SubmitError> for ApiError {
    fn from(e: SubmitError) -> Self {
        match e {
            SubmitError::Engine(e) => e.into(),
            SubmitError::Log(e) => e.into(),
        }
    }
}

/// What a mutation does, by its API name.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Op {
    Create,
    Update,
    Delete,
}

/// The body of `POST /v1/mutations`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MutationRequest {
    op: Op,
    kind: EntityKind,
    /// The entity of an update or a delete.
    entity: Option<EntityId>,
    /// The collection of a create.
    collection: Option<CollectionId>,
    /// The revision an update or a delete is based on.
    base_rev: Option<u64>,
    /// RFC 8984 `PatchObject`: the whole document of a create, the change of
    /// an update, empty for a delete.
    #[serde(default)]
    patch: PatchObject,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Wait {
    Primary,
    All,
}

#[derive(Deserialize)]
pub(crate) struct WaitParams {
    wait: Option<Wait>,
    timeout_ms: Option<u64>,
}

impl MutationRequest {
    /// The proposal of a valid request; a create draws its entity id.
    fn proposal(self) -> Result<Proposal, ApiError> {
        let op = match (self.op, self.entity, self.collection, self.base_rev) {
            (Op::Create, None, Some(collection), None) => MutationOp::Create { collection },
            (Op::Create, ..) => {
                return Err(ApiError::bad_request(
                    "a create names a collection, and no entity or base_rev",
                ));
            }
            (Op::Update, Some(_), None, Some(_)) => MutationOp::Update,
            (Op::Delete, Some(_), None, Some(_)) => MutationOp::Delete,
            _ => {
                return Err(ApiError::bad_request(
                    "an update or a delete names an entity and its base_rev, and no collection",
                ));
            }
        };
        participation_status(&self.patch)?;
        Ok(Proposal {
            entity: self
                .entity
                .unwrap_or_else(|| EntityId::from_bytes(random())),
            kind: self.kind,
            op,
            base_rev: self.base_rev,
            patch: self.patch,
        })
    }
}

/// `participants/*/participationStatus` may only set the account's own
/// `ATTENDEE` (plan 5.5, K8); anything else is `422` with the pointers.
///
/// shortcut: the account's own attendee identity is K8's work, blocked on a
/// second Google account; until it lands every such pointer is refused. Fill
/// in the identity check here once K8 stores it.
fn participation_status(patch: &PatchObject) -> Result<(), ApiError> {
    let fields: Vec<&String> = patch
        .keys()
        .filter(|k| {
            let p: Vec<&str> = k.split('/').collect();
            matches!(p.as_slice(), ["participants", _, "participationStatus"])
        })
        .collect();
    if fields.is_empty() {
        return Ok(());
    }
    Err(ApiError {
        extra: Some(Box::new(("fields", json!(fields)))),
        ..ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_own_attendee",
            "participationStatus is writable only for the account's own attendee",
        )
    })
}

/// The `Idempotency-Key` header (required).
fn idem_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| ApiError {
            code: "missing_idempotency_key",
            ..ApiError::bad_request("the Idempotency-Key header is required")
        })?;
    if key.len() > KEY_MAX {
        return Err(ApiError::bad_request(format!(
            "Idempotency-Key is longer than {KEY_MAX} bytes"
        )));
    }
    Ok(key.to_owned())
}

/// Accepts `p` under `key` (a retry with the same key and `hash` answers
/// the original mutation) and returns its position and entity.
async fn accept(
    app: &Arc<App>,
    tenant: TenantId,
    key: String,
    hash: [u8; 32],
    p: Proposal,
) -> Result<(Pos, EntityId), ApiError> {
    replayed(app, tenant).await?;
    let entity = p.entity;
    let acceptor = app.acceptor.clone();
    let submit = move |body: Body<'_>| -> Result<Submitted<SubmitError>, SubmitError> {
        match acceptor.accept(tenant, key, hash, || body().map_err(SubmitError::from))? {
            Accepted::New(t) => Ok(Submitted::New {
                pos: t.pos(),
                wait: Box::new(move || t.wait().map(drop).map_err(SubmitError::from)),
            }),
            Accepted::Duplicate(pos) => Ok(Submitted::Duplicate {
                pos,
                wait: Box::new(move || {
                    acceptor
                        .log()
                        .and_then(|l| l.wait_acked(pos))
                        .map_err(SubmitError::from)
                }),
            }),
        }
    };
    let acc = app.engine.accept(tenant, p, submit).await?;
    if acc.rev.is_some() {
        return Ok((acc.pos, entity));
    }
    // A retry: the original's entity (a create drew another id).
    let m = app.engine.mutation(tenant, acc.pos).await?;
    Ok((acc.pos, m.ok_or_else(ApiError::not_found)?.entity))
}

/// `POST /v1/mutations[?wait=primary|all&timeout_ms=]`: accepts a mutation
/// (`202` with `mutation`, `position`, `entity`). With `wait` it answers
/// once the deliveries ended (`200` with their states), or `202` with the
/// state so far after `timeout_ms` (at most 30 s).
pub(crate) async fn mutate(
    State(app): State<Arc<App>>,
    caller: Caller,
    headers: HeaderMap,
    Query(w): Query<WaitParams>,
    body: Bytes,
) -> Out {
    let tenant = caller.tenant(Scope::Admin)?;
    let key = idem_key(&headers)?;
    let timeout = Duration::from_millis(w.timeout_ms.unwrap_or(WAIT_MAX.as_millis() as u64));
    if timeout > WAIT_MAX {
        return Err(ApiError::bad_request(format!(
            "timeout_ms must be at most {}",
            WAIT_MAX.as_millis()
        )));
    }
    let v: Value =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("body: {e}")))?;
    // The canonical JSON (sorted keys) identifies the request, not its bytes.
    let hash = sha256(&serde_json::to_vec(&v).map_err(|e| ApiError::internal(&e))?);
    let req: MutationRequest =
        serde_json::from_value(v).map_err(|e| ApiError::bad_request(format!("body: {e}")))?;
    let (pos, entity) = accept(&app, tenant, key, hash, req.proposal()?).await?;
    let Some(wait) = w.wait else {
        let m = json!({ "mutation": id(pos), "position": id(pos), "entity": entity });
        return Ok((StatusCode::ACCEPTED, Json(m)));
    };
    let placements = match wait {
        Wait::All => Vec::new(),
        Wait::Primary => primary(&app, tenant, entity).await?,
    };
    let until = tokio::time::Instant::now() + timeout;
    let m = app
        .engine
        .wait_delivered(tenant, pos, &placements, until)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let status = if m.delivered(&placements) {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(mutation_json(pos, &m))))
}

/// The entity's primary placements (all of them in phase 3); none before
/// the projection of its create, which waits for every delivery then.
async fn primary(
    app: &App,
    tenant: TenantId,
    entity: EntityId,
) -> Result<Vec<musubi_model::PlacementId>, ApiError> {
    let e = app.engine.entity(tenant, entity).await?;
    Ok(e.map(|e| {
        e.placements
            .iter()
            .filter(|p| p.role == musubi_model::placement::Role::Primary)
            .map(|p| p.id)
            .collect()
    })
    .unwrap_or_default())
}

/// A position as the API shows it: an opaque string.
fn id(pos: Pos) -> String {
    pos.0.to_string()
}

fn parse_id(s: &str) -> Result<Pos, ApiError> {
    s.parse()
        .map(Pos)
        .map_err(|_| ApiError::bad_request("bad mutation id"))
}

/// What became of the mutation: `state` sums up its deliveries (the worst
/// one; `pending` before the outbox has it, `synced` with nothing to deliver).
fn mutation_json(pos: Pos, m: &MutationStatus) -> Value {
    let rank = |s: DeliveryState| match s {
        DeliveryState::Failed => 0,
        DeliveryState::Conflict => 1,
        DeliveryState::Uncertain => 2,
        DeliveryState::Pending => 3,
        DeliveryState::Sent => 4,
        DeliveryState::Synced => 5,
        DeliveryState::Cancelled => 6,
    };
    let state = match m
        .deliveries
        .iter()
        .map(|d| d.state)
        .min_by_key(|s| rank(*s))
    {
        _ if !m.applied => DeliveryState::Pending,
        Some(s) => s,
        None => DeliveryState::Synced,
    };
    let op = match m.op {
        MutationOp::Create { .. } => "create",
        MutationOp::Update => "update",
        MutationOp::Delete => "delete",
    };
    let deliveries: Vec<Value> = m.deliveries.iter().map(delivery_json).collect();
    json!({
        "mutation": id(pos), "position": id(pos), "entity": m.entity, "kind": m.kind,
        "op": op, "state": state, "deliveries": deliveries,
    })
}

fn delivery_json(d: &DueDelivery) -> Value {
    let outcome: Value = d
        .outcome
        .as_deref()
        .and_then(|o| serde_json::from_str(o).ok())
        .unwrap_or(Value::Null);
    let mut v = json!({
        "placement": d.placement, "state": d.state, "attempts": d.attempts,
        "reason": outcome["reason"], "message": outcome["message"],
    });
    if d.state == DeliveryState::Uncertain {
        v["candidates"] = json!(candidates(d.outcome.as_deref()));
    }
    v
}

/// `GET /v1/mutations/{id}`: the mutation's deliveries, one per placement;
/// `410 lost_in_restore` for a position a restore lost.
pub(crate) async fn mutation(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(mid): Path<String>,
) -> Out {
    let tenant = caller.tenant(Scope::Read)?;
    let pos = parse_id(&mid)?;
    replayed(&app, tenant).await?;
    let m = app
        .engine
        .mutation(tenant, pos)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok((StatusCode::OK, Json(mutation_json(pos, &m))))
}

/// The body of `POST /v1/mutations/{id}/resolve`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "action", rename_all = "snake_case")]
pub(crate) enum ResolveRequest {
    /// The candidate with this remote key is the write.
    Adopt { candidate: String },
    /// Send again, risking a duplicate.
    Resend,
}

/// `POST /v1/mutations/{id}/resolve`: the application's answer to an
/// `uncertain` delivery with candidates (plan 5.3). `409` without one.
pub(crate) async fn resolve(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(mid): Path<String>,
    Json(req): Json<ResolveRequest>,
) -> Out {
    let tenant = caller.tenant(Scope::Admin)?;
    let pos = parse_id(&mid)?;
    replayed(&app, tenant).await?;
    let how = match req {
        ResolveRequest::Adopt { candidate } => Resolve::Adopt(RemoteKey(candidate)),
        ResolveRequest::Resend => Resolve::Resend,
    };
    match app.engine.resolve(tenant, pos, how).await? {
        Resolved::Done => {}
        Resolved::NotUncertain => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "not_uncertain",
                "the mutation has no uncertain delivery",
            ));
        }
        Resolved::NoSuchCandidate => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "no_such_candidate",
                "not a candidate of the delivery, or gone from the provider",
            ));
        }
        Resolved::Busy => {
            return Err(ApiError {
                retry_after: Some(1),
                ..ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "busy",
                    "the delivery is being worked on; retry",
                )
            });
        }
    }
    let m = app
        .engine
        .mutation(tenant, pos)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok((StatusCode::OK, Json(mutation_json(pos, &m))))
}

#[derive(Deserialize)]
pub(crate) struct ConflictParams {
    entity: EntityId,
}

fn conflict_json(id: u64, r: &musubi_model::store::ConflictRow, resolved: bool) -> Value {
    json!({
        "id": id.to_string(), "entity": r.entity, "placement": r.placement, "field": r.field,
        "ours": r.ours, "theirs": r.theirs, "base": r.base, "at": r.at, "resolved": resolved,
    })
}

/// `GET /v1/conflicts?entity=`: the entity's open conflicts, oldest first:
/// per field the value that lost (`ours`) and the one that won (`theirs`).
pub(crate) async fn conflicts(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(p): Query<ConflictParams>,
) -> Out {
    let tenant = caller.tenant(Scope::Read)?;
    let rows = app
        .run(move |a| Ok(a.storage.open(tenant)?.conflicts(p.entity)?))
        .await?;
    let rows: Vec<Value> = rows
        .iter()
        .map(|(id, r)| conflict_json(*id, r, false))
        .collect();
    Ok((StatusCode::OK, Json(json!({ "conflicts": rows }))))
}

/// The body of `POST /v1/conflicts/{id}/resolve`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub(crate) enum ConflictAction {
    /// Keep what won; only closes the conflict.
    Dismiss,
    /// Bring back the value that lost, as a new mutation.
    Restore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConflictResolveRequest {
    action: ConflictAction,
}

/// `POST /v1/conflicts/{id}/resolve`: closes an open conflict; `restore`
/// first accepts a new mutation that sets the field to the value that lost
/// (`Idempotency-Key` required, `202` with the mutation). `409` once closed,
/// a retry of a restore that went through included.
pub(crate) async fn resolve_conflict(
    State(app): State<Arc<App>>,
    caller: Caller,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Json(req): Json<ConflictResolveRequest>,
) -> Out {
    let tenant = caller.tenant(Scope::Admin)?;
    // `engine.entity` replays without a limit; this answers `503` instead.
    replayed(&app, tenant).await?;
    let cid: u64 = cid
        .parse()
        .map_err(|_| ApiError::bad_request("bad conflict id"))?;
    let (row, resolved) = app
        .run(move |a| Ok(a.storage.open(tenant)?.conflict(cid)?))
        .await?
        .ok_or_else(ApiError::not_found)?;
    let closed = || ApiError::new(StatusCode::CONFLICT, "resolved", "the conflict is closed");
    if resolved {
        return Err(closed());
    }
    let mut out = conflict_json(cid, &row, true);
    let mut status = StatusCode::OK;
    if let ConflictAction::Restore = req.action {
        let key = idem_key(&headers)?;
        if row.field.is_empty() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "not_restorable",
                "the conflict is about the whole entity; write it anew",
            ));
        }
        let current = app
            .engine
            .entity(tenant, row.entity)
            .await?
            .filter(|e| !e.tombstone)
            .ok_or_else(ApiError::not_found)?;
        let value = match &row.ours {
            Some(v) => serde_json::from_str(v.get()).map_err(|e| ApiError::internal(&e))?,
            None => Value::Null,
        };
        let mut patch = PatchObject::new();
        patch.insert(row.field.clone(), value);
        let hash = sha256(format!("conflict {cid} restore").as_bytes());
        let p = Proposal {
            entity: row.entity,
            kind: current.kind,
            op: MutationOp::Update,
            base_rev: Some(current.rev),
            patch,
        };
        let (pos, _) = accept(&app, tenant, key, hash, p).await?;
        out["mutation"] = json!(id(pos));
        out["position"] = json!(id(pos));
        status = StatusCode::ACCEPTED;
    }
    // Closed meanwhile: a restore stays accepted, a dismissal did nothing.
    let closed_now = app.engine.resolve_conflict(tenant, cid).await?;
    if !closed_now && matches!(req.action, ConflictAction::Dismiss) {
        return Err(closed());
    }
    Ok((status, Json(out)))
}
