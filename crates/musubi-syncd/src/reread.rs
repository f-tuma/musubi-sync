//! `POST /v1/reread`: a full read of one account's collections or of one
//! collection ([`musubi_engine::Engine::reread`]).

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use musubi_model::control::Scope;
use musubi_model::{AccountId, Chain, CollectionId, ControlStore, Storage, TenantStore};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, App, Caller};

/// Exactly one of the two.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RereadRequest {
    account: Option<AccountId>,
    collection: Option<CollectionId>,
}

pub(crate) async fn reread(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(req): Json<RereadRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let tenant = caller.tenant(Scope::Admin)?;
    let cols: Vec<CollectionId> = app
        .run(move |a| {
            let cols = a.storage.open(tenant)?.collections()?;
            let cols = cols.into_iter().filter(|c| !c.gone);
            let ids: Vec<CollectionId> = match (req.account, req.collection) {
                (Some(account), None) => {
                    a.control
                        .account(account)?
                        .filter(|r| r.tenant == tenant)
                        .ok_or_else(ApiError::not_found)?;
                    cols.filter(|c| c.account == account)
                        .map(|c| c.id)
                        .collect()
                }
                (None, Some(id)) => {
                    let c = cols.into_iter().find(|c| c.id == id);
                    vec![c.ok_or_else(ApiError::not_found)?.id]
                }
                _ => {
                    return Err(ApiError::bad_request(
                        "give exactly one of account and collection",
                    ));
                }
            };
            Ok(ids)
        })
        .await?;
    app.engine
        .reread(tenant, &cols)
        .await
        .map_err(|e| ApiError::internal(&Chain(&e)))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "collections": cols }))))
}
