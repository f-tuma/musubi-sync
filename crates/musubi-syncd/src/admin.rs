//! Instance administration: tenants, API keys, storage statistics, and the
//! `backup` (running node) / `restore` (stopped node) operations.
//!
//! What a backup consists of and what makes it complete is
//! [`musubi_store_sqlite::backup`]; `restore` accepts only a complete one and
//! writes the restore marker (docs/plan/phase3.md 3.5).
//!
//! Tenants are created, deleted and backed up under one lock
//! (`App::tenant_set`), so every tenant a backup's `control.db` names has
//! its data in the backup.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LockResult, PoisonError, TryLockError, TryLockResult};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use jiff::Timestamp;
use musubi_model::control::{ApiKeyHash, ApiKeyRecord, Scope, TenantReference};
use musubi_model::{Chain, ControlStore, Storage, StoreError, TenantId, TenantStore};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::backup::{self, BackupError};
use musubi_store_sqlite::datadir::{self, private_dir_all, set_mode};
use musubi_store_sqlite::outbox_loss;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::codes::Code;
use crate::config::Config;
use crate::crypto::{random, random_token, sha256};
use crate::read::hex;
use crate::{ApiError, App, Caller, lock_data_dir};

/// The guard of `App::tenant_set` from `lock`, waited for when `try_lock` finds
/// it held; the wait is announced as `_name` to the crash harness.
fn wait_for<G>(
    _name: &str,
    try_lock: impl FnOnce() -> TryLockResult<G>,
    lock: impl FnOnce() -> LockResult<G>,
) -> G {
    match try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            #[cfg(feature = "crash-points")]
            musubi_store_sqlite::crash::mark(_name);
            lock().unwrap_or_else(PoisonError::into_inner)
        }
    }
}

/// Most tenants one page lists.
const TENANTS_LIMIT: u32 = 1000;

type Created = Result<(StatusCode, Json<Value>), ApiError>;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantRequest {
    /// Makes the creation repeatable: at most one tenant has it.
    reference: Option<String>,
    /// Issues a key of the tenant with this scope.
    scope: Option<Scope>,
}

/// `POST /v1/admin/tenants`. Refused while a backup runs: this request has a
/// timeout, and one that waited would create the tenant after its `503`.
///
/// With a `reference` a repeat finds the tenant of the first call and answers
/// `200`. A `scope` issues a new key each time, as the key of a lost answer
/// cannot be read from its hash; a repeat ends the tenant's keys that were
/// never presented, the lost one among them.
pub(crate) async fn create_tenant(
    State(app): State<Arc<App>>,
    caller: Caller,
    body: Bytes,
) -> Created {
    caller.admin()?;
    // v0.1 has no body here.
    let req: TenantRequest = match body.is_empty() {
        true => TenantRequest::default(),
        false => serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(e.to_string()))?,
    };
    let reference = match req.reference {
        Some(r) => Some(TenantReference::new(r).ok_or_else(|| {
            ApiError::bad_request("`reference` is 16 to 128 characters of A-Z, a-z, 0-9, - and _")
        })?),
        None => None,
    };
    let (status, body) = app
        .run(move |a| {
            let (id, status) = tenant_of(a, reference.as_ref())?;
            let mut body = json!({ "id": id });
            if let Some(r) = reference {
                body["reference"] = json!(r);
            }
            if let Some(scope) = req.scope {
                let repeat = status == StatusCode::OK;
                body["key"] = issue_key(a, id, scope, repeat)?;
            }
            Ok((status, body))
        })
        .await?;
    Ok((status, Json(body)))
}

