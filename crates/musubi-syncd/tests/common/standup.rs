//! A weekly series through the write API of a node with a Google account: its
//! occurrences and those Google has as events of their own.

use std::time::{Duration, Instant};

use musubi_testkit::google;
use musubi_testkit::harness::Api;
use serde_json::{Value, json};

use super::whole::World;

pub const WAIT: &str = "?wait=primary&timeout_ms=20000";
pub const NOVEMBER: &str =
    "/v1/entities?kind=event&from=2026-11-01T00:00:00Z&to=2026-12-05T00:00:00Z";

/// Polls `f` until it gives a value.
pub async fn until<T>(what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub async fn post(api: &Api, admin: &str, key: &str, body: &Value) -> (u16, Value) {
    let sent = api
        .http
        .post(format!("{}/v1/mutations{WAIT}", api.base))
        .bearer_auth(admin)
        .header("Idempotency-Key", key)
        .json(body)
        .send()
        .await
        .expect("send");
    let s = sent.status().as_u16();
    (s, sent.json().await.expect("json"))
}

pub async fn get(api: &Api, read: &str, path: &str) -> Value {
    let (s, v) = api.call("GET", path, Some(read), None).await.expect("call");
    assert_eq!(s, 200, "{v}");
    v
}

/// The start of each occurrence in November.
pub async fn occurrences(api: &Api, read: &str) -> Vec<String> {
    let v = get(api, read, NOVEMBER).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    all.map(|o| o["start"].as_str().expect("start").to_owned())
        .collect()
}

pub fn november(times: [&str; 5]) -> Vec<String> {
    times.map(|t| format!("2026-11-{t}:00:00Z")).into()
}

/// A node with a Google account, and the collection of its calendar.
pub async fn google_calendar(fake: google::Config) -> (World, String) {
    let w = World::start(fake, &[]).await;
    let col = until("the collection", async || {
        let v = get(&w.api, &w.read, "/v1/collections").await;
        let all = v["collections"].as_array()?;
        let c = all.iter().find(|c| c["remote"]["kind"] == "event")?;
        Some(c["id"].as_str().expect("id").to_owned())
    })
    .await;
    (w, col)
}

/// Mondays at 9:00 from 2 November at Google: the entity and its path.
pub async fn standup(w: &World, col: &str) -> (String, String) {
    let create = json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": {
            "uid": "standup@musubi.test", "title": "Standup", "start": "2026-11-02T09:00:00",
            "timeZone": "Etc/UTC", "duration": "PT30M",
            "recurrenceRules": ["FREQ=DAILY;INTERVAL=7;COUNT=5"],
        },
    });
    let (s, v) = post(&w.api, &w.admin, "create", &create).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let id = v["entity"].as_str().expect("entity").to_owned();
    let path = format!("/v1/entities/{id}");
    (id, path)
}

/// Renames the series, and its occurrences of 9 and 23 November, in one edit;
/// `between` runs once the first occurrence is written at Google and the
/// write of the second one waits.
pub async fn renamed(w: &World, id: &str, path: &str, between: impl FnOnce(Value)) -> Value {
    let e = get(&w.api, &w.read, path).await;
    let body = json!({ "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "title": "Daily", "recurrenceOverrides": {
            "2026-11-09T09:00:00": { "title": "Review" },
            "2026-11-23T09:00:00": { "title": "Demo" } } } });
    let cal = w.fake.primary();
    // No sync brings what the delivery is to find out by itself.
    let down = google::Fault::backend_error();
    w.fake.fail(google::Endpoint::EventsList, down, u32::MAX);
    w.fake.hold_next(google::Endpoint::EventsPatch, 1);
    let sent = tokio::join!(post(&w.api, &w.admin, "rename", &body), async {
        w.fake.holding(1).await;
        w.fake.hold_next(google::Endpoint::EventsPatch, 1);
        let first = until("the first occurrence at Google", async || {
            let held = w.fake.snapshot(&cal);
            held.values().find(|e| e["summary"] == "Review").cloned()
        })
        .await;
        w.fake.holding(1).await;
        between(first);
        w.fake.release_next();
    });
    let (s, v) = sent.0;
    assert_eq!(s, 200, "{v}");
    v
}

/// The titles of the occurrences in November, in order.
pub async fn titles(w: &World) -> Vec<String> {
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    all.map(|o| o["canonical"]["title"].as_str().expect("title").to_owned())
        .collect()
}

/// The changed occurrence `first` of 9 November as the one of 23 November.
pub fn on_23_november(mut first: Value) -> Value {
    let id = first["id"].as_str().expect("id");
    first["id"] = json!(id.replace("20261109", "20261123"));
    for at in ["start", "end", "originalStartTime"] {
        let day = first[at]["dateTime"].as_str().expect("a time");
        first[at]["dateTime"] = json!(day.replace("11-09T", "11-23T"));
    }
    first
}
