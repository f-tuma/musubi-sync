//! Whether the node is ready: `GET /v1/health`, and `musubi-syncd health`,
//! which asks it for a container's health check.
//!
//! An [`App`] exists only with its stores open and its accept log recovered.
//! So the node is ready when its workers were started, none of them has ended,
//! the accept log still takes records, and the last writes of its databases
//! did not fail. The answer comes from memory: a flood of requests, which need
//! no credential, costs no store call, and a long one never makes a working
//! node look dead. So a full disk shows once a write of the node met it, and
//! goes with the next good one.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use musubi_engine::{Running, Watch};
use serde_json::{Value, json};

use crate::admin::{local_node, sent};
use crate::codes::Code;
use crate::config::Config;
use crate::{ApiError, App};

/// How long `musubi-syncd health` waits for the answer.
const ANSWER: Duration = Duration::from_secs(4);

/// The workers a serving node cannot do without.
pub(crate) struct Workers {
    scheduler: Watch,
    delivery: Watch,
}

impl App {
    /// Tells the health check which workers serve this node; until then it is
    /// not ready. Only the first call counts.
    pub fn serving(&self, scheduler: &Running, delivery: &Running) {
        let _ = self.workers.set(Workers {
            scheduler: scheduler.watch(),
            delivery: delivery.watch(),
        });
    }

    /// Why the node is not ready.
    fn unready(&self) -> Option<&'static str> {
        let Some(w) = self.workers.get() else {
            return Some("the workers are not started");
        };
        if !w.scheduler.alive() {
            return Some("the scheduler ended");
        }
        if !w.delivery.alive() {
            return Some("the delivery worker ended");
        }
        // The reasons are in the node's log: they can name paths.
        if self.acceptor.failure().is_some() {
            return Some("the accept log stopped; restart the node");
        }
        if self.control.writes_fail() {
            return Some("writes to the control database fail");
        }
        if self.storage.writes_fail() {
            return Some("writes to the tenants' data fail");
        }
        None
    }
}

/// `GET /v1/health`, without a credential.
pub(crate) async fn health(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
    match app.unready() {
        None => Ok(Json(json!({ "status": "ready" }))),
        Some(why) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Code::ServiceUnavailable,
            why,
        )),
    }
}

/// `musubi-syncd health`: an error unless the node that listens at `c.listen`
/// says it is ready.
pub async fn check(c: &Config) -> Result<(), String> {
    let (http, base) = local_node(c)?;
    let body = sent(http.get(format!("{base}/v1/health")).timeout(ANSWER), &base).await?;
    println!("{body}");
    Ok(())
}
