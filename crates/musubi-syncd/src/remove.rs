//! `DELETE /v1/accounts/{id}`: disconnects one account of the tenant.
//!
//! The answer comes once the account is `removing` and its removal will
//! resume after a restart ([`musubi_engine::Engine::mark_removing`]); the
//! removal itself runs on in its own task ([`musubi_engine::Engine::removal`]),
//! and the account answers `404` once it is gone.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use musubi_model::control::{AccountState, Scope};
use musubi_model::{AccountId, Chain, ControlStore};
use serde_json::{Value, json};

use crate::{ApiError, App, Caller};

pub(crate) async fn remove_account(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<AccountId>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let tenant = caller.tenant(Scope::Admin)?;
    // The view first: a removal running on may delete the account any time
    // after it is marked.
    let mut view = app
        .run(move |a| {
            let rec = a
                .control
                .account(id)?
                .filter(|r| r.tenant == tenant)
                .ok_or_else(ApiError::not_found)?;
            crate::read::account_view(a, &rec)
        })
        .await?;
    let rec = app
        .engine
        .mark_removing(id)
        .await
        .map_err(|e| ApiError::internal(&Chain(&e)))?
        .ok_or_else(ApiError::not_found)?;
    view["state"] = json!(AccountState::Removing);
    let engine = app.engine.clone();
    tokio::spawn(async move {
        if let Err(e) = engine.removal(&rec).await {
            tracing::warn!(account = %rec.id, error = %Chain(&e), "account removal stopped; its job resumes it");
        }
    });
    Ok((StatusCode::ACCEPTED, Json(view)))
}
