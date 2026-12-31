//! The health check: `GET /v1/health` and `musubi-syncd health`.

mod common;

use std::process::{Command, Output};

use common::Node;
use common::whole::{BIN, World};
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

    drop(scheduler);
    common::until("the scheduler to end", async || {
        (health(&n.http, &n.base).await == refused("the scheduler ended")).then_some(())
    })
    .await;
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
