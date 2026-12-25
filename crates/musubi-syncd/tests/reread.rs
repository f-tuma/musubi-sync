//! `POST /v1/reread` on the whole binary, with a Google and a DAV account in
//! one tenant (`common::writes`). An edit waits for its provider, which
//! refuses writes, when a full read of its collection is asked for; the
//! node is killed before and after the cursor is dropped. The collection is
//! then read whole (`full_read_at` moves) without being asked again once
//! the request was answered, every item keeps its entity, and the waiting
//! edit is delivered afterwards with no conflict.
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --test reread`.

mod common;

use std::collections::BTreeMap;

use common::writes::{Target, WAIT, Writes};
use common::{poll, within};
use musubi_testkit::dav::{Fault as DavFault, Req};
use musubi_testkit::google::{Endpoint, Fault};
use musubi_testkit::harness::CRASH_MARK;
use serde_json::{Value, json};

/// Where the node is killed; `None` lets it run through.
const KILLS: [Option<&str>; 3] = [None, Some("cursor-drop:1"), Some("cursor-dropped:1")];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_google_reread_survives_a_kill_and_keeps_ids_and_waiting_edits() {
    rounds(Target::Google).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dav_reread_survives_a_kill_and_keeps_ids_and_waiting_edits() {
    rounds(Target::Dav).await;
}

async fn rounds(t: Target) {
    // Each round asks right after the full read of the round before.
    let mut ws = Writes::start_with(&[], |c| c["sync"]["reread_every"] = json!(0.001)).await;
    for (i, kill) in KILLS.into_iter().enumerate() {
        println!("reread: {t:?} round {i}, kill at {kill:?}");
        round(&mut ws, t, i, kill).await;
    }
}

async fn round(ws: &mut Writes, t: Target, i: usize, kill: Option<&str>) {
    let twins = ws.twins(&format!("r{i}")).await;
    let m = twins.iter().find(|m| m.target == t).expect("twin").clone();
    let before = full_read_at(ws, t).await;
    let ids = ws.placements();

    refuse_writes(ws, t);
    let edit = ws
        .retitle(&m, &format!("edit{i}"), &format!("waiting {i}"))
        .await;

    // Every other round names the account, the rest the collection.
    let body = match i % 2 {
        0 => json!({ "collection": ws.collection(t) }),
        _ => json!({ "account": account_of(ws, t).await }),
    };
    let env: Vec<_> = kill
        .map(|k| ("MUSUBI_CRASH_AT", k.to_owned()))
        .into_iter()
        .collect();
    ws.w.serve(&env);
    match kill {
        None => assert_answered(&reread(ws, &body).await, ws, t),
        Some(point) => {
            let mark = [format!(
                "{CRASH_MARK}{}",
                point.split(':').next().expect("name")
            )];
            let marks = [mark[0].as_str()];
            let parked = ws.w.node().wait_any_async(&marks, WAIT);
            tokio::select! {
                hit = parked => assert!(hit.is_some(), "no kill at {point}:\n{}", ws.w.node().tail(40)),
                r = reread(ws, &body) => panic!("answered before {point}: {r:?}"),
            }
            ws.w.kill();
            ws.w.serve(&[]);
            // Cut off before the cursor went: the client asks again.
            if point.starts_with("cursor-drop:") {
                assert_answered(&reread(ws, &body).await, ws, t);
            }
        }
    }
    let after = within(
        WAIT,
        "the full read",
        poll(async || {
            let now = full_read_at(ws, t).await;
            (now > before).then_some(now)
        }),
    )
    .await;
    println!("reread: full read at {after} (was {before})");

    // Every item kept its entity.
    let now = ws.placements();
    let kept: BTreeMap<_, _> = ids.iter().map(|(at, p)| (at, p.entity)).collect();
    let still: BTreeMap<_, _> = (now.iter())
        .filter(|(at, _)| ids.contains_key(*at))
        .map(|(at, p)| (at, p.entity))
        .collect();
    assert_eq!(still, kept, "an item changed its entity");

    // The waiting edit goes out once the provider takes writes again.
    ws.w.fake.clear_faults();
    ws.dav.clear_faults();
    // Sent again after its retry wait (15 s): reads never failed.
    let v = ws.settle(&edit).await;
    assert_eq!(v["state"], "synced", "{v}");
    ws.landed(&[(m.id, format!("waiting {i}"))]);
    assert_eq!(ws.conflicts(m.id).await, Vec::<Value>::new());
}

/// `POST /v1/reread` with the admin key.
async fn reread(ws: &Writes, body: &Value) -> reqwest::Result<(u16, Value)> {
    (ws.w.api)
        .call("POST", "/v1/reread", Some(&ws.w.admin), Some(body.clone()))
        .await
}

fn assert_answered(r: &reqwest::Result<(u16, Value)>, ws: &Writes, t: Target) {
    let (s, v) = r.as_ref().expect("answer");
    assert_eq!(*s, 202, "{v}");
    let cols = v["collections"].as_array().expect("collections");
    assert!(cols.contains(&json!(ws.collection(t))), "{v}");
}

/// `full_read_at` of the event collection at `t`, once it has one.
async fn full_read_at(ws: &Writes, t: Target) -> jiff::Timestamp {
    within(
        WAIT,
        "a finished full read",
        poll(async || {
            let v = ws.get("/v1/collections").await;
            let cols = v["collections"].as_array().expect("collections");
            let c = cols.iter().find(|c| c["id"] == ws.collection(t))?;
            c["full_read_at"]
                .as_str()
                .map(|s| s.parse().expect("timestamp"))
        }),
    )
    .await
}

/// The id of the account behind the event collection at `t`.
async fn account_of(ws: &Writes, t: Target) -> String {
    let v = ws.get("/v1/collections").await;
    let cols = v["collections"].as_array().expect("collections");
    let c = cols.iter().find(|c| c["id"] == ws.collection(t));
    c.expect("collection")["account"]
        .as_str()
        .expect("account")
        .to_owned()
}

/// The provider at `t` answers every write `503` until its faults are cleared.
fn refuse_writes(ws: &Writes, t: Target) {
    match t {
        Target::Google => {
            (ws.w.fake).fail(Endpoint::AnyWrite, Fault::backend_error(), u32::MAX);
        }
        Target::Dav => {
            let fault = DavFault::Status {
                status: 503,
                retry_after: None,
            };
            ws.dav.fail(Req::Method("PUT"), fault, u32::MAX);
        }
    }
}
