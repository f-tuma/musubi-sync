//! The whole binary with a tenant whose `outbox.db` is gone, its `-wal` left:
//! the tenant is refused by name and not synced, the other one is served, the
//! backup fails, and `accept-outbox-loss` brings the tenant back to the
//! provider's state.

mod common;

use std::process::{Command, Output};
use std::time::Duration;

use common::whole::{BIN, World, check_store};
use jiff::Timestamp;
use musubi_model::TenantId;
use musubi_testkit::google;
use musubi_testkit::harness::ADMIN_KEY;
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(20);

async fn call(w: &World, method: &str, path: &str, key: &str, body: Option<Value>) -> (u16, Value) {
    w.api
        .call(method, path, Some(key), body)
        .await
        .expect("call")
}

/// `POST /v1/mutations` of a new event titled `title`, which is its key too.
async fn create(w: &World, col: &Value, title: &str, query: &str) -> (u16, Value) {
    let body = json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": { "uid": format!("{title}@musubi.test"), "title": title,
                   "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H" },
    });
    let r = w
        .api
        .http
        .post(format!("{}/v1/mutations{query}", w.api.base))
        .bearer_auth(&w.admin)
        .header("Idempotency-Key", title)
        .json(&body)
        .send()
        .await
        .expect("mutation");
    (r.status().as_u16(), r.json().await.expect("a JSON answer"))
}

/// `accept-outbox-loss` for the world's tenant.
fn accept_loss(w: &World) -> Output {
    let mut c = Command::new(BIN);
    c.args(["accept-outbox-loss", "--tenant", &w.tenant, "--config"])
        .arg(&w.config);
    tokio::task::block_in_place(|| c.output()).expect("run musubi-syncd")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_without_its_outbox_is_refused_alone_and_recovers_by_command() {
    let mut w = World::start(google::Config::default(), &[]).await;
    w.converge(LONG, |w| !w.fake.channels().is_empty() && w.channels_open())
        .await;
    let other = w.api.tenant().await;
    let other_key = w.api.key(&other, "read").await;
    let (s, v) = call(&w, "GET", "/v1/collections", &w.read, None).await;
    assert_eq!(s, 200, "{v}");
    let col = v["collections"]
        .as_array()
        .expect("collections")
        .iter()
        .find(|c| c["remote"]["kind"] == "event")
        .expect("an event collection")["id"]
        .clone();
    let (s, v) = create(&w, &col, "delivered", "?wait=all&timeout_ms=20000").await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let (s, v) = call(
        &w,
        "POST",
        "/v1/tokens",
        &w.admin,
        Some(json!({ "scope": "read" })),
    )
    .await;
    assert!(s == 200 || s == 201, "{v}");
    let token = v["token"].as_str().expect("token").to_owned();
    // Accepted and shown by the node, never sent.
    w.fake.hold();
    let (s, lost) = create(&w, &col, "lost", "").await;
    assert_eq!(s, 202, "{lost}");
    let lost_path = format!("/v1/entities/{}", lost["entity"].as_str().expect("entity"));
    // In `main.db` too, not only in the accept log: the answer waits for the
    // projection. An event killed before it has no tombstone later.
    let at = lost["position"].as_str().expect("position");
    let projected = format!("/v1/changes?since=0&position={at}");
    let (s, v) = call(&w, "GET", &projected, &w.read, None).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = call(&w, "GET", &lost_path, &w.read, None).await;
    assert_eq!(s, 200, "{v}");

    w.kill();
    w.fake.drop_held().await;
    let dir = w.data().join("tenants").join(&w.tenant);
    // What the killed node left beside it stays: it does not hide the loss.
    std::fs::remove_file(dir.join("outbox.db")).expect("outbox.db");
    let wal = std::fs::read(dir.join("outbox.db-wal")).expect("a WAL");
    w.serve(&[]);

    let tenant = format!("/v1/admin/tenants/{}", w.tenant);
    let (keys, stats) = (format!("{tenant}/keys"), format!("{tenant}/stats"));
    let scope = json!({ "scope": "read" });
    for (method, path, key, body) in [
        ("GET", "/v1/collections", w.read.as_str(), None),
        ("GET", "/v1/collections", &token, None),
        ("GET", "/v1/changes?since=0", &w.admin, None),
        ("POST", "/v1/tokens", &w.admin, Some(scope.clone())),
        ("POST", &keys, ADMIN_KEY, Some(scope.clone())),
        ("GET", &stats, ADMIN_KEY, None),
        ("DELETE", &tenant, ADMIN_KEY, None),
    ] {
        let (s, v) = call(&w, method, path, key, body).await;
        assert_eq!((s, &v["error"]), (500, &json!("tenant_damaged")), "{path}");
        let why = v["message"].as_str().expect("message");
        assert!(why.contains("outbox.db is missing"), "{path}: {why}");
    }
    let (s, v) = create(&w, &col, "refused", "").await;
    assert_eq!((s, &v["error"]), (500, &json!("tenant_damaged")), "{v}");
    let (s, v) = call(&w, "GET", "/v1/collections", &other_key, None).await;
    assert_eq!(s, 200, "the other tenant is served: {v}");

    // The start's catch-up jobs ran, and none of them reached the provider.
    let failed = w.node().wait_line("job failed; retrying", LONG);
    assert!(failed.expect("a job").contains("outbox.db is missing"));
    assert_eq!(w.since_start(), Vec::<String>::new());
    let to = w.dir.path().join("backup");
    let (s, v) = call(
        &w,
        "POST",
        "/v1/admin/backup",
        ADMIN_KEY,
        Some(json!({ "to": to })),
    )
    .await;
    assert!(s >= 500, "{v}");
    assert!(!to.exists() && !dir.join("outbox.db").exists());
    let log = w.node().tail(usize::MAX);
    let refusals = log.lines().filter(|l| l.contains("tenant not opened"));
    assert_eq!(refusals.count(), 1, "one error for the tenant:\n{log}");

    let out = accept_loss(&w);
    assert!(!out.status.success(), "the node runs");
    w.kill();
    let out = accept_loss(&w);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let kept = std::fs::read_dir(&dir).expect("tenant").any(|e| {
        let p = e.expect("entry").path();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with("outbox.db.lost-") && std::fs::read(&p).is_ok_and(|b| b == wal)
    });
    assert!(kept, "the WAL left behind is kept aside");
    let out = accept_loss(&w);
    assert!(!out.status.success(), "nothing is lost any more");
    let tenant: TenantId = w.tenant.parse().expect("tenant id");
    let (jobs, waiting): (i64, i64) = w
        .control_db()
        .query_row(
            "SELECT count(*), count(*) FILTER (WHERE due > ?2 OR attempts > 0)
             FROM jobs WHERE tenant = ?1",
            (tenant.to_bytes(), Timestamp::now().as_microsecond()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("jobs");
    assert!(jobs > 0 && waiting == 0, "{:?}", w.jobs());

    w.serve(&[]);
    w.converge(LONG, |_| true).await;
    let gone = async || call(&w, "GET", &lost_path, &w.read, None).await.1["tombstone"] == true;
    let deadline = std::time::Instant::now() + LONG;
    while !gone().await {
        assert!(
            std::time::Instant::now() < deadline,
            "the change that was never sent is still shown"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (s, v) = create(&w, &col, "lost", "").await;
    assert_eq!((s, &v["error"]), (410, &json!("lost_in_restore")), "{v}");
    let (s, v) = create(&w, &col, "next", "?wait=all&timeout_ms=20000").await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    w.converge(LONG, |_| true).await;
    check_store(&w);
}
