//! The health check: `GET /v1/health` and `musubi-syncd health`.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::whole::{BIN, World};
use common::{ADMIN_KEY, Node};
use musubi_testkit::google::FakeGoogle;
use musubi_testkit::harness::{self, Api, Daemon, free_addr};
use rusqlite::Connection;
use serde_json::{Value, json};

async fn health(http: &reqwest::Client, base: &str) -> (u16, Value) {
    let r = http.get(format!("{base}/v1/health")).send().await;
    let r = r.expect("send");
    (r.status().as_u16(), r.json().await.expect("json"))
}

/// The stores are open in every step; the workers decide.
#[tokio::test(flavor = "multi_thread")]
async fn ready_only_while_the_workers_run() {
    let n = Node::start().await;
    let refused = |why: &str| {
        let body = json!({ "error": "service_unavailable", "message": why });
        (503, body)
    };
    let before = health(&n.http, &n.base).await;
    assert_eq!(before, refused("the workers are not started"));

    let scheduler = n.app.engine().start();
    let delivery = n.app.engine().start_delivery();
    n.app.serving(&scheduler, &delivery);
    let ready = health(&n.http, &n.base).await;
    assert_eq!(ready, (200, json!({ "status": "ready" })));

    drop(delivery);
    common::until("the delivery worker to end", async || {
        (health(&n.http, &n.base).await == refused("the delivery worker ended")).then_some(())
    })
    .await;
    drop(scheduler);
    common::until("the scheduler to end", async || {
        (health(&n.http, &n.base).await == refused("the scheduler ended")).then_some(())
    })
    .await;
}

/// Nothing else writes here: the workers do nothing without a job.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_control_database_shows_until_the_next_good_write() {
    let n = Node::start().await;
    let (scheduler, delivery) = (n.app.engine().start(), n.app.engine().start_delivery());
    n.app.serving(&scheduler, &delivery);
    let tenant = || async {
        let r = n.http.post(format!("{}/v1/admin/tenants", n.base));
        let r = r.bearer_auth(ADMIN_KEY).send().await.expect("send");
        r.status().as_u16()
    };
    let other = Connection::open(n.dir.path().join("data/control.db")).expect("control.db");
    other.execute_batch("BEGIN IMMEDIATE").expect("lock");
    assert_eq!(health(&n.http, &n.base).await.0, 200, "no write yet");
    assert_eq!(tenant().await, 503);
    let (status, body) = health(&n.http, &n.base).await;
    assert_eq!(status, 503);
    assert_eq!(body["message"], "writes to the control database fail");

    other.execute_batch("ROLLBACK").expect("unlock");
    assert_eq!(tenant().await, 201);
    assert_eq!(health(&n.http, &n.base).await.0, 200);
}

/// `serve` as a process that survives the signal of a write past its file size
/// limit, so that [`no_room`] acts on it like a full disk.
fn serve(config: &Path) -> Daemon {
    let mut c = Command::new("sh");
    c.args(["-c", "trap '' XFSZ; exec \"$0\" \"$@\"", BIN])
        .args(["serve", "--config"])
        .arg(config);
    let d = Daemon::spawn(c).expect("spawn");
    let up = d.wait_line("listening on", common::PATIENCE);
    assert!(up.is_some(), "{}", d.tail(20));
    d
}

/// Every write of `d` to a file fails from now on, or no longer.
fn no_room(d: &Daemon, on: bool) {
    let limit = if on { "0:" } else { "unlimited:" };
    let mut c = Command::new("prlimit");
    c.arg(format!("--pid={}", d.pid()))
        .arg(format!("--fsize={limit}"));
    assert!(c.status().expect("prlimit").success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_shows_once_a_write_met_it_and_goes_with_a_good_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let google = FakeGoogle::start(Default::default()).await.expect("fake");
    let addr = free_addr();
    let config = dir.path().join("config.json");
    let settings = harness::config(addr, &dir.path().join("data"), &google);
    std::fs::write(&config, settings.to_string()).expect("config");
    let node = serve(&config);
    let api = Api::new(addr);
    let tenant = || async {
        let r = api.call("POST", "/v1/admin/tenants", Some(ADMIN_KEY), None);
        r.await.expect("send").0
    };

    no_room(&node, true);
    assert_eq!(health(&api.http, &api.base).await.0, 200, "no write yet");
    assert_eq!(tenant().await, 500);
    let (status, body) = health(&api.http, &api.base).await;
    assert_eq!(status, 503);
    assert_eq!(body["message"], "writes to the tenants' data fail");

    no_room(&node, false);
    assert_eq!(tenant().await, 201);
    assert_eq!(health(&api.http, &api.base).await.0, 200);
}

/// Room and good writes do not bring a stopped accept log back; a restart does.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_accept_log_needs_a_restart() {
    let mut w = World::start(Default::default(), &[]).await;
    w.kill();
    let node = serve(&w.config);
    w.api = Api::new(w.addr);
    let collection = common::until("a collection for events", async || {
        let r = w.api.call("GET", "/v1/collections", Some(&w.admin), None);
        let (_, v) = r.await.expect("collections");
        let all = v["collections"].as_array().expect("collections");
        let events = all.iter().find(|c| c["remote"]["kind"] == "event");
        events.map(|c| c["id"].clone())
    })
    .await;
    let create = json!({
        "op": "create", "kind": "event", "collection": collection,
        "patch": {
            "uid": "a@musubi.test", "title": "a",
            "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
        },
    });
    let admin = w.admin.clone();
    let change = |api: Api| {
        let (admin, create) = (admin.clone(), create.clone());
        async move {
            let key = [("Idempotency-Key", "a")];
            let body = Some(create);
            let r = api.call_with("POST", "/v1/mutations", Some(&admin), body, &key);
            r.await.expect("send")
        }
    };

    no_room(&node, true);
    let (status, v) = change(w.api.clone()).await;
    assert_eq!(status, 500, "{v}");
    no_room(&node, false);
    w.api.tenant().await;
    let (status, body) = health(&w.api.http, &w.api.base).await;
    assert_eq!(status, 503);
    assert_eq!(body["message"], "the accept log stopped; restart the node");
    let (status, v) = change(w.api.clone()).await;
    assert_eq!(status, 500, "{v}");

    drop(node);
    w.serve(&[]);
    let ready = health(&w.api.http, &w.api.base).await;
    assert_eq!(ready.0, 200, "{ready:?}");
    let (status, v) = change(w.api.clone()).await;
    assert_eq!(status, 202, "{v}");
}

fn ask(w: &World) -> Output {
    Command::new(BIN)
        .args(["health", "--config"])
        .arg(&w.config)
        // A proxy of the container does not know the node.
        .env("http_proxy", "http://127.0.0.1:1")
        .output()
        .expect("run musubi-syncd")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_says_whether_the_running_node_is_ready() {
    let mut w = World::start(Default::default(), &[]).await;
    let up = ask(&w);
    assert!(up.status.success(), "{up:?}");
    assert_eq!(up.stdout, b"{\"status\":\"ready\"}\n");
    w.kill();
    let down = ask(&w);
    assert_eq!(down.status.code(), Some(1), "{down:?}");
    let why = String::from_utf8_lossy(&down.stderr);
    assert!(why.contains("node at http://"), "{why}");
}
