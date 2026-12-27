//! The write API (K9): mutations through the node to the fake Google server,
//! what became of their deliveries, and the refusals.

mod common;

use std::time::{Duration, Instant};

use common::whole::World;
use common::{Node, until, within};
use jiff::Timestamp;
use musubi_model::store::{ConflictRow, ProjectionWrite, PruneStep};
use musubi_model::{EntityId, Storage, TenantId, TenantStore};
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Host, Kind, Profile};
use musubi_testkit::google::{self, Endpoint, Fault};
use musubi_testkit::harness::Api;
use serde_json::{Value, json};

/// Longest wait for a write to reach the fake.
const HELD: Duration = Duration::from_secs(20);

/// `POST /v1/mutations{query}` with `key` as `Idempotency-Key`.
async fn post(
    api: &Api,
    admin: &str,
    key: Option<&str>,
    query: &str,
    body: &Value,
) -> (u16, Value) {
    let mut r = api
        .http
        .post(format!("{}/v1/mutations{query}", api.base))
        .bearer_auth(admin)
        .json(body);
    if let Some(k) = key {
        r = r.header("Idempotency-Key", k);
    }
    let resp = r.send().await.expect("send");
    let s = resp.status().as_u16();
    (s, resp.json().await.unwrap_or(Value::Null))
}

async fn get(api: &Api, key: &str, path: &str) -> (u16, Value) {
    api.call("GET", path, Some(key), None).await.expect("call")
}

/// The id of the tenant's first collection of `kind`, once discovered.
async fn collection(api: &Api, read: &str, kind: &str) -> String {
    until("the collection", async || {
        let (_, v) = get(api, read, "/v1/collections").await;
        v["collections"]
            .as_array()?
            .iter()
            .find(|c| c["remote"]["kind"] == kind)
            .map(|c| c["id"].as_str().expect("id").to_owned())
    })
    .await
}