/// The tenant with `reference` (`200`), or a new one (`201`).
fn tenant_of(
    a: &App,
    reference: Option<&TenantReference>,
) -> Result<(TenantId, StatusCode), ApiError> {
    let existing = || match reference {
        Some(r) => a.control.tenant_by_reference(r),
        None => Ok(None),
    };
    if let Some(id) = existing()? {
        return Ok((id, StatusCode::OK));
    }
    let _tenants = match a.tenant_set.try_read() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                Code::BackupRunning,
                "a backup is running; no tenant was created, retry after it",
            ));
        }
    };
    let id = TenantId::from_bytes(random());
    // The data first: a crash in between leaves a directory no tenant
    // names, never a tenant without data.
    a.storage.create_tenant(id)?;
    let inserted = match reference {
        Some(r) => a.control.insert_referenced_tenant(id, r),
        None => a.control.insert_tenant(id),
    };
    let Err(e) = inserted else {
        return Ok((id, StatusCode::CREATED));
    };
    if let Err(left) = a.storage.delete_tenant(id) {
        tracing::error!(tenant = %id, error = %Chain(&left), "data of a tenant not created");
    }
    // A concurrent call with the same reference was first.
    match (e, existing()?) {
        (StoreError::AlreadyExists, Some(first)) => Ok((first, StatusCode::OK)),
        (e, _) => Err(e.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TenantsQuery {
    after: Option<TenantId>,
    limit: Option<u32>,
}

/// `GET /v1/admin/tenants`.
pub(crate) async fn tenants(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(q): Query<TenantsQuery>,
) -> Result<Json<Value>, ApiError> {
    caller.admin()?;
    let limit = q.limit.unwrap_or(TENANTS_LIMIT);
    if !(1..=TENANTS_LIMIT).contains(&limit) {
        return Err(ApiError::bad_request(format!(
            "`limit` is 1 to {TENANTS_LIMIT}"
        )));
    }
    let tenants = app
        .run(move |a| Ok(a.control.tenant_records(q.after, limit)?))
        .await?;
    let next = tenants
        .last()
        .filter(|_| tenants.len() == limit as usize)
        .map(|t| t.id);
    Ok(Json(json!({ "tenants": tenants, "next": next })))
}

/// `DELETE /v1/admin/tenants/{id}`: accounts, data, keys and jobs.
///
/// Each account is removed through the engine first: it stops the account's
/// watch channels at Google while the account's tokens still exist, then
/// deletes them. Only then go the tenant's rows, store and commit channel.
///
/// The tenant is marked first, so an OAuth callback finishing meanwhile does
/// not add an account after the listing. The work runs in its own task: a
/// client that gives up does not cut it short.
pub(crate) async fn delete_tenant(
    State(app): State<Arc<App>>,
    caller: Caller,
    UrlPath(id): UrlPath<TenantId>,
) -> Result<StatusCode, ApiError> {
    caller.admin()?;
    tokio::spawn(async move {
        let _one = app.removing.lock().await;
        app.deleting().insert(id);
        let res = remove_tenant(&app, id).await;
        app.deleting().remove(&id);
        res
    })
    .await
    .map_err(|e| ApiError::internal(&e))??;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_tenant(app: &Arc<App>, id: TenantId) -> Result<(), ApiError> {
    // Removing the accounts needs the tenant's store: refused before anything goes.
    let accounts = app
        .run(move |a| {
            a.usable(id)?;
            Ok(a.control.accounts(id)?)
        })
        .await?;
    for acc in accounts {
        app.engine
            .remove_account(acc.id)
            .await
            .map_err(|e| ApiError::internal(&e))?;
    }
    app.run(move |a| {
        let _tenants = wait_for(
            "tenant-set-read",
            || a.tenant_set.try_read(),
            || a.tenant_set.read(),
        );
        // A tombstoned tenant whose files are still there: the deletion before
        // this one stopped halfway, and this one finishes it.
        let again = match a.control.delete_tenant(id) {
            Ok(()) => false,
            Err(StoreError::NotFound) if a.control.tombstones()?.contains(&id) => true,
            Err(e) => return Err(e.into()),
        };
        a.engine.forget_tenant(id);
        a.bus.remove(id);
        // The files go only after the applies in flight (docs/plan/phase3.md 3.4).
        a.acceptor.release(id);
        match a.storage.delete_tenant(id) {
            Err(StoreError::NotFound) if !again => Ok(()),
            r => Ok(r?),
        }
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyRequest {
    scope: Scope,
}

/// `POST /v1/admin/tenants/{id}/keys`: the key is shown once; only its
/// SHA-256 is stored, and its hex is the key's id.
pub(crate) async fn create_key(
    State(app): State<Arc<App>>,
    caller: Caller,
    UrlPath(tenant): UrlPath<TenantId>,
    Json(req): Json<KeyRequest>,
) -> Created {
    caller.admin()?;
    let key = app
        .run(move |a| issue_key(a, tenant, req.scope, false))
        .await?;
    Ok((StatusCode::CREATED, Json(key)))
}

/// A new key of `tenant`, as the API shows it once. With `replace` the keys of
/// the tenant nobody presented yet end with it.
fn issue_key(a: &App, tenant: TenantId, scope: Scope, replace: bool) -> Result<Value, ApiError> {
    let key = format!("mk_{}", random_token());
    let hash = sha256(key.as_bytes());
    // The control schema has no foreign keys: check the tenant here.
    a.usable(tenant)?;
    a.storage.open(tenant)?;
    let record = ApiKeyRecord {
        hash: ApiKeyHash(hash),
        tenant,
        scope,
        created: Timestamp::now(),
        revoked: None,
        used: None,
    };
    match replace {
        true => a.control.replace_unused_api_keys(&record)?,
        false => a.control.insert_api_key(&record)?,
    }
    Ok(json!({ "key": key, "id": hex(&hash), "scope": scope }))
}

/// `DELETE /v1/admin/keys/{id}`.
pub(crate) async fn revoke_key(
    State(app): State<Arc<App>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, ApiError> {
    caller.admin()?;
    let hash = unhex32(&id).ok_or_else(ApiError::not_found)?;
    app.run(move |a| {
        Ok(a.control
            .revoke_api_key(&ApiKeyHash(hash), Timestamp::now())?)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// `GET /v1/admin/tenants/{id}/stats`. `late_wakes` is the whole node's
/// ([`musubi_engine::Engine::late_wakes`]).
pub(crate) async fn stats(
    State(app): State<Arc<App>>,
    caller: Caller,
    UrlPath(tenant): UrlPath<TenantId>,
) -> Result<Json<Value>, ApiError> {
    caller.admin()?;
    let s = app
        .run(move |a| {
            a.usable(tenant)?;
            Ok(a.storage.open(tenant)?.stats()?)
        })
        .await?;
    Ok(Json(json!({
        "head": s.head,
        "main_bytes": s.main_bytes,
        "wal_bytes": s.wal_bytes,
        "wal_max_bytes": s.wal_max_bytes,
        "truncates": s.truncates,
        "truncate_max_ms": s.truncate_max.as_millis() as u64,
        "reset_failures": s.reset_failures,
        "items": s.items,
        "entities": s.entities,
        "late_wakes": app.engine.late_wakes(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackupRequest {
    /// Absolute path on the node; must not exist yet.
    to: PathBuf,
}

/// `POST /v1/admin/backup`.
pub(crate) async fn backup_route(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(req): Json<BackupRequest>,
) -> Created {
    caller.admin()?;
    let tenants = app.run(move |a| backup_into(a, &req.to)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "tenants": tenants }))))
}

fn backup_into(app: &App, to: &Path) -> Result<usize, ApiError> {
    let _tenants = wait_for(
        "tenant-set-write",
        || app.tenant_set.try_write(),
        || app.tenant_set.write(),
    );
    let copied = backup::copy(&app.data_dir, &app.storage, to)?;
    Ok(copied.finish(crate::write::acked_head(app)?)?)
}

impl From<BackupError> for ApiError {
    fn from(e: BackupError) -> Self {
        match e {
            // About the path in the request.
            BackupError::BadPath { .. }
            | BackupError::Exists(_)
            | BackupError::PartialExists(_)
            | BackupError::Destination { .. } => Self::bad_request(e.to_string()),
            BackupError::Store {
                source: source @ StoreError::Busy,
                ..
            } => source.into(),
            e => Self::internal(&Chain(&e)),
        }
    }
}

/// `musubi-syncd backup`: asks the running node for a backup into `to`.
pub async fn backup(c: &Config, to: &Path) -> Result<(), String> {
    let to = std::path::absolute(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut addr = c.listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    crate::install_tls_provider();
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/admin/backup"))
        .bearer_auth(&c.admin_key)
        .json(&json!({ "to": to }))
        .send()
        .await
        .map_err(|e| format!("node at {addr}: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("backup failed ({status}): {body}"));
    }
    println!("{body}");
    Ok(())
}

/// `musubi-syncd restore`: fills an empty data directory from a backup
/// ([`datadir::restore`]). Takes the data directory lock, so it fails while a
/// node runs there. The accept log and logs set aside by `discard_log` stay.
/// A log behind the backup or damaged beyond the crash model fails before
/// anything but the log is written; with `discard_log` it is set aside
/// instead. After a later failure or a crash the directory keeps
/// `restore-in-progress`, no node starts on it, and running `restore` again
/// deletes the partial restore (never the log) and finishes it. It refuses
/// instead when the log moved past the restore marker the flag records: a
/// node that ignores the flag ran there.
pub fn restore(c: &Config, from: &Path, discard_log: bool) -> Result<(), String> {
    let data = &c.data_dir;
    private_dir_all(data)
        .and_then(|()| set_mode(data, 0o700))
        .map_err(|e| format!("{}: {e}", data.display()))?;
    let _lock = lock_data_dir(data)?;
    let done = datadir::restore(
        data,
        &data.join("musubi.lock"),
        from,
        &c.accept_log_dir(),
        discard_log,
        Timestamp::now(),
    )
    .map_err(|e| {
        if data.join(datadir::RESTORE_IN_PROGRESS).exists() {
            format!(
                "{e}; {} holds a partial restore: rerun restore",
                data.display()
            )
        } else {
            e.to_string()
        }
    })?;
    if let Some(d) = &done.marker.discarded {
        println!(
            "the accept log was behind the backup or damaged; set aside as {}",
            d.display()
        );
    }
    println!(
        "restored control.db and {} tenants into {} (restore marker {})",
        done.tenants,
        data.display(),
        done.marker.r.0
    );
    let keys: usize = done.marker.lost.values().map(Vec::len).sum();
    if done.marker.keys_complete {
        println!(
            "changes accepted after the backup answer lost_in_restore, by id and by their {keys} \
             idempotency keys"
        );
    } else {
        println!(
            "changes accepted after the backup answer lost_in_restore by id; the accept log does \
             not reach back to the backup and has only {keys} of their idempotency keys: a retry \
             with another one is a new change"
        );
    }
    Ok(())
}

/// `musubi-syncd accept-outbox-loss`: a tenant refused for its lost
/// `outbox.db` goes on without its undelivered changes
/// ([`outbox_loss::accept_outbox_loss`]). Takes the data directory lock, so it
/// fails while a node runs there.
pub fn accept_outbox_loss(c: &Config, tenant: TenantId) -> Result<(), String> {
    let data = &c.data_dir;
    let err = |e: &dyn std::fmt::Display| e.to_string();
    let _lock = lock_data_dir(data)?;
    datadir::check_start(data, &c.accept_log_dir()).map_err(|e| err(&e))?;
    let control = SqliteControl::open(&data.join("control.db")).map_err(|e| err(&e))?;
    let done = outbox_loss::accept_outbox_loss(
        &control,
        &data.join("tenants"),
        &c.accept_log_dir(),
        tenant,
        Timestamp::now(),
    )
    .map_err(|e| err(&e))?;
    for p in &done.aside {
        println!(
            "what was left of the outbox was set aside as {}",
            p.display()
        );
    }
    println!(
        "tenant {tenant}: undelivered changes given up ({} placements were not synced, {} \
         idempotency keys now answer lost_in_restore); its {} collections are read again in full \
         after the start",
        done.placements, done.keys, done.collections
    );
    Ok(())
}
