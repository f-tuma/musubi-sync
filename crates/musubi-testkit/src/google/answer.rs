//! Parameters, tokens and error bodies of the fake Google APIs.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Query, State as AxState};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Inner;
use super::faults::Fault;

/// Google's JSON error shape.
pub(super) fn error(status: StatusCode, domain: &str, reason: &str, message: &str) -> Response {
    let body = json!({ "error": {
        "errors": [{ "domain": domain, "reason": reason, "message": message }],
        "code": status.as_u16(),
        "message": message,
    }});
    (status, axum::Json(body)).into_response()
}

/// The newer `google.rpc.Status` error shape of a fault with `rpc_status`,
/// plus Tasks' `errors[]` when it has `legacy`.
pub(super) fn rpc_error(f: &Fault) -> Response {
    let status = StatusCode::from_u16(f.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = json!({ "error": {
        "code": f.status,
        "message": f.message,
        "status": f.rpc_status,
        "details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": f.reason,
            "domain": f.domain,
        }],
    }});
    if let Some((domain, reason)) = f.legacy {
        body["error"]["errors"] =
            json!([{ "domain": domain, "reason": reason, "message": f.message }]);
    }
    (status, axum::Json(body)).into_response()
}

/// The OAuth 2.0 error shape (RFC 6749 section 5.2) of the token endpoint.
pub(super) fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    let body = json!({ "error": error, "error_description": description });
    (status, axum::Json(body)).into_response()
}

/// Unknown paths and wrong methods: logged, then Google's JSON `404 notFound`.
pub(super) async fn fallback(AxState(g): St, method: axum::http::Method, uri: Uri) -> Response {
    g.lock().requests.push(req_line(method.as_str(), &uri));
    not_found()
}

pub(super) fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "global", "badRequest", message)
}

/// Live Google's answer to a page token it does not accept (K8).
pub(super) fn invalid_page_token() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "global",
        "invalid",
        "Invalid page token value",
    )
}

pub(super) fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "global", "notFound", "Not Found")
}

pub(super) fn ok(v: Value) -> Response {
    axum::Json(v).into_response()
}

pub(super) type Params = Query<Vec<(String, String)>>;
pub(super) type St = AxState<Arc<Inner>>;

/// Query parameters as a map; repeated or unsupported parameters are a `400`
/// so a client cannot silently rely on behaviour the fake does not model.
pub(super) fn params(
    q: Vec<(String, String)>,
    supported: &[&str],
) -> Result<BTreeMap<String, String>, Response> {
    const IGNORED: &[&str] = &["alt", "prettyPrint", "fields", "quotaUser", "timeZone"];
    let mut out = BTreeMap::new();
    for (k, v) in q {
        if IGNORED.contains(&k.as_str()) {
            continue;
        }
        if !supported.contains(&k.as_str()) {
            return Err(bad_request(&format!(
                "parameter {k} is not supported by the fake"
            )));
        }
        if out.insert(k.clone(), v).is_some() {
            return Err(bad_request(&format!("repeated parameter {k}")));
        }
    }
    Ok(out)
}

pub(super) fn max_results(
    p: &BTreeMap<String, String>,
    default: u32,
    cap: u32,
) -> Result<usize, Response> {
    let n = match p.get("maxResults") {
        None => default,
        Some(v) => v
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| bad_request("Invalid maxResults"))?,
    };
    Ok(n.min(cap) as usize)
}

pub(super) fn flag(p: &BTreeMap<String, String>, k: &str) -> Result<bool, Response> {
    match p.get(k).map(String::as_str) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => Err(bad_request(&format!("Invalid {k}"))),
    }
}

/// Opaque token: hex of the JSON of `T`.
pub(super) fn encode<T: Serialize>(t: &T) -> String {
    let bytes = serde_json::to_vec(t).expect("serializable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn decode<T: for<'de> Deserialize<'de>>(s: &str) -> Option<T> {
    let bytes = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) fn req_line(method: &str, uri: &Uri) -> String {
    format!(
        "{method} {}",
        uri.path_and_query().map_or("", |p| p.as_str())
    )
}
