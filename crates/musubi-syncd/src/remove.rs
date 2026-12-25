//! `DELETE /v1/accounts/{id}`: disconnects one account of the tenant.
//!
//! The answer comes once the account is `removing` and its removal will
//! resume after a restart ([`musubi_engine::Engine::mark_removing`]); the
//! removal itself runs on in its own task ([`musubi_engine::Engine::removal`]),
//! and the account answers `404` once it is gone.
//!
//! `?revoke=true` also revokes a Google account's grant at Google. The grant
//! belongs to the person and the OAuth client, so it ends the access of every
//! holder of that client: it is refused while another account of the node
//! has the same Google subject. The revocation runs beside the removal,
//! once, and its failure is only logged.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use musubi_model::control::AccountTokens;
use musubi_model::control::{AccountRecord, AccountState, Scope};
use musubi_model::{AccountId, Chain, ControlStore};
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, App, Caller};

pub(crate) async fn remove_account(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<AccountId>,
    Query(q): Query<RemoveParams>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let tenant = caller.tenant(Scope::Admin)?;
    // The view and the tokens first: a removal running on may delete the
    // account any time after it is marked.
    let (mut view, revoke) = app
        .run(move |a| {
            let rec = a
                .control
                .account(id)?
                .filter(|r| r.tenant == tenant)
                .ok_or_else(ApiError::not_found)?;
            let revoke = if q.revoke { grant(a, &rec)? } else { None };
            Ok((crate::read::account_view(a, &rec)?, revoke))
        })
        .await?;
    let rec = app
        .engine
        .mark_removing(id)
        .await
        .map_err(|e| ApiError::internal(&Chain(&e)))?
        .ok_or_else(ApiError::not_found)?;
    view["state"] = json!(AccountState::Removing);
    if let Some(tokens) = revoke {
        tokio::spawn(revoke_grant(app.clone(), id, tokens));
    }
    let engine = app.engine.clone();
    tokio::spawn(async move {
        if let Err(e) = engine.removal(&rec).await {
            tracing::warn!(account = %rec.id, error = %Chain(&e), "account removal stopped; its job resumes it");
        }
    });
    Ok((StatusCode::ACCEPTED, Json(view)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveParams {
    /// Revoke the account's Google grant too.
    #[serde(default)]
    revoke: bool,
}

/// The tokens of `rec` to revoke: refused for an account that is not
/// Google's and while another account of the node has the same subject.
/// `None` once the removal has deleted them.
fn grant(a: &App, rec: &AccountRecord) -> Result<Option<AccountTokens>, ApiError> {
    if rec.provider.0 != "google" {
        return Err(ApiError::bad_request(
            "revoke applies to Google accounts only",
        ));
    }
    let shared = a
        .control
        .accounts_by_subject(&rec.provider, &rec.subject)?
        .iter()
        .any(|o| o.id != rec.id);
    if shared {
        return Err(ApiError::grant_shared());
    }
    a.control
        .read_tokens(rec.id)?
        .map(|s| a.sealer.open(rec.tenant, rec.id, &s))
        .transpose()
        .map_err(ApiError::from)
}

/// Revokes the refresh token, which ends the whole grant (RFC 7009). Best
/// effort: the account is removed whatever Google answers.
async fn revoke_grant(app: Arc<App>, id: AccountId, tokens: AccountTokens) {
    let sent = app
        .http
        .post(app.oauth.revoke_url.clone())
        .form(&[("token", tokens.refresh.expose_secret())])
        .timeout(REVOKE_TIMEOUT)
        .send()
        .await;
    match sent.map(|r| r.status()) {
        Ok(s) if s.is_success() => tracing::info!(account = %id, "google grant revoked"),
        Ok(s) => tracing::warn!(account = %id, status = %s, "google grant not revoked"),
        Err(e) => tracing::warn!(account = %id, error = %Chain(&e), "google grant not revoked"),
    }
}

/// How long a revocation may take.
const REVOKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
