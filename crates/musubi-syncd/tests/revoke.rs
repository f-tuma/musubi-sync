//! `DELETE /v1/accounts/{id}?revoke=true`: the Google grant is revoked
//! beside the removal, never in its way, and only when no other account of
//! the node holds the same grant.

mod common;

use std::time::Duration;

use common::{Node, until, within};
use musubi_model::AccountId;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const PATIENCE: Duration = Duration::from_secs(30);

/// A revocation endpoint that reports each request body and answers with
/// `status`, or never once `status` is `None`.
async fn revoker(status: Option<u16>) -> (String, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = axum::Router::new().route(
        "/revoke",
        axum::routing::post(move |body: String| {
            let tx = tx.clone();
            async move {
                tx.send(body).expect("test listens");
                match status {
                    Some(s) => axum::http::StatusCode::from_u16(s).expect("status"),
                    None => std::future::pending().await,
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/revoke", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, rx)
}

async fn node(revoke_url: &str) -> Node {
    let url = revoke_url.to_owned();
    Node::start_with(move |c| {
        c["google"]["revoke_url"] = json!(url);
        c["dav"] = json!({ "allow_private": true });
    })
    .await
}

/// Connects the fake's Google user in a new tenant; returns its admin key
/// and the account.
async fn google_account(n: &Node) -> (String, AccountId) {
    let (admin, _) = n.key(n.tenant().await, "admin").await;
    let (s, v) = n
        .call(
            "POST",
            "/v1/accounts",
            Some(&admin),
            Some(json!({ "provider": "google" })),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    let consent = n
        .http
        .get(v["authorization_url"].as_str().expect("url"))
        .send()
        .await
        .expect("consent");
    let callback = consent.headers()["location"].to_str().expect("ascii");
    let (s, v) = n.call("GET", callback, None, None).await;
    assert_eq!(s, 200, "{v}");
    let id = v["account"].as_str().expect("account").parse().expect("id");
    (admin, id)
}

async fn remove(n: &Node, admin: &str, id: AccountId, query: &str) -> (u16, Value) {
    n.call(
        "DELETE",
        &format!("/v1/accounts/{id}{query}"),
        Some(admin),
        None,
    )
    .await
}

async fn gone(n: &Node, admin: &str, id: AccountId) {
    until("the removal", async || {
        (n.get(&format!("/v1/accounts/{id}"), admin).await.0 == 404).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoke_sends_the_refresh_token_once_and_the_account_goes() {
    let (url, mut asked) = revoker(Some(200)).await;
    let n = node(&url).await;
    let (admin, id) = google_account(&n).await;
    let (s, v) = remove(&n, &admin, id, "?revoke=true").await;
    assert_eq!((s, &v["state"]), (202, &json!("removing")), "{v}");
    let body = within(PATIENCE, "the revocation", asked.recv()).await;
    assert_eq!(body.as_deref(), Some("token=1%2F%2Ffake-refresh-token"));
    gone(&n, &admin, id).await;
    assert!(asked.try_recv().is_err(), "revoked once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_that_hangs_or_fails_does_not_hold_up_the_removal() {
    for status in [None, Some(503)] {
        let (url, mut asked) = revoker(status).await;
        let n = node(&url).await;
        let (admin, id) = google_account(&n).await;
        let (s, v) = remove(&n, &admin, id, "?revoke=true").await;
        assert_eq!(s, 202, "{status:?}: {v}");
        within(PATIENCE, "the revocation", asked.recv()).await;
        gone(&n, &admin, id).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_revoke_the_grant_is_left_alone() {
    let (url, mut asked) = revoker(Some(200)).await;
    let n = node(&url).await;
    let (admin, id) = google_account(&n).await;
    let (s, v) = remove(&n, &admin, id, "").await;
    assert_eq!(s, 202, "{v}");
    gone(&n, &admin, id).await;
    let (s, v) = remove(&n, &admin, id, "?revoke=false").await;
    assert_eq!(s, 404, "{v}");
    assert!(asked.try_recv().is_err(), "nothing revoked");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_another_account_of_the_node_holds_is_not_revoked() {
    let (url, mut asked) = revoker(Some(200)).await;
    let n = node(&url).await;
    // The same Google user, connected by two tenants of the node.
    let (admin, id) = google_account(&n).await;
    let (other_admin, other) = google_account(&n).await;
    let (s, v) = remove(&n, &admin, id, "?revoke=true").await;
    assert_eq!((s, &v["error"]), (409, &json!("grant_shared")), "{v}");
    let (s, v) = n.get(&format!("/v1/accounts/{id}"), &admin).await;
    assert_eq!((s, &v["state"]), (200, &json!("connecting")), "{v}");

    // Without revoke it goes; then the other holds the grant alone.
    assert_eq!(remove(&n, &admin, id, "").await.0, 202);
    gone(&n, &admin, id).await;
    assert_eq!(remove(&n, &other_admin, other, "?revoke=true").await.0, 202);
    within(PATIENCE, "the revocation", asked.recv()).await;
    gone(&n, &other_admin, other).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoke_is_refused_for_a_dav_account() {
    let (url, mut asked) = revoker(Some(200)).await;
    let n = node(&url).await;
    let dav = musubi_testkit::dav::FakeDav::start(Default::default())
        .await
        .expect("fake dav");
    let (admin, _) = n.key(n.tenant().await, "admin").await;
    let (s, v) = n
        .call(
            "POST",
            "/v1/accounts/dav",
            Some(&admin),
            Some(json!({
                "profile": "generic", "server_url": dav.server_url(),
                "username": "alice", "password": "secret",
            })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let id: AccountId = v["id"].as_str().expect("id").parse().expect("account id");
    let (s, v) = remove(&n, &admin, id, "?revoke=true").await;
    assert_eq!((s, &v["error"]), (400, &json!("bad_request")), "{v}");
    let (s, v) = n.get(&format!("/v1/accounts/{id}"), &admin).await;
    assert_eq!((s, &v["state"]), (200, &json!("connecting")), "{v}");
    assert!(asked.try_recv().is_err(), "nothing revoked");
}
