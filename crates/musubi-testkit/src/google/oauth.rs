//! The OAuth endpoints of the fake Google.

use std::collections::BTreeMap;

use axum::extract::{Form, Query, State as AxState};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::answer::{St, oauth_error, ok, req_line};
use super::faults::Endpoint;
use super::scopes::Grant;
use super::{AuthCode, Inner};

/// The user's browser at the consent screen: consent is granted at once and
/// the browser is sent back to `redirect_uri` with a one-time code.
pub(super) async fn authorize(
    AxState(g): St,
    uri: Uri,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut s = g.lock();
    s.requests.push(req_line("GET", &uri));
    let get = |k: &str| q.get(k).map(String::as_str).unwrap_or("");
    if get("response_type") != "code"
        || get("client_id").is_empty()
        || get("redirect_uri").is_empty()
        || get("scope").trim().is_empty()
        || get("code_challenge_method") != "S256"
        || get("code_challenge").is_empty()
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Missing or invalid parameter",
        );
    }
    s.issued += 1;
    let code = format!("4/fake-code-{}", s.issued);
    s.codes.insert(
        code.clone(),
        AuthCode {
            client_id: get("client_id").into(),
            redirect_uri: get("redirect_uri").into(),
            challenge: get("code_challenge").into(),
            scopes: get("scope").split_whitespace().map(str::to_owned).collect(),
            incremental: get("include_granted_scopes") == "true",
        },
    );
    let mut to = format!("{}?code={}", get("redirect_uri"), pct(&code));
    if let Some(state) = q.get("state") {
        to += &format!("&state={}", pct(state));
    }
    (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn pct(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub(super) async fn token(
    AxState(g): St,
    uri: Uri,
    h: HeaderMap,
    Form(f): Form<BTreeMap<String, String>>,
) -> Response {
    if let Err(r) = g.enter(Endpoint::Token, req_line("POST", &uri), &h).await {
        return r;
    }
    let oauth_error = |error: &str, description: &str| {
        self::oauth_error(StatusCode::BAD_REQUEST, error, description)
    };
    match f.get("grant_type").map(String::as_str) {
        Some("refresh_token") => {}
        Some("authorization_code") => return redeem(&g, &f),
        other => {
            return oauth_error(
                "unsupported_grant_type",
                &format!("Invalid grant_type: {}", other.unwrap_or("")),
            );
        }
    }
    let Some(refresh) = f.get("refresh_token") else {
        return oauth_error(
            "invalid_request",
            "Missing required parameter: refresh_token",
        );
    };
    let mut s = g.lock();
    let Some(grant) = s.refresh_tokens.get(refresh).cloned() else {
        return oauth_error("invalid_grant", "Token has been expired or revoked.");
    };
    let access = s.issue_access(grant.clone());
    let mut body = json!({
        "access_token": access,
        "expires_in": 3599,
        "scope": grant.to_string(),
        "token_type": "Bearer",
    });
    if g.config.rotate_refresh_tokens {
        s.refresh_tokens.remove(refresh);
        let next = format!("1//fake-refresh-{}", s.issued);
        s.refresh_tokens.insert(next.clone(), grant);
        body["refresh_token"] = json!(next);
    }
    ok(body)
}

/// `grant_type=authorization_code` with PKCE (RFC 7636, `S256` only).
fn redeem(g: &Inner, f: &BTreeMap<String, String>) -> Response {
    let bad =
        |error: &str, description: &str| oauth_error(StatusCode::BAD_REQUEST, error, description);
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
    let mut s = g.lock();
    // A code is spent by its first redemption, successful or not.
    let Some(code) = s.codes.remove(get("code")) else {
        return bad("invalid_grant", "Malformed auth code.");
    };
    if code.client_id != get("client_id") {
        return bad("invalid_client", "The OAuth client was not found.");
    }
    if code.redirect_uri != get("redirect_uri") {
        return bad("redirect_uri_mismatch", "Bad Request");
    }
    let verifier = get("code_verifier");
    if verifier.is_empty() {
        return bad("invalid_grant", "Missing code verifier.");
    }
    if b64(&Sha256::digest(verifier.as_bytes())) != code.challenge {
        return bad("invalid_grant", "Invalid code verifier.");
    }
    let refresh = s.refresh_tokens.keys().next().cloned().unwrap_or_default();
    let before = s.refresh_tokens.get(&refresh);
    let grant = Grant::consent(code.scopes, before.filter(|_| code.incremental));
    if let Some(g) = s.refresh_tokens.get_mut(&refresh) {
        *g = grant.clone();
    }
    let access = s.issue_access(grant.clone());
    let now = Timestamp::now().as_second();
    let claims = json!({
        "iss": "https://accounts.google.com",
        "aud": code.client_id,
        "sub": g.config.subject,
        "iat": now,
        "exp": now + 3600,
    });
    // Unsigned stand-in: a client may skip the signature check on an id_token it
    // got straight from the token endpoint over TLS (OpenID Connect Core 3.1.3.7).
    let id_token = format!(
        "{}.{}.{}",
        b64(br#"{"alg":"RS256","kid":"fake","typ":"JWT"}"#),
        b64(claims.to_string().as_bytes()),
        b64(b"fake-signature"),
    );
    ok(json!({
        "access_token": access,
        "expires_in": 3599,
        "refresh_token": refresh,
        "scope": grant.to_string(),
        "token_type": "Bearer",
        "id_token": id_token,
    }))
}

pub(super) fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}