fn event(collection: &str, title: &str) -> Value {
    json!({
        "op": "create", "kind": "event", "collection": collection,
        "patch": {
            "uid": format!("{title}@musubi.test"), "title": title,
            "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
        },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_reaches_google_and_its_delivery_shows_pending_then_synced() {
    let mut w = World::start(google::Config::default(), &[("MUSUBI_LOG", "trace".into())]).await;
    let (api, admin, read) = (w.api.clone(), w.admin.clone(), w.read.clone());
    let col = collection(&api, &read, "event").await;
    let (s, v) = get(&api, &read, "/v1/changes?since=0").await;
    assert_eq!(s, 200, "{v}");
    let head = v["next"].as_u64().expect("next");

    // Google holds every request: the delivery stays pending.
    w.fake.hold();
    let body = event(&col, "lunch");
    let (s, v) = post(&api, &admin, Some("lunch-1"), "", &body).await;
    assert_eq!(s, 202, "{v}");
    let (pos, entity) = (
        v["position"].as_str().expect("position").to_owned(),
        v["entity"].as_str().expect("entity").to_owned(),
    );
    assert_eq!(v["mutation"], v["position"], "{v}");
    let path = format!("/v1/entities/{entity}?include=placements");
    let (s, v) = get(&api, &read, &path).await;
    assert_eq!((s, &v["delivery"]), (200, &json!("pending")), "{v}");
    // The stream's listing waits for the projection of the position.
    let (s, v) = get(
        &api,
        &read,
        &format!("/v1/changes?since={head}&position={pos}"),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(
        v["changes"]
            .as_array()
            .expect("changes")
            .iter()
            .any(|c| c["target"]["id"] == entity),
        "{v}"
    );

    // The retry with the same key waits for the delivery.
    w.fake.release();
    let (s, v) = post(
        &api,
        &admin,
        Some("lunch-1"),
        "?wait=primary&timeout_ms=20000",
        &body,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    assert_eq!(
        (&v["position"], &v["entity"]),
        (&json!(pos), &json!(entity)),
        "{v}"
    );
    let titles: Vec<Value> = w
        .fake
        .snapshot(&w.fake.primary())
        .values()
        .map(|e| e["summary"].clone())
        .collect();
    assert!(titles.contains(&json!("lunch")), "{titles:?}");
    let (s, v) = get(&api, &read, &path).await;
    assert_eq!((s, &v["delivery"]), (200, &json!("synced")), "{v}");
    let (s, v) = get(&api, &read, &format!("/v1/mutations/{pos}")).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    assert_eq!(v["deliveries"][0]["state"], "synced", "{v}");
    let (s, v) = get(&api, &read, &format!("/v1/changes?since={head}")).await;
    assert_eq!(s, 200, "{v}");
    assert!(
        v["changes"]
            .as_array()
            .expect("changes")
            .iter()
            .any(|c| c["target"]["type"] == "placement" && c["op"] == "updated"),
        "the delivery's state reaches the stream: {v}"
    );

    // Refusals: no key, the key reused for another body, a stale revision.
    let (s, v) = post(&api, &admin, None, "", &body).await;
    assert_eq!(
        (s, &v["error"]),
        (400, &json!("missing_idempotency_key")),
        "{v}"
    );
    let (s, v) = post(&api, &admin, Some("lunch-1"), "", &event(&col, "dinner")).await;
    assert_eq!(
        (s, &v["error"]),
        (422, &json!("idempotency_key_reused")),
        "{v}"
    );
    let (_, e) = get(&api, &read, &path).await;
    let rev = e["rev"].as_u64().expect("rev");
    let update = |base: u64, title: &str| {
        json!({ "op": "update", "kind": "event", "entity": entity, "base_rev": base,
                "patch": { "title": title } })
    };
    let (s, v) = post(&api, &admin, Some("stale"), "", &update(rev + 5, "x")).await;
    assert_eq!(
        (s, &v["error"], &v["current"]),
        (409, &json!("stale_revision"), &json!(rev)),
        "{v}"
    );
    // A create without `uid` names it (K11 8.5).
    let mut no_uid = event(&col, "no-uid");
    no_uid["patch"]["uid"] = Value::Null;
    let (s, v) = post(&api, &admin, Some("no-uid"), "", &no_uid).await;
    assert_eq!(
        (s, &v["error"], &v["message"]),
        (
            422,
            &json!("invalid_document"),
            &json!("invalid document: missing field `uid`")
        ),
        "{v}"
    );
    // The read key writes nothing.
    let (s, v) = post(&api, &read, Some("read"), "", &update(rev, "x")).await;
    assert_eq!(s, 403, "{v}");

    // No secret of the account reaches the trace log.
    let log = w.node().tail(usize::MAX);
    assert!(log.contains("TRACE"), "the log is at trace level");
    w.kill();
    for secret in [
        w.fake.refresh_token(),
        w.fake.access_token(),
        admin.clone(),
        read.clone(),
    ] {
        assert!(!log.contains(&secret), "a secret in the log");
    }
}

/// A create done at Google whose answer the node never got: a poll meanwhile
/// takes the event as the echo of the provisional item, not a new entity,
/// and after a restart `locate` finds it, though Google added its `created`
/// (K10: both failed, the event became a second entity and then the
/// delivery `remote_id_collision`).
#[tokio::test(flavor = "multi_thread")]
async fn a_create_done_before_a_kill_is_located_after_the_restart() {
    let mut w = World::start(google::Config::default(), &[]).await;
    let (api, admin, read) = (w.api.clone(), w.admin.clone(), w.read.clone());
    let col = collection(&api, &read, "event").await;
    w.fake.hold_answers();
    let (s, v) = post(&api, &admin, Some("held-1"), "", &event(&col, "held")).await;
    assert_eq!(s, 202, "{v}");
    let pos = v["position"].as_str().expect("position").to_owned();
    let on_google = |w: &World| {
        w.fake
            .snapshot(&w.fake.primary())
            .values()
            .filter(|e| e["summary"] == "held")
            .count()
    };
    until("the create done at Google", async || {
        (on_google(&w) == 1).then_some(())
    })
    .await;
    w.kill();
    w.fake.release_answers();
    w.serve(&[]);
    let (api, read) = (w.api.clone(), w.read.clone());
    // The `Sent` is resumed by the delivery's recovery pass, 15 s after the start.
    let deadline = Instant::now() + Duration::from_secs(60);
    let v = loop {
        let (_, v) = get(&api, &read, &format!("/v1/mutations/{pos}")).await;
        if !["pending", "sent"].contains(&v["state"].as_str().unwrap_or("pending")) {
            break v;
        }
        assert!(Instant::now() < deadline, "not settled: {v}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(v["state"], "synced", "{v}");
    assert_eq!(on_google(&w), 1);
    let items: i64 = w
        .main_db()
        .query_row(
            "SELECT count(*) FROM entities e WHERE tombstone = 0
               AND EXISTS (SELECT 1 FROM items WHERE entity = e.id AND observed LIKE '%held@musubi%')",
            [],
            |r| r.get(0),
        )
        .expect("items");
    assert_eq!(items, 1, "one entity of the create");
}

/// A created event comes back from Google with its own `iCalUID`
/// (`<id>@google.com`: Google refuses one next to the client id, K11 8.1);
/// its ingest keeps the entity's `uid` and revision, with no conflict.
#[tokio::test(flavor = "multi_thread")]
async fn a_created_event_keeps_its_uid_when_ingested_again() {
    let w = World::start(google::Config::default(), &[]).await;
    let col = collection(&w.api, &w.read, "event").await;
    let wait = "?wait=primary&timeout_ms=20000";
    let (s, v) = post(&w.api, &w.admin, Some("echo"), wait, &event(&col, "echo")).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let entity = v["entity"].as_str().expect("entity").to_owned();
    let path = format!("/v1/entities/{entity}");
    let (_, before) = get(&w.api, &w.read, &path).await;
    assert_eq!(before["canonical"]["uid"], "echo@musubi.test", "{before}");

    let cal = w.fake.primary();
    let snap = w.fake.snapshot(&cal);
    let (id, ev) = snap
        .iter()
        .find(|(_, e)| e["summary"] == "echo")
        .expect("the event");
    assert_eq!(ev["iCalUID"], format!("{id}@google.com"), "{ev}");
    // A later delta pass has read the create's echo once it lists this.
    w.fake.put_event(
        &cal,
        json!({ "summary": "later", "start": { "dateTime": "2026-12-02T10:00:00Z" },
                "end": { "dateTime": "2026-12-02T11:00:00Z" } }),
    );
    let range = "/v1/entities?kind=event&from=2026-12-01T00:00:00Z&to=2026-12-03T00:00:00Z";
    until("the later event ingested", async || {
        let (_, v) = get(&w.api, &w.read, range).await;
        let occ = v["occurrences"].as_array()?;
        occ.iter()
            .any(|o| o["canonical"]["title"] == "later")
            .then_some(())
    })
    .await;
    let (_, after) = get(&w.api, &w.read, &path).await;
    assert_eq!(
        (&after["rev"], &after["canonical"]),
        (&before["rev"], &before["canonical"]),
        "{after}"
    );
    let (_, v) = get(&w.api, &w.read, &format!("/v1/conflicts?entity={entity}")).await;
    assert_eq!(v["conflicts"], json!([]), "{v}");
    let echoes = w
        .fake
        .snapshot(&cal)
        .values()
        .filter(|e| e["summary"] == "echo")
        .count();
    assert_eq!(echoes, 1);
}

/// Google counted the event up (`sequence`, `updated`, a new etag) without an
/// edit since our last state of it: our delete meets the new etag, is no
/// conflict and reaches Google.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_does_not_lose_to_googles_own_count() {
    let mut w = World::start(google::Config::default(), &[]).await;
    let col = collection(&w.api, &w.read, "event").await;
    let wait = "?wait=primary&timeout_ms=20000";
    let (s, v) = post(&w.api, &w.admin, Some("c"), wait, &event(&col, "counted")).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let entity = v["entity"].as_str().expect("entity").to_owned();
    let cal = w.fake.primary();
    let snap = w.fake.snapshot(&cal);
    let (key, ev) = snap
        .iter()
        .find(|(_, e)| e["summary"] == "counted")
        .expect("the event");

    w.fake.hold();
    let path = format!("/v1/entities/{entity}");
    let (_, e) = get(&w.api, &w.read, &path).await;
    let body = json!({ "op": "delete", "kind": "event", "entity": entity, "base_rev": e["rev"] });
    let (s, v) = post(&w.api, &w.admin, Some("d"), "", &body).await;
    assert_eq!(s, 202, "{v}");
    let pos = v["position"].as_str().expect("position").to_owned();
    within(HELD, "the held write", w.fake.holding(1)).await;
    let mut counted = ev.clone();
    counted["sequence"] = json!(ev["sequence"].as_u64().unwrap_or(0) + 1);
    w.fake.put_event(&cal, counted);
    w.fake.release();
    let state = until("a settled delivery", async || {
        let (_, v) = get(&w.api, &w.read, &format!("/v1/mutations/{pos}")).await;
        let done = ["synced", "conflict", "failed", "uncertain"];
        done.iter()
            .any(|d| v["state"] == *d)
            .then(|| v["state"].clone())
    })
    .await;
    assert_eq!(state, "synced");
    let left = w.fake.snapshot(&cal).remove(key);
    assert!(left.is_none_or(|e| e["status"] == "cancelled"));
    let (_, v) = get(&w.api, &w.read, &format!("/v1/conflicts?entity={entity}")).await;
    assert_eq!(v["conflicts"], json!([]), "{v}");
    w.kill();
}

/// `patch` of `entity` at its current revision, waited for until synced.
async fn synced_update(w: &World, entity: &str, key: &str, patch: Value) {
    let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{entity}")).await;
    let body = json!({ "op": "update", "kind": "event", "entity": entity,
                       "base_rev": e["rev"], "patch": patch });
    let wait = "?wait=primary&timeout_ms=20000";
    let (s, v) = post(&w.api, &w.admin, Some(key), wait, &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_occurrence_is_handed_over_to_its_own_entity() {
    let w = World::start(google::Config::default(), &[]).await;
    let col = collection(&w.api, &w.read, "event").await;
    let body = json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": {
            "uid": "daily@musubi.test", "title": "Daily", "start": "2026-12-07T09:00:00",
            "timeZone": "Europe/Prague", "duration": "PT30M",
            "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        },
    });
    let wait = "?wait=primary&timeout_ms=20000";
    let (s, v) = post(&w.api, &w.admin, Some("series"), wait, &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let series = v["entity"].as_str().expect("entity").to_owned();
    let moved = json!({ "title": "Moved", "description": "Bring cake" });
    let over = json!({ "recurrenceOverrides": { "2026-12-08T09:00:00": moved } });
    synced_update(&w, &series, "moved", over).await;

    // Google: the occurrence is its own instance event.
    let cal = w.fake.primary();
    let snap = w.fake.snapshot(&cal);
    let key = snap
        .iter()
        .find(|(_, e)| e["summary"] == "Daily")
        .map(|(k, _)| k.clone())
        .expect("the series");
    let inst = format!("{key}_20261208T080000Z");
    assert_eq!(snap[&inst]["summary"], "Moved", "{snap:?}");
    assert_eq!(snap[&inst]["description"], "Bring cake", "{snap:?}");
    // The store: one representation, the exception's own entity; the
    // series no longer carries the override.
    let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{series}")).await;
    assert_eq!(e["canonical"]["title"], "Daily", "{e}");
    assert!(e["canonical"].get("recurrenceOverrides").is_none(), "{e}");
    let range = "/v1/entities?kind=event&from=2026-12-07T00:00:00Z&to=2026-12-12T00:00:00Z";
    let (_, v) = get(&w.api, &w.read, range).await;
    let occ = v["occurrences"].as_array().expect("occurrences");
    let titles: Vec<&Value> = occ.iter().map(|o| &o["canonical"]["title"]).collect();
    assert_eq!(titles, ["Daily", "Moved", "Daily", "Daily", "Daily"], "{v}");
    assert_ne!(occ[1]["entity"], json!(series), "{v}");
    assert_eq!(
        occ[1]["canonical"]["recurrenceId"], "2026-12-08T09:00:00",
        "{v}"
    );
    // H1: edits of the occurrence go through its own key, a removed field
    // and a reverted title as well.
    let exception = occ[1]["entity"].as_str().expect("entity").to_owned();
    synced_update(&w, &exception, "less", json!({ "description": null })).await;
    synced_update(&w, &exception, "revert", json!({ "title": "Daily" })).await;
    let snap = w.fake.snapshot(&cal);
    assert_eq!(snap[&inst]["summary"], "Daily", "{snap:?}");
    assert!(snap[&inst].get("description").is_none(), "{snap:?}");
    assert_eq!(snap[&key]["summary"], "Daily");

    // H2: someone retitles the exception at Google; a later edit of the
    // series never sends our old override over it.
    let mut theirs = snap[&inst].clone();
    theirs["summary"] = json!("Z");
    w.fake.put_event(&cal, theirs);
    synced_update(&w, &series, "retitle", json!({ "title": "Daily 2" })).await;
    let snap = w.fake.snapshot(&cal);
    assert_eq!(snap[&key]["summary"], "Daily 2");
    assert_eq!(snap[&inst]["summary"], "Z");
}

/// `patch` of `entity` at its current revision, not waited for: its position.
async fn queued_update(w: &World, entity: &str, key: &str, patch: Value) -> String {
    let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{entity}")).await;
    let body = json!({ "op": "update", "kind": "event", "entity": entity,
                       "base_rev": e["rev"], "patch": patch });
    let (s, v) = post(&w.api, &w.admin, Some(key), "", &body).await;
    assert_eq!(s, 202, "{v}");
    v["position"].as_str().expect("position").to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_occurrence_edited_again_before_its_hand_over_is_a_conflict() {
    let mut w = World::start(google::Config::default(), &[]).await;
    let col = collection(&w.api, &w.read, "event").await;
    let rid = "2026-12-08T09:00:00";
    // The whole member, and a pointer into it (H3), with a field of the
    // series besides: the stale edit is no change at all.
    let second = [
        json!({ "recurrenceOverrides": { rid: { "title": "B" } } }),
        json!({ format!("recurrenceOverrides/{rid}/title"): "B", "description": "stale" }),
    ];
    for (n, second) in second.into_iter().enumerate() {
        let body = json!({
            "op": "create", "kind": "event", "collection": col,
            "patch": {
                "uid": format!("daily{n}@musubi.test"), "title": format!("Daily {n}"),
                "start": "2026-12-07T09:00:00", "timeZone": "Europe/Prague", "duration": "PT30M",
                "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
            },
        });
        let wait = "?wait=primary&timeout_ms=20000";
        let (s, v) = post(&w.api, &w.admin, Some(&format!("series{n}")), wait, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        let series = v["entity"].as_str().expect("entity").to_owned();
        let first = json!({ "recurrenceOverrides": { rid: { "title": "A" } } });
        // The first edit is on its way while the second comes: accepted
        // before its write reaches Google, the two would leave as one write.
        w.fake.hold();
        let first = queued_update(&w, &series, &format!("a{n}"), first).await;
        within(HELD, "the held write", w.fake.holding(1)).await;
        let second = queued_update(&w, &series, &format!("b{n}"), second).await;
        w.fake.release();
        let state = |pos: String| {
            let w = &w;
            async move {
                until("a settled delivery", async || {
                    let (_, v) = get(&w.api, &w.read, &format!("/v1/mutations/{pos}")).await;
                    let done = ["synced", "conflict", "failed", "uncertain"];
                    done.iter()
                        .any(|d| v["state"] == *d)
                        .then(|| v["state"].clone())
                })
                .await
            }
        };
        assert_eq!(state(first).await, "synced", "{n}");
        assert_eq!(state(second).await, "conflict", "{n}");
        let snap = w.fake.snapshot(&w.fake.primary());
        let (key, _) = snap
            .iter()
            .find(|(_, e)| e["summary"] == format!("Daily {n}"))
            .expect("the series");
        let inst = format!("{key}_20261208T080000Z");
        assert_eq!(snap[&inst]["summary"], "A", "{n}");
        assert!(snap[key].get("description").is_none(), "{n}");
        let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{series}")).await;
        assert!(e["canonical"].get("recurrenceOverrides").is_none(), "{e}");
        assert!(e["canonical"].get("description").is_none(), "{e}");
    }
    w.kill();
}

/// A node in process with the engine and its deliveries running.
async fn node() -> (Node, Api, impl Drop, impl Drop) {
    let n = Node::start().await;
    let api = Api {
        base: n.base.clone(),
        http: n.http.clone(),
    };
    let a = n.app.engine().start();
    let b = n.app.engine().start_delivery();
    (n, api, a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_write_without_its_scope_fails_and_tenants_stay_apart() {
    let (n, api, _engine, _delivery) = node().await;
    n.google.put_task_list("todo");
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let (read, _) = n.key(t, "read").await;
    let account = api.connect(&admin).await;
    let col = collection(&api, &read, "task").await;

    // The user withdraws the Tasks scope.
    for e in [
        Endpoint::TasksInsert,
        Endpoint::TaskLists,
        Endpoint::TasksList,
    ] {
        n.google.fail(e, Fault::scope_insufficient(), u32::MAX);
    }
    let body = json!({
        "op": "create", "kind": "task", "collection": col,
        "patch": { "uid": "t1@musubi.test", "title": "buy milk" },
    });
    let (s, v) = post(
        &api,
        &admin,
        Some("t1"),
        "?wait=all&timeout_ms=20000",
        &body,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("failed")), "{v}");
    assert_eq!(v["deliveries"][0]["reason"], "missing_scope", "{v}");
    let missing = until("the account's missing kinds", async || {
        let (_, v) = get(&api, &read, &format!("/v1/accounts/{account}")).await;
        (v["missing"] != json!([])).then_some(v["missing"].clone())
    })
    .await;
    assert_eq!(missing, json!(["task"]));

    // Tenant B neither sees nor writes tenant A's data.
    let b = n.tenant().await;
    let (b_admin, _) = n.key(b, "admin").await;
    let (_, m) = post(&api, &admin, Some("t1"), "", &body).await;
    let (s, v) = get(
        &api,
        &b_admin,
        &format!("/v1/mutations/{}", m["position"].as_str().expect("pos")),
    )
    .await;
    assert_eq!(s, 404, "{v}");
    let (s, v) = post(&api, &b_admin, Some("t2"), "", &body).await;
    assert!(
        s == 404 || s == 422,
        "a collection of another tenant: {s} {v}"
    );
    let update = json!({ "op": "update", "kind": "task", "entity": m["entity"], "base_rev": 1,
                         "patch": { "title": "x" } });
    let (s, v) = post(&api, &b_admin, Some("t3"), "", &update).await;
    assert!(
        (400..500).contains(&s),
        "an entity of another tenant: {s} {v}"
    );
}

/// Two tenants connect the same Google user and create contacts at once: they
/// go out one at a time, and each is recorded as sent only when it goes. A
/// lost create is searched for by that time, so a wait must not be part of it.
#[tokio::test(flavor = "multi_thread")]
async fn tenants_of_one_google_user_deliver_contacts_one_at_a_time() {
    let (n, api, _engine, _delivery) = node().await;
    let mut tenants = Vec::new();
    for _ in 0..2 {
        let t = n.tenant().await;
        let (admin, _) = n.key(t, "admin").await;
        let (read, _) = n.key(t, "read").await;
        api.connect(&admin).await;
        let col = collection(&api, &read, "contact").await;
        tenants.push((t, admin, col));
    }
    // Room for a second request to overlap the first.
    let latency = Duration::from_millis(100);
    n.google
        .set_endpoint_latency(Endpoint::PeopleCreate, latency, Duration::ZERO);
    let create = async |tenant: usize, name: &str| {
        let (_, admin, col) = &tenants[tenant];
        let body = json!({
            "op": "create", "kind": "contact", "collection": col,
            "patch": { "uid": format!("{name}@musubi.test"), "name": { "full": name } },
        });
        let query = "?wait=all&timeout_ms=20000";
        let (s, v) = post(&api, admin, Some(name), query, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    };
    tokio::join!(
        create(0, "Ada"),
        create(0, "Bob"),
        create(1, "Cyd"),
        create(1, "Dan"),
    );
    let mut writes = n.google.served().await;
    writes.retain(|r| r.method == "POST" && r.path.ends_with("people:createContact"));
    writes.sort_by_key(|r| r.start);
    assert_eq!(writes.len(), 4);
    for w in writes.windows(2) {
        assert!(w[0].end() <= w[1].start, "two at once: {w:?}");
    }
    let mut sent = Vec::new();
    for (t, ..) in &tenants {
        let db = n.dir.path().join(format!("data/tenants/{t}/outbox.db"));
        let db = rusqlite::Connection::open(db).expect("outbox");
        let mut q = db.prepare("SELECT sent_at FROM deliveries").expect("query");
        let rows = q.query_map([], |r| r.get::<_, i64>(0)).expect("rows");
        sent.extend(rows.map(|r| r.expect("a sent delivery")));
    }
    sent.sort_unstable();
    assert_eq!(sent.len(), 4);
    for s in sent.windows(2) {
        let apart = Duration::from_micros((s[1] - s[0]).unsigned_abs());
        assert!(apart >= latency, "recorded as sent while waiting: {sent:?}");
    }
}

/// A write without its scope fails `missing_scope`; once the user grants the
/// scope again (a new consent, which rediscovers the account), the same
/// mutation is delivered, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_without_its_scope_is_delivered_once_the_scope_is_granted() {
    let (n, api, _engine, _delivery) = node().await;
    let list = n.google.put_task_list("todo");
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let (read, _) = n.key(t, "read").await;
    let account = api.connect(&admin).await;
    let col = collection(&api, &read, "task").await;
    for e in [
        Endpoint::TasksInsert,
        Endpoint::TaskLists,
        Endpoint::TasksList,
    ] {
        n.google.fail(e, Fault::scope_insufficient(), u32::MAX);
    }
    let body = json!({
        "op": "create", "kind": "task", "collection": col,
        "patch": { "uid": "t1@musubi.test", "title": "buy milk" },
    });
    let (s, v) = post(
        &api,
        &admin,
        Some("t1"),
        "?wait=all&timeout_ms=20000",
        &body,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("failed")), "{v}");
    assert_eq!(v["deliveries"][0]["reason"], "missing_scope", "{v}");
    let m = format!("/v1/mutations/{}", v["position"].as_str().expect("pos"));

    // The failure queues a discovery; it records the kind as missing, which
    // the discovery after the consent sees granted (plan 3.5, K5).
    until("the task scope recorded as missing", async || {
        let (_, v) = get(&api, &read, &format!("/v1/accounts/{account}")).await;
        (v["missing"] == json!(["task"])).then_some(())
    })
    .await;
    n.google.clear_faults();
    assert_eq!(api.connect(&admin).await, account, "the same account");
    let v = until("the mutation synced", async || {
        let (_, v) = get(&api, &read, &m).await;
        (v["state"] == "synced").then_some(v)
    })
    .await;
    assert_eq!(v["deliveries"][0]["state"], "synced", "{v}");
    let tasks = n.google.tasks(&list);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["title"], "buy milk", "{tasks:?}");
}

/// A task update or delete is one request. A task inserted after the
/// written one moved it down and changed its etag (K11 10.6), so the write
/// answers `412` and is sent again after a read: three requests, by the
/// owner's decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_write_is_one_request_unless_an_insert_moved_the_task() {
    let (n, api, _engine, _delivery) = node().await;
    let list = n.google.put_task_list("todo");
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let (read, _) = n.key(t, "read").await;
    api.connect(&admin).await;
    let col = collection(&api, &read, "task").await;
    // The import's full read is followed by a catch-up delta; the list was
    // empty, so that delta lists every task. Run after `newer` is inserted,
    // it would give syncd the moved `older`'s new etag. The next read is the
    // adaptive poll, minutes away.
    until("the delta after the import", async || {
        let (_, v) = get(&api, &read, "/v1/collections").await;
        let c = v["collections"]
            .as_array()?
            .iter()
            .find(|c| c["id"] == col)?;
        (!c["full_read_at"].is_null() && c["synced_at"] != c["full_read_at"]).then_some(())
    })
    .await;
    let wait = "?wait=primary&timeout_ms=20000";
    let mut entities = Vec::new();
    for title in ["older", "newer"] {
        let body = json!({ "op": "create", "kind": "task", "collection": col,
                           "patch": { "uid": format!("{title}@musubi.test"), "title": title } });
        let (s, v) = post(&api, &admin, Some(title), wait, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        entities.push(v["entity"].as_str().expect("entity").to_owned());
    }
    let task_writes = |from: usize| -> Vec<String> {
        n.google.requests()[from..]
            .iter()
            .filter(|r| r.contains("/tasks/T"))
            .map(|r| r.split(' ').next().unwrap_or_default().to_owned())
            .collect()
    };
    // `attempts` tells a `Conflict` from the write (a second send) from one
    // a read found first (K11 8.3).
    for (entity, title, sent, attempts) in [
        (&entities[1], "newer 2", vec!["PATCH"], 1),
        (&entities[0], "older 2", vec!["PATCH", "GET", "PATCH"], 2),
    ] {
        let (_, e) = get(&api, &read, &format!("/v1/entities/{entity}")).await;
        let body = json!({ "op": "update", "kind": "task", "entity": entity,
                           "base_rev": e["rev"], "patch": { "title": title } });
        let from = n.google.requests().len();
        let (s, v) = post(&api, &admin, Some(title), wait, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        assert_eq!(task_writes(from), sent, "{title}");
        assert_eq!(v["deliveries"][0]["attempts"], attempts, "{v}");
    }
    let mut titles: Vec<Value> = n
        .google
        .tasks(&list)
        .iter()
        .map(|t| t["title"].clone())
        .collect();
    titles.sort_by_key(Value::to_string);
    assert_eq!(titles, [json!("newer 2"), json!("older 2")]);

    // Deletes: `newer` is as its update left it; a foreign insert moves `older`.
    for (entity, foreign, sent, attempts) in [
        (&entities[1], false, vec!["DELETE"], 1),
        (&entities[0], true, vec!["DELETE", "GET", "DELETE"], 2),
    ] {
        if foreign {
            n.google.put_task(&list, json!({ "title": "foreign" }));
        }
        let (_, e) = get(&api, &read, &format!("/v1/entities/{entity}")).await;
        let body =
            json!({ "op": "delete", "kind": "task", "entity": entity, "base_rev": e["rev"] });
        let from = n.google.requests().len();
        let (s, v) = post(&api, &admin, Some(&format!("d-{entity}")), wait, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        assert_eq!(task_writes(from), sent, "delete, foreign insert: {foreign}");
        assert_eq!(v["deliveries"][0]["attempts"], attempts, "{v}");
    }
    let live: Vec<Value> = n
        .google
        .tasks(&list)
        .into_iter()
        .filter(|t| t["deleted"] != true)
        .map(|t| t["title"].clone())
        .collect();
    assert_eq!(live, [json!("foreign")]);
}

/// A task created right after a start: the node reads the task list once more
/// before it sends the insert, asks for that itself (the list's poll is
/// minutes away), and the write needs no recovery pass (15 s) to go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_created_after_a_restart_waits_for_one_listing() {
    let mut w = World::start(google::Config::default(), &[]).await;
    let list = w.fake.put_task_list("todo");
    w.api.connect(&w.admin).await;
    let col = collection(&w.api, &w.read, "task").await;
    let wait = "?wait=primary&timeout_ms=20000";
    let mut took = Vec::new();
    for (title, restart) in [("first", false), ("second", true), ("third", false)] {
        if restart {
            w.kill();
            w.fake.set_latency(Duration::from_millis(250));
            w.serve(&[]);
            until("the start", async || {
                let (s, _) = get(&w.api, &w.read, "/v1/collections").await;
                (s == 200).then_some(())
            })
            .await;
        }
        // The restarted node may have listed before its API answered.
        let from = match restart {
            true => w.mark,
            false => w.fake.requests().len(),
        };
        let body = json!({ "op": "create", "kind": "task", "collection": col,
                           "patch": { "uid": format!("{title}@musubi.test"), "title": title } });
        let t0 = Instant::now();
        let (s, v) = post(&w.api, &w.admin, Some(title), wait, &body).await;
        took.push(t0.elapsed());
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        let sent: Vec<String> = w.fake.requests()[from..]
            .iter()
            .filter(|r| r.contains("/tasks"))
            .cloned()
            .collect();
        if restart {
            let insert = sent
                .iter()
                .position(|r| r.starts_with("POST"))
                .expect("insert");
            assert!(
                sent[..insert].iter().any(|r| r.starts_with("GET")),
                "{sent:?}"
            );
        }
    }
    assert!(took[1] < Duration::from_secs(10), "{took:?}");
    assert_eq!(w.fake.tasks(&list).len(), 3);
}

/// A node with an empty Google task list, imported.
struct Todo {
    n: Node,
    api: Api,
    t: TenantId,
    admin: String,
    read: String,
    list: String,
    col: String,
}

impl Todo {
    async fn start() -> Self {
        let polls = json!({ "min": 0.1, "max": 0.1 });
        let n = Node::start_with(|c| {
            c["sync"] = json!({ "active": polls, "normal": polls, "sleeping": polls });
        })
        .await;
        let api = Api {
            base: n.base.clone(),
            http: n.http.clone(),
        };
        // The search asks for what changed since the insert was sent.
        let epoch = google::Config::default().epoch;
        let behind = Timestamp::now().duration_since(epoch);
        n.google.advance(behind.unsigned_abs());
        let list = n.google.put_task_list("todo");
        let t = n.tenant().await;
        let (admin, _) = n.key(t, "admin").await;
        let (read, _) = n.key(t, "read").await;
        api.connect(&admin).await;
        let col = {
            let _polls = n.app.engine().start();
            until("the imported list", async || {
                let (_, v) = get(&api, &read, "/v1/collections").await;
                let mut all = v["collections"].as_array()?.iter();
                let c = all.find(|c| c["remote"]["kind"] == "task")?;
                (!c["full_read_at"].is_null()).then(|| c["id"].as_str().expect("id").to_owned())
            })
            .await
        };
        Self {
            n,
            api,
            t,
            admin,
            read,
            list,
            col,
        }
    }

    /// Until the mutation is in the outbox: accepted ones get there on
    /// their own.
    async fn queued(&self, v: &Value) {
        let at: u64 = v["position"].as_str().expect("pos").parse().expect("pos");
        let engine = self.n.app.engine();
        until("the queued delivery", async || {
            (engine.project(self.t).await.expect("project").0 >= at).then_some(())
        })
        .await
    }

    /// Creates the task "buy milk" and delivers it once; its entity and the
    /// path of its mutation.
    async fn buy_milk(&self) -> (String, String) {
        let body = json!({
            "op": "create", "kind": "task", "collection": self.col,
            "patch": { "uid": "t1@musubi.test", "title": "buy milk", "description": "two" },
        });
        let (_, v) = post(&self.api, &self.admin, Some("create"), "", &body).await;
        self.queued(&v).await;
        let engine = self.n.app.engine();
        engine.deliver(self.t).await.expect("deliver");
        let pos = v["position"].as_str().expect("pos");
        let entity = v["entity"].as_str().expect("entity").to_owned();
        (entity, format!("/v1/mutations/{pos}"))
    }

    /// The mutation at `path` once its delivery waits for no answer.
    async fn answered(&self, path: &str) -> Value {
        let engine = self.n.app.engine();
        let _polls = engine.start();
        until("the answer", async || {
            engine.deliver(self.t).await.expect("deliver");
            let (_, v) = get(&self.api, &self.read, path).await;
            (v["state"] != "sent").then_some(v)
        })
        .await
    }
}

/// The answer of a task insert is lost and an ingest brings the task in as
/// an entity of its own, which is edited or deleted before the insert is
/// located (by content: Google names tasks itself): the change waits for
/// that, so the task is not inserted again.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_task_whose_insert_answer_is_lost_makes_no_second_task() {
    for op in ["update", "delete"] {
        let w = Todo::start().await;
        let Todo { n, api, read, .. } = &w;
        let engine = n.app.engine();

        n.google.lose_answers(Endpoint::TasksInsert, 1);
        n.google
            .fail(Endpoint::TasksList, Fault::backend_error(), u32::MAX);
        let (ours, create) = w.buy_milk().await;
        let (_, v) = get(api, read, &create).await;
        assert_eq!(n.google.tasks(&w.list).len(), 1, "inserted: {v}");
        assert_eq!(v["state"], "sent", "{v}");

        n.google.clear_faults();
        let polls = engine.start();
        let echo = until("the task ingested as another entity", async || {
            let (_, v) = get(api, read, "/v1/entities?kind=task").await;
            let mut all = v["entities"].as_array()?.iter();
            all.find(|e| e["id"] != *ours).cloned()
        })
        .await;
        drop(polls);
        let mut body = json!({ "op": op, "kind": "task", "entity": echo["id"],
                               "base_rev": echo["rev"] });
        if op == "update" {
            body["patch"] = json!({ "title": "buy bread" });
        }
        // The change would reach Google long before the search answers.
        let slow = Duration::from_secs(1);
        n.google
            .set_endpoint_latency(Endpoint::TasksList, slow, Duration::ZERO);
        let (_, v) = post(api, &w.admin, Some("change"), "", &body).await;
        let change = format!("/v1/mutations/{}", v["position"].as_str().expect("pos"));
        w.queued(&v).await;
        engine.deliver(w.t).await.expect("deliver");
        for m in [&create, &change] {
            let (_, v) = get(api, read, m).await;
            assert_eq!(v["state"], "synced", "{op}: {v}");
        }
        let tasks = n.google.tasks(&w.list);
        assert_eq!(tasks.len(), 1, "{op}: {tasks:?}");
        let (_, e) = get(api, read, &format!("/v1/entities/{ours}")).await;
        if op == "update" {
            assert_eq!(tasks[0]["title"], "buy bread");
            assert_eq!(e["canonical"]["title"], "buy bread", "{e}");
        } else {
            assert_eq!(tasks[0]["deleted"], true, "{tasks:?}");
        }
    }
}

/// Before the insert with the lost answer is located, the list holds a task
/// the node does not know: ours, changed in Google's app, or somebody
/// else's while ours never arrived. It is not sent again; the application
/// says which it is, and neither answer loses or doubles a task.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_task_insert_beside_an_unknown_task_is_left_to_the_application() {
    for mine in [true, false] {
        let w = Todo::start().await;
        let Todo { n, api, read, .. } = &w;
        let engine = n.app.engine();
        if mine {
            n.google.lose_answers(Endpoint::TasksInsert, 1);
        } else {
            n.google
                .fail(Endpoint::TasksInsert, Fault::backend_error(), 1);
        }
        n.google
            .fail(Endpoint::TasksList, Fault::backend_error(), u32::MAX);
        let (ours, create) = w.buy_milk().await;
        let (_, v) = get(api, read, &create).await;
        assert_eq!(v["state"], "sent", "{v}");
        let mut task = json!({ "title": "bread" });
        if mine {
            task["id"] = n.google.tasks(&w.list)[0]["id"].clone();
        }
        let unknown = n.google.put_task(&w.list, task);
        assert_eq!(n.google.tasks(&w.list).len(), 1);
        n.google.clear_faults();

        let v = w.answered(&create).await;
        assert_eq!(v["state"], "uncertain", "{v}");
        assert_eq!(v["deliveries"][0]["candidates"], json!([unknown]), "{v}");
        assert_eq!(n.google.tasks(&w.list).len(), 1, "not sent again");

        let answer = if mine {
            json!({ "action": "adopt", "candidate": unknown })
        } else {
            json!({ "action": "resend" })
        };
        let resolve = format!("{create}/resolve");
        let (s, v) = api
            .call("POST", &resolve, Some(&w.admin), Some(answer))
            .await
            .expect("resolve");
        assert_eq!(s, 200, "{v}");
        let titles = if mine {
            vec!["bread"]
        } else {
            vec!["bread", "buy milk"]
        };
        let _polls = engine.start();
        until("one entity per task", async || {
            engine.deliver(w.t).await.expect("deliver");
            let (_, m) = get(api, read, &create).await;
            let (_, v) = get(api, read, "/v1/entities?kind=task").await;
            let mut all: Vec<_> = v["entities"]
                .as_array()?
                .iter()
                .map(|e| e["canonical"]["title"].as_str().unwrap_or_default())
                .collect();
            all.sort_unstable();
            (m["state"] == "synced" && all == titles).then_some(())
        })
        .await;
        let mut at_google: Vec<_> = n.google.tasks(&w.list);
        at_google.retain(|t| t["deleted"] != true);
        assert_eq!(at_google.len(), titles.len(), "{at_google:?}");
        let (_, e) = get(api, read, &format!("/v1/entities/{ours}")).await;
        assert_eq!(e["canonical"]["title"], *titles.last().unwrap(), "{e}");
    }
}

/// The answer of a task insert is lost and the user deletes the task in
/// Google's app before it is located: the question says that it is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_candidate_of_a_lost_task_insert_is_marked() {
    let w = Todo::start().await;
    let n = &w.n;
    n.google.lose_answers(Endpoint::TasksInsert, 1);
    n.google
        .fail(Endpoint::TasksList, Fault::backend_error(), u32::MAX);
    let (_, create) = w.buy_milk().await;
    let task = n.google.tasks(&w.list)[0]["id"].clone();
    n.google
        .delete_task(&w.list, task.as_str().expect("task id"));
    n.google.clear_faults();
    let v = w.answered(&create).await;
    assert_eq!(v["state"], "uncertain", "{v}");
    let d = &v["deliveries"][0];
    assert_eq!(d["candidates"], json!([task]), "{v}");
    assert_eq!(d["deleted_candidates"], json!([task]), "{v}");
    assert_eq!(n.google.tasks(&w.list).len(), 1, "not sent again");
}

/// The answer of a task insert is lost and the user deletes the whole list:
/// nothing is left to ask about, the delivery fails for the list.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_task_insert_into_a_deleted_list_fails_for_the_list() {
    let w = Todo::start().await;
    let Todo { n, api, read, .. } = &w;
    n.google.lose_answers(Endpoint::TasksInsert, 1);
    n.google
        .fail(Endpoint::TasksList, Fault::backend_error(), u32::MAX);
    let (_, create) = w.buy_milk().await;
    n.google.delete_task_list(&w.list);
    n.google.clear_faults();
    let v = w.answered(&create).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(v["deliveries"][0]["reason"], "collection_gone", "{v}");
    let (_, c) = get(api, read, "/v1/collections").await;
    assert!(!c.to_string().contains(&w.list), "{c}");
}

/// The entity of the event titled `title`, once ingested.
async fn entity_titled(w: &World, title: &str) -> String {
    until("the ingested event", async || {
        let range = "/v1/entities?kind=event&from=2026-12-01T00:00:00Z&to=2026-12-31T00:00:00Z";
        let (_, v) = get(&w.api, &w.read, range).await;
        v["occurrences"]
            .as_array()?
            .iter()
            .find(|o| o["canonical"]["title"] == title)
            .map(|o| o["entity"].as_str().expect("entity").to_owned())
    })
    .await
}

/// Plan 5.5, K8: the invitee writes its own reply only; the organizer's
/// move of the meeting resets every reply at Google (T9) and the entity
/// takes that over without a conflict.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_own_reply_is_written_and_a_move_resets_the_others() {
    let w = World::start(google::Config::default(), &[]).await;
    let cal = w.fake.primary();
    let other = "other@example.test";
    let at =
        |h: u32| json!({ "dateTime": format!("2026-12-28T{h}:00:00Z"), "timeZone": "Etc/UTC" });
    w.fake.put_event(
        &cal,
        json!({
            "summary": "Invited", "start": at(10), "end": at(11),
            "organizer": { "email": "org@example.test" },
            "attendees": [
                { "email": cal, "self": true, "responseStatus": "needsAction" },
                { "email": other, "responseStatus": "accepted" },
            ],
        }),
    );
    let invited = entity_titled(&w, "Invited").await;
    let (_, v) = get(&w.api, &w.read, "/v1/collections").await;
    let events = v["collections"].as_array().expect("collections").iter();
    let events: Vec<_> = events.filter(|c| c["remote"]["kind"] == "event").collect();
    assert!(events.iter().all(|c| c["channel"] == "provider"), "{v}");
    let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{invited}")).await;
    let foreign = format!("participants/{other}/participationStatus");
    let body = json!({ "op": "update", "kind": "event", "entity": invited,
                       "base_rev": e["rev"], "patch": { &foreign: "declined" } });
    let (s, v) = post(&w.api, &w.admin, Some("theirs"), "", &body).await;
    assert_eq!((s, &v["error"]), (422, &json!("not_own_attendee")), "{v}");
    assert_eq!(v["fields"], json!([foreign]), "{v}");
    // Replacing the whole member is the same change.
    let mut all = e["canonical"]["participants"].clone();
    all[other]["participationStatus"] = json!("declined");
    let body = json!({ "op": "update", "kind": "event", "entity": invited,
                       "base_rev": e["rev"], "patch": { "participants": all } });
    let (s, v) = post(&w.api, &w.admin, Some("theirs-all"), "", &body).await;
    assert_eq!((s, &v["error"]), (422, &json!("not_own_attendee")), "{v}");

    // An occurrence's override answers for nobody else either.
    let over =
        json!({ "recurrenceOverrides": { "2026-12-29T10:00:00": { &foreign: "declined" } } });
    let body = json!({ "op": "update", "kind": "event", "entity": invited,
                       "base_rev": e["rev"], "patch": over });
    let (s, v) = post(&w.api, &w.admin, Some("theirs-once"), "", &body).await;
    assert_eq!((s, &v["error"]), (422, &json!("not_own_attendee")), "{v}");

    let own = json!({ format!("participants/{cal}/participationStatus"): "accepted" });
    synced_update(&w, &invited, "mine", own).await;
    // A read-back equal to what was sent is the delivery itself: one
    // revision, no incoming change on top.
    let (_, after) = get(&w.api, &w.read, &format!("/v1/entities/{invited}")).await;
    assert_eq!(
        after["rev"],
        json!(e["rev"].as_u64().expect("rev") + 1),
        "{after}"
    );
    let snap = w.fake.snapshot(&cal);
    let ev = snap
        .values()
        .find(|e| e["summary"] == "Invited")
        .expect("event");
    let replies: Vec<(&Value, &Value)> = ev["attendees"]
        .as_array()
        .expect("attendees")
        .iter()
        .map(|a| (&a["email"], &a["responseStatus"]))
        .collect();
    assert_eq!(
        replies,
        [
            (&json!(cal), &json!("accepted")),
            (&json!(other), &json!("accepted"))
        ],
        "{ev}"
    );

    // The account organizes a meeting another attendee accepted; moving it
    // sends no attendees, and Google's reset reaches the entity.
    w.fake.put_event(
        &cal,
        json!({
            "summary": "Organized", "start": at(12), "end": at(13),
            "organizer": { "email": cal, "self": true },
            "attendees": [{ "email": other, "responseStatus": "accepted" }],
        }),
    );
    let organized = entity_titled(&w, "Organized").await;
    let (_, before) = get(&w.api, &w.read, &format!("/v1/entities/{organized}")).await;
    let from = w.fake.requests().len();
    synced_update(
        &w,
        &organized,
        "move",
        json!({ "start": "2026-12-28T14:00:00" }),
    )
    .await;
    let patches: Vec<String> = w.fake.requests()[from..]
        .iter()
        .filter(|r| r.starts_with("PATCH "))
        .cloned()
        .collect();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(patches[0].contains("sendUpdates=all"), "{patches:?}");
    let (_, e) = get(&w.api, &w.read, &format!("/v1/entities/{organized}")).await;
    // The delivery and then Google's reset as an incoming change.
    let rev = before["rev"].as_u64().expect("rev");
    assert_eq!(e["rev"], json!(rev + 2), "{e}");
    assert_eq!(e["canonical"]["start"], "2026-12-28T14:00:00", "{e}");
    assert_eq!(
        e["canonical"]["participants"][other]["participationStatus"], "needs-action",
        "{e}"
    );
    let (s, v) = get(
        &w.api,
        &w.read,
        &format!("/v1/conflicts?entity={organized}"),
    )
    .await;
    assert_eq!((s, &v["conflicts"]), (200, &json!([])), "{v}");
}

/// A task created through the API reaches a DAV server (`generic`, and the
/// fake iCloud), and its update and delete follow.
async fn dav_write(profile: Profile) {
    let d = FakeDav::start(DavConfig {
        profile,
        ..DavConfig::default()
    })
    .await
    .expect("fake dav");
    let cal = d.add_collection(Kind::Calendar(&["VTODO"]), "tasks", "Tasks");
    d.add_collection(Kind::Calendar(&["VEVENT"]), "events", "Events");
    let (dav, connect) = match profile {
        Profile::Generic => (
            json!({ "allow_private": true }),
            json!({ "profile": "generic", "server_url": d.server_url(),
                    "username": "alice", "password": "secret" }),
        ),
        Profile::Icloud => (
            json!({
                "allow_private": true,
                "icloud_test_entries": {
                    "caldav": d.server_url(), "carddav": d.carddav_url(),
                    "allow_origins": [d.url(Host::CaldavPartition), d.url(Host::CarddavPartition)],
                },
            }),
            json!({ "profile": "icloud", "username": "alice", "password": "secret" }),
        ),
    };
    let n = Node::start_with(|c| c["dav"] = dav).await;
    let _engine = n.app.engine().start();
    let _delivery = n.app.engine().start_delivery();
    let api = Api {
        base: n.base.clone(),
        http: n.http.clone(),
    };
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let (read, _) = n.key(t, "read").await;
    let (s, v) = n
        .call("POST", "/v1/accounts/dav", Some(&admin), Some(connect))
        .await;
    assert_eq!(s, 200, "{v}");
    let col = collection(&api, &read, "task").await;

    // Plan 5.5: RFC 6638 support is not discovered, so nobody delivers
    // invitations and a new attendee is refused before it is accepted.
    let events = collection(&api, &read, "event").await;
    let (_, v) = get(&api, &read, "/v1/collections").await;
    let channels: Vec<&Value> = v["collections"]
        .as_array()
        .expect("collections")
        .iter()
        .map(|c| &c["channel"])
        .collect();
    assert!(channels.contains(&&json!("none")), "{v}");
    let mut meeting = event(&events, "meeting");
    meeting["patch"]["participants"] = json!({
        "x": { "email": "x@example.test", "roles": { "attendee": true } },
    });
    let (s, v) = post(&api, &admin, Some("meeting"), "", &meeting).await;
    assert_eq!(
        (s, &v["error"]),
        (422, &json!("no_scheduling_channel")),
        "{v}"
    );

    let body = json!({
        "op": "create", "kind": "task", "collection": col,
        "patch": { "uid": "dav-1@musubi.test", "title": "water plants" },
    });
    let (s, v) = post(
        &api,
        &admin,
        Some("c"),
        "?wait=primary&timeout_ms=20000",
        &body,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let puts = |d: &FakeDav| {
        d.requests()
            .iter()
            .filter(|r| r.method == "PUT" && r.path.starts_with(&cal))
            .count()
    };
    assert_eq!(puts(&d), 1);
    let entity = v["entity"].clone();
    let (_, e) = get(
        &api,
        &read,
        &format!("/v1/entities/{}", entity.as_str().expect("id")),
    )
    .await;
    assert_eq!(e["delivery"], "synced", "{e}");
    let update = json!({ "op": "update", "kind": "task", "entity": entity,
                         "base_rev": e["rev"], "patch": { "title": "water the plants" } });
    let (s, v) = post(
        &api,
        &admin,
        Some("u"),
        "?wait=all&timeout_ms=20000",
        &update,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    assert_eq!(puts(&d), 2);
    let id: EntityId = entity.as_str().expect("id").parse().expect("entity id");
    conflict_round(&n, t, id, &api, &admin, &read).await;
    assert_eq!(puts(&d), 3, "the restore is a write");
    let (_, e) = get(&api, &read, &format!("/v1/entities/{id}")).await;
    let delete = json!({ "op": "delete", "kind": "task", "entity": entity, "base_rev": e["rev"] });
    let (s, v) = post(
        &api,
        &admin,
        Some("d"),
        "?wait=all&timeout_ms=20000",
        &delete,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    assert!(
        d.requests()
            .iter()
            .any(|r| r.method == "DELETE" && r.path.starts_with(&cal)),
        "the delete reached the server"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_write_reaches_a_dav_server() {
    dav_write(Profile::Generic).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_write_reaches_the_fake_icloud() {
    dav_write(Profile::Icloud).await;
}

/// A conflict on `title` (as a merge records it) is listed, restored as a
/// new mutation that brings `water plants` back, and closed after.
async fn conflict_round(
    n: &Node,
    t: TenantId,
    entity: EntityId,
    api: &Api,
    admin: &str,
    read: &str,
) {
    let row = ConflictRow {
        entity,
        placement: None,
        field: "title".into(),
        ours: Some(serde_json::value::to_raw_value("water plants").expect("json")),
        theirs: Some(serde_json::value::to_raw_value("water the plants").expect("json")),
        base: None,
        at: jiff::Timestamp::from_second(1).expect("ts"),
        mutations: Vec::new(),
    };
    let w = ProjectionWrite {
        through: None,
        entities: Vec::new(),
        conflicts: vec![row],
        placements: Vec::new(),
    };
    n.app
        .storage()
        .open(t)
        .expect("tenant")
        .project(&w)
        .expect("conflict");
    let (s, v) = get(api, read, &format!("/v1/conflicts?entity={entity}")).await;
    assert_eq!(s, 200, "{v}");
    let c = &v["conflicts"][0];
    assert_eq!(
        (&c["field"], &c["ours"]),
        (&json!("title"), &json!("water plants")),
        "{v}"
    );
    let path = format!("/v1/conflicts/{}/resolve", c["id"].as_str().expect("id"));
    let restore = json!({ "action": "restore" });
    let (s, v) = api
        .call("POST", &path, Some(admin), Some(restore.clone()))
        .await
        .expect("call");
    assert_eq!(
        (s, &v["error"]),
        (400, &json!("missing_idempotency_key")),
        "{v}"
    );
    let resp = api
        .http
        .post(format!("{}{path}", api.base))
        .bearer_auth(admin)
        .header("Idempotency-Key", "restore")
        .json(&restore)
        .send()
        .await
        .expect("restore");
    let s = resp.status().as_u16();
    let v: Value = resp.json().await.expect("json");
    assert_eq!(s, 202, "{v}");
    let m = format!(
        "/v1/mutations/{}",
        v["mutation"].as_str().expect("mutation")
    );
    until("the restore synced", async || {
        let (_, v) = get(api, read, &m).await;
        (v["state"] == "synced").then_some(())
    })
    .await;
    let (_, e) = get(api, read, &format!("/v1/entities/{entity}")).await;
    assert_eq!(e["canonical"]["title"], "water plants", "{e}");
    let (_, v) = get(api, read, &format!("/v1/conflicts?entity={entity}")).await;
    assert_eq!(v["conflicts"], json!([]), "{v}");
    let dismiss = Some(json!({ "action": "dismiss" }));
    let (s, v) = api
        .call("POST", &path, Some(admin), dismiss)
        .await
        .expect("call");
    assert_eq!((s, &v["error"]), (409, &json!("resolved")), "{v}");

    // Removed after the retention, the closed conflict is not found.
    let mut store = n.app.storage().open(t).expect("tenant");
    let cut = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(1);
    let mut next = Some(PruneStep::default());
    while let Some(step) = next {
        next = store.prune(cut, step).expect("prune").next;
    }
    let (s, v) = api
        .call(
            "POST",
            &path,
            Some(admin),
            Some(json!({ "action": "dismiss" })),
        )
        .await
        .expect("call");
    assert_eq!((s, &v["error"]), (404, &json!("not_found")), "{v}");
}

/// A contact's name in `[given, surname]` order, which vCard `N` cannot keep,
/// is delivered; the pull of the unchanged card changes nothing, and a rename
/// at the server merged with our pending edit is no conflict on `name`.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_in_any_component_order_is_delivered_and_pulled_back_unchanged() {
    let d = FakeDav::start(DavConfig::default())
        .await
        .expect("fake dav");
    let book = d.add_collection(Kind::AddressBook, "contacts", "Contacts");
    let n = Node::start_with(|c| {
        let fast = json!({ "min": 0.3, "max": 1 });
        c["dav"] = json!({ "allow_private": true });
        c["sync"] = json!({ "active": fast, "normal": fast, "sleeping": fast });
    })
    .await;
    let _engine = n.app.engine().start();
    let delivery = n.app.engine().start_delivery();
    let api = Api {
        base: n.base.clone(),
        http: n.http.clone(),
    };
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let (read, _) = n.key(t, "read").await;
    let connect = json!({ "profile": "generic", "server_url": d.server_url(),
                          "username": "alice", "password": "secret" });
    let (s, v) = n
        .call("POST", "/v1/accounts/dav", Some(&admin), Some(connect))
        .await;
    assert_eq!(s, 200, "{v}");
    let col = collection(&api, &read, "contact").await;

    let name = json!({
        "full": "Ada Lovelace",
        "components": [{ "kind": "given", "value": "Ada" }, { "kind": "surname", "value": "Lovelace" }],
    });
    let body = json!({
        "op": "create", "kind": "contact", "collection": col,
        "patch": { "uid": "lovelace-1@musubi.test", "name": name },
    });
    let (s, v) = post(
        &api,
        &admin,
        Some("c"),
        "?wait=primary&timeout_ms=20000",
        &body,
    )
    .await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let id = v["entity"].as_str().expect("id").to_owned();
    let entity = format!("/v1/entities/{id}");
    let conflicts = format!("/v1/conflicts?entity={id}");
    let (_, before) = get(&api, &read, &entity).await;
    assert_eq!(before["canonical"]["name"], name, "{before}");

    // Two more reads of the book: the second began after the write.
    let reads = |d: &FakeDav| {
        d.requests()
            .iter()
            .filter(|r| r.method == "REPORT" && r.path.starts_with(&book))
            .count()
    };
    let pulled = async |d: &FakeDav| {
        let after = reads(d);
        until("two more reads", async || {
            (reads(d) >= after + 2).then_some(())
        })
        .await;
    };
    pulled(&d).await;
    let (_, now) = get(&api, &read, &entity).await;
    assert_eq!(now["rev"], before["rev"], "the pull is no change: {now}");
    assert_eq!(now["canonical"], before["canonical"], "{now}");
    let (_, v) = get(&api, &read, &conflicts).await;
    assert_eq!(v["conflicts"], json!([]), "{v}");

    // Our edit waits while the server renames: the pull merges the two.
    drop(delivery);
    let update = json!({ "op": "update", "kind": "contact", "entity": id,
                         "base_rev": now["rev"], "patch": { "nicknames": ["Countess"] } });
    let (s, v) = post(&api, &admin, Some("u"), "", &update).await;
    assert!(s == 200 || s == 202, "{s} {v}");
    let m = format!(
        "/v1/mutations/{}",
        v["mutation"].as_str().expect("mutation")
    );
    let path = d.objects(&book).pop().expect("the card");
    let card = d.body(&path).expect("body").replace("Ada", "Augusta");
    d.put(&book, path.strip_prefix(&book).expect("in the book"), &card);
    pulled(&d).await;
    let _delivery = n.app.engine().start_delivery();
    until("the edit synced", async || {
        let (_, v) = get(&api, &read, &m).await;
        (v["state"] == "synced").then_some(())
    })
    .await;
    let (_, v) = get(&api, &read, &conflicts).await;
    assert_eq!(v["conflicts"], json!([]), "{v}");
    let (_, e) = get(&api, &read, &entity).await;
    assert_eq!(e["canonical"]["name"]["full"], "Augusta Lovelace", "{e}");
    assert_eq!(e["canonical"]["nicknames"], json!(["Countess"]), "{e}");
}
