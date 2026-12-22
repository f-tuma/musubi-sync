//! Instance administration: tenants, API keys, storage statistics, and the
//! `backup` (running node) / `restore` (stopped node) operations.
//!
//! A backup directory holds `control.db` (`VACUUM INTO`, a consistent online
//! copy) and `tenants/<id>/main.db` (each through [`Storage::backup`]).
//! `control.db` is copied first, so a tenant created during the backup is at
//! worst an orphan directory without keys, never a key without data. After
//! the tenants the copy gets `meta.backup_log_head`, and `restore` writes the
//! restore marker from it (docs/plan/phase3.md 3.5).
//!
//! Backups, restored data and the data directory hold secrets: directories
//! are created `0700`, copied database files set to `0600`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use jiff::Timestamp;
use musubi_model::control::{ApiKeyHash, ApiKeyRecord, Scope};
use musubi_model::{ControlStore, Storage, StoreError, TenantId, TenantStore};
use musubi_store_sqlite::datadir::{
    self, private_dir, private_dir_all, private_new_file, set_mode, tenant_dirs,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::Config;
use crate::crypto::{random, random_token, sha256};
use crate::read::hex;
use crate::{ApiError, App, Caller, lock_data_dir};

type Created = Result<(StatusCode, Json<Value>), ApiError>;

/// `POST /v1/admin/tenants`.
pub(crate) async fn create_tenant(State(app): State<Arc<App>>, caller: Caller) -> Created {
    caller.admin()?;
    let id = TenantId::from_bytes(random());
    app.run(move |a| {
        a.control.insert_tenant(id)?;
        if let Err(e) = a.storage.create_tenant(id) {
            let _ = a.control.delete_tenant(id);
            return Err(e.into());
        }
        Ok(())
    })
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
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
    let accounts = app.run(move |a| Ok(a.control.accounts(id)?)).await?;
    for acc in accounts {
        app.engine
            .remove_account(acc.id)
            .await
            .map_err(|e| ApiError::internal(&e))?;
    }
    app.run(move |a| {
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
    let key = format!("mk_{}", random_token());
    let hash = sha256(key.as_bytes());
    app.run(move |a| {
        // The control schema has no foreign keys: check the tenant here.
        a.storage.open(tenant)?;
        Ok(a.control.insert_api_key(&ApiKeyRecord {
            hash: ApiKeyHash(hash),
            tenant,
            scope: req.scope,
            created: Timestamp::now(),
            revoked: None,
        })?)
    })
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "key": key, "id": hex(&hash), "scope": req.scope })),
    ))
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

/// `GET /v1/admin/tenants/{id}/stats`.
pub(crate) async fn stats(
    State(app): State<Arc<App>>,
    caller: Caller,
    UrlPath(tenant): UrlPath<TenantId>,
) -> Result<Json<Value>, ApiError> {
    caller.admin()?;
    let s = app
        .run(move |a| Ok(a.storage.open(tenant)?.stats()?))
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
    if !req.to.is_absolute() {
        return Err(ApiError::bad_request("to must be an absolute path"));
    }
    let tenants = app.run(move |a| backup_into(a, &req.to)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "tenants": tenants }))))
}

fn backup_into(app: &App, to: &Path) -> Result<usize, ApiError> {
    let io = |e: std::io::Error| ApiError::bad_request(format!("{}: {e}", to.display()));
    // `create_dir` (not `_all`) refuses an existing destination.
    if let Some(parent) = to.parent() {
        private_dir_all(parent).map_err(io)?;
    }
    private_dir(to).map_err(io)?;
    private_dir(&to.join("tenants")).map_err(io)?;

    let conn = rusqlite::Connection::open(app.data_dir.join("control.db"))
        .map_err(|e| ApiError::internal(&e))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| ApiError::internal(&e))?;
    let dest = to.join("control.db");
    let dest = dest
        .to_str()
        .ok_or_else(|| ApiError::bad_request("to must be valid UTF-8"))?;
    // Created private and empty first: `VACUUM INTO` fills an empty file.
    private_new_file(Path::new(dest)).map_err(io)?;
    conn.execute("VACUUM INTO ?1", [dest])
        .map_err(|e| ApiError::internal(&e))?;
    // `control.db` copied, the tenants not yet.
    #[cfg(feature = "crash-points")]
    musubi_store_sqlite::crash::point("backup", true);

    let mut n = 0;
    for t in tenant_dirs(&app.data_dir.join("tenants")).map_err(|e| ApiError::internal(&e))? {
        let out = to.join("tenants").join(t.to_string());
        private_dir(&out).map_err(io)?;
        match app.storage.backup(t, &out) {
            // The store creates its files `0600`.
            Ok(_) => n += 1,
            // Deleted meanwhile.
            Err(StoreError::NotFound) => fs::remove_dir(&out).map_err(io)?,
            Err(e) => return Err(e.into()),
        }
    }
    // Read after the tenants, so every outbox copied has `meta.applied` at or below it.
    let backup_log_head =
        i64::try_from(crate::write::acked_head(app)?).map_err(|e| ApiError::internal(&e))?;
    rusqlite::Connection::open(dest)
        .and_then(|c| {
            c.execute(
                "INSERT INTO meta VALUES ('backup_log_head', ?1) ON CONFLICT(k) DO UPDATE SET v = ?1",
                [backup_log_head],
            )
        })
        .map_err(|e| ApiError::internal(&e))?;
    Ok(n)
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
    Ok(())
}
