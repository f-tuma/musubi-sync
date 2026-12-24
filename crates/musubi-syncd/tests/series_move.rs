//! A series that moves with its exceptions, through the write API: what a
//! client reads back and what the servers hold.

mod common;

use std::time::{Duration, Instant};

use common::Node;
use common::whole::World;
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Host, Kind, Profile};
use musubi_testkit::google;
use musubi_testkit::harness::Api;
use serde_json::{Value, json};

/// Mondays at 9:00 from 2 November: 9 November at 14:00, 16 November
/// cancelled by an `EXDATE`, 23 November renamed, an extra date on
/// Wednesday 11 November, the last one on 30 November.
const STANDUP: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18.0//EN\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261102T090000Z\r\n\
DTEND:20261102T093000Z\r\nRRULE:FREQ=WEEKLY;UNTIL=20261130T090000Z\r\nEXDATE:20261116T090000Z\r\n\
RDATE:20261111T090000Z\r\nSUMMARY:Standup\r\nX-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID:20261109T090000Z\r\n\
DTSTART:20261109T140000Z\r\nDTEND:20261109T143000Z\r\nSUMMARY:Standup\r\nX-KEEP:1\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID:20261123T090000Z\r\n\
DTSTART:20261123T090000Z\r\nDTEND:20261123T093000Z\r\nSUMMARY:Demo\r\nX-KEEP:2\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

const WAIT: &str = "?wait=primary&timeout_ms=20000";
const NOVEMBER: &str = "/v1/entities?kind=event&from=2026-11-01T00:00:00Z&to=2026-12-05T00:00:00Z";

/// Polls `f` until it gives a value.
async fn until<T>(what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn post(api: &Api, admin: &str, key: &str, body: &Value) -> (u16, Value) {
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

async fn get(api: &Api, read: &str, path: &str) -> Value {
    let (s, v) = api.call("GET", path, Some(read), None).await.expect("call");
    assert_eq!(s, 200, "{v}");
    v
}

/// The start of each occurrence in November.
async fn occurrences(api: &Api, read: &str) -> Vec<String> {
    let v = get(api, read, NOVEMBER).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    all.map(|o| o["start"].as_str().expect("start").to_owned())
        .collect()
}

fn november(times: [&str; 5]) -> Vec<String> {
    times.map(|t| format!("2026-11-{t}:00:00Z")).into()
}

/// The standup moves from 9:00 to 10:00: it keeps its last occurrence, and
/// each exception keeps what it is,
/// in the range a client reads, in the entity and in the server's object.
async fn a_series_moves_at(profile: Profile) {
    let d = FakeDav::start(DavConfig {
        profile,
        ..DavConfig::default()
    })
    .await
    .expect("fake dav");
    let cal = d.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    d.put(&cal, "standup.ics", STANDUP);
    let mut dav = json!({ "allow_private": true });
    let mut connect = json!({ "username": "alice", "password": "secret" });
    match profile {
        Profile::Generic => {
            connect["profile"] = json!("generic");
            connect["server_url"] = json!(d.server_url());
        }
        Profile::Icloud => {
            connect["profile"] = json!("icloud");
            dav["icloud_test_entries"] = json!({
                "caldav": d.server_url(), "carddav": d.carddav_url(),
                "allow_origins": [d.url(Host::CaldavPartition), d.url(Host::CarddavPartition)],
            });
        }
    }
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

    let before = november(["02T09", "09T14", "11T09", "23T09", "30T09"]);
    let read_back = until("the series", async || {
        Some(occurrences(&api, &read).await).filter(|o| !o.is_empty())
    })
    .await;
    assert_eq!(read_back, before);

    let v = get(&api, &read, NOVEMBER).await;
    let id = v["occurrences"][0]["entity"]
        .as_str()
        .expect("id")
        .to_owned();
    let path = format!("/v1/entities/{id}");
    let e = get(&api, &read, &path).await;
    let body = json!({
        "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "start": "2026-11-02T10:00:00" },
    });
    let (s, v) = post(&api, &admin, "move", &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    let after = november(["02T10", "09T14", "11T10", "23T10", "30T10"]);
    assert_eq!(occurrences(&api, &read).await, after);
    let e = get(&api, &read, &path).await;
    let kept = json!({
        "2026-11-09T10:00:00": { "start": "2026-11-09T14:00:00" },
        "2026-11-11T10:00:00": {},
        "2026-11-16T10:00:00": { "excluded": true },
        "2026-11-23T10:00:00": { "title": "Demo" },
    });
    assert_eq!(e["canonical"]["recurrenceOverrides"], kept, "{e}");

    let bodies = d.bodies(&cal);
    let ours = bodies.values().next().expect("the object");
    for (was, now) in [
        ("DTSTART:20261102T090000Z", "DTSTART:20261102T100000Z"),
        ("DTEND:20261102T093000Z", "DTEND:20261102T103000Z"),
        ("UNTIL=20261130T090000Z", "UNTIL=20261130T100000Z"),
        ("EXDATE:20261116T090000Z", "EXDATE:20261116T100000Z"),
        ("RDATE:20261111T090000Z", "RDATE:20261111T100000Z"),
        (
            "RECURRENCE-ID:20261109T090000Z",
            "RECURRENCE-ID:20261109T100000Z",
        ),
        (
            "RECURRENCE-ID:20261123T090000Z",
            "RECURRENCE-ID:20261123T100000Z",
        ),
        ("DTSTART:20261123T090000Z", "DTSTART:20261123T100000Z"),
        ("DTEND:20261123T093000Z", "DTEND:20261123T103000Z"),
    ] {
        assert!(STANDUP.contains(was), "{was}");
        assert!(ours.contains(now) && !ours.contains(was), "{now}\n{ours}");
    }
    for kept in [
        "DTSTART:20261109T140000Z\r\nDTEND:20261109T143000Z\r\n",
        "X-KEEP:1\r\n",
        "X-KEEP:2\r\n",
        "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n",
    ] {
        assert!(ours.contains(kept), "{kept}\n{ours}");
    }

    // The whole series is cancelled, each exception in its own component and
    // with one write. In the entity its status is the one of the series.
    let puts = d.count("PUT");
    let body = json!({
        "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "status": "cancelled" },
    });
    let (s, v) = post(&api, &admin, "cancel", &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let e = get(&api, &read, &path).await;
    assert_eq!(e["canonical"]["status"], "cancelled", "{e}");
    assert_eq!(e["canonical"]["recurrenceOverrides"], kept, "{e}");
    assert_eq!(d.count("PUT"), puts + 1);
    let bodies = d.bodies(&cal);
    let ours = bodies.values().next().expect("the object");
    assert_eq!(ours.matches("STATUS:CANCELLED\r\n").count(), 3, "{ours}");
    for kept in ["X-KEEP:1\r\n", "X-KEEP:2\r\n", "SUMMARY:Demo\r\n"] {
        assert!(ours.contains(kept), "{kept}\n{ours}");
    }

    // Confirmed again, then cancelled in one patch with a move.
    let mut e = e;
    for (key, patch, cancelled) in [
        ("confirm", json!({ "status": "confirmed" }), 0),
        (
            "both",
            json!({ "status": "cancelled", "start": "2026-11-02T11:00:00" }),
            3,
        ),
    ] {
        let body = json!({
            "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
            "patch": patch,
        });
        let (s, v) = post(&api, &admin, key, &body).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{key} {v}");
        e = get(&api, &read, &path).await;
        let bodies = d.bodies(&cal);
        let ours = bodies.values().next().expect("the object");
        let marked = ours.matches("STATUS:CANCELLED\r\n").count();
        assert_eq!(marked, cancelled, "{key}\n{ours}");
        for kept in ["X-KEEP:1\r\n", "X-KEEP:2\r\n", "SUMMARY:Demo\r\n"] {
            assert!(ours.contains(kept), "{key} {kept}\n{ours}");
        }
        assert_eq!(ours.matches("EXDATE").count(), 1, "{key}\n{ours}");
    }
    let kept = json!({
        "2026-11-09T11:00:00": { "start": "2026-11-09T14:00:00" },
        "2026-11-11T11:00:00": {},
        "2026-11-16T11:00:00": { "excluded": true },
        "2026-11-23T11:00:00": { "title": "Demo" },
    });
    assert_eq!(e["canonical"]["recurrenceOverrides"], kept, "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_series_moves_with_its_exceptions_at_a_dav_server() {
    a_series_moves_at(Profile::Generic).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_series_moves_with_its_exceptions_at_the_fake_icloud() {
    a_series_moves_at(Profile::Icloud).await;
}

/// A node with a Google account, and the collection of its calendar.
async fn google_calendar() -> (World, String) {
    let w = World::start(google::Config::default(), &[]).await;
    let col = until("the collection", async || {
        let v = get(&w.api, &w.read, "/v1/collections").await;
        let all = v["collections"].as_array()?;
        let c = all.iter().find(|c| c["remote"]["kind"] == "event")?;
        Some(c["id"].as_str().expect("id").to_owned())
    })
    .await;
    (w, col)
}

/// What Google does with the exceptions of a series that moves or repeats
/// by another rule is not measured: the edit is refused before anything is sent, with the members
/// that say why, and other edits of the series go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_google_series_with_a_changed_occurrence_does_not_move() {
    let (w, col) = google_calendar().await;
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
    let update = async |key: &str, patch: Value| {
        let e = get(&w.api, &w.read, &format!("/v1/entities/{id}")).await;
        let body = json!({ "op": "update", "kind": "event", "entity": id,
                           "base_rev": e["rev"], "patch": patch });
        post(&w.api, &w.admin, key, &body).await
    };
    let demo = json!({ "recurrenceOverrides": { "2026-11-23T09:00:00": { "title": "Demo" } } });
    let (s, v) = update("demo", demo).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    let cal = w.fake.primary();
    let held = w.fake.snapshot(&cal);
    let (s, v) = update("move", json!({ "start": "2026-11-02T10:00:00" })).await;
    assert_eq!((s, &v["error"]), (422, &json!("unsupported_field")), "{v}");
    assert_eq!(v["fields"], json!(["start", "recurrenceOverrides"]), "{v}");
    // Under each of these rules the 4th occurrence is still there.
    for (key, rule) in [
        ("fewer", "FREQ=DAILY;INTERVAL=7;COUNT=4"),
        ("endless", "FREQ=DAILY;INTERVAL=7"),
    ] {
        let (s, v) = update(key, json!({ "recurrenceRules": [rule] })).await;
        assert_eq!((s, &v["error"]), (422, &json!("unsupported_field")), "{v}");
        let fields = json!(["recurrenceRules", "recurrenceOverrides"]);
        assert_eq!(v["fields"], fields, "{v}");
    }
    assert_eq!(w.fake.snapshot(&cal), held, "nothing was sent");
    let (s, v) = update("rename", json!({ "title": "Daily" })).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
}

/// An extra date of a Google series is an occurrence as any other: changed,
/// it becomes an event of its own, though the `RDATE` stays in the series.
#[tokio::test(flavor = "multi_thread")]
async fn an_extra_date_of_a_google_series_is_renamed() {
    let (w, col) = google_calendar().await;
    let create = json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": {
            "uid": "standup@musubi.test", "title": "Standup", "start": "2026-11-02T09:00:00",
            "timeZone": "Etc/UTC", "duration": "PT30M",
            "recurrenceRules": ["FREQ=DAILY;INTERVAL=7;COUNT=5"],
            "recurrenceOverrides": { "2026-11-11T09:00:00": {} },
        },
    });
    let (s, v) = post(&w.api, &w.admin, "create", &create).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let id = v["entity"].as_str().expect("entity").to_owned();
    let e = get(&w.api, &w.read, &format!("/v1/entities/{id}")).await;
    let body = json!({ "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "recurrenceOverrides/2026-11-11T09:00:00/title": "Demo" } });
    let (s, v) = post(&w.api, &w.admin, "rename", &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    let day: Vec<&Value> = all
        .filter(|o| o["start"] == "2026-11-11T09:00:00Z")
        .collect();
    assert_eq!(day.len(), 1, "{v}");
    assert!(day[0].to_string().contains("Demo"), "{}", day[0]);
    let held = w.fake.snapshot(&w.fake.primary());
    let renamed = held.values().filter(|e| e["summary"] == "Demo").count();
    assert_eq!((held.len(), renamed), (2, 1), "{held:#?}");
}

/// Google does not let the changed occurrence be read after the write: it
/// shows once, in the series, until a sync lists its event, and once then too.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_occurrence_that_cannot_be_read_shows_once_until_a_sync_lists_it() {
    let (w, col) = google_calendar().await;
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
    let e = get(&w.api, &w.read, &path).await;
    let body = json!({ "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "title": "Daily",
                   "recurrenceOverrides": { "2026-11-23T09:00:00": { "title": "Demo" } } } });
    let mondays = november(["02T09", "09T09", "16T09", "23T09", "30T09"]);

    // No sync lists the occurrence, and from its write on nothing reads it.
    let cal = w.fake.primary();
    let refused = google::Fault::insufficient_permissions();
    let down = google::Fault::backend_error();
    w.fake.fail(google::Endpoint::EventsList, down, u32::MAX);
    w.fake.hold_next(google::Endpoint::EventsPatch, 1);
    let sent = tokio::join!(post(&w.api, &w.admin, "demo", &body), async {
        w.fake.holding(1).await;
        w.fake.hold_next(google::Endpoint::EventsPatch, 1);
        until("the changed occurrence at Google", async || {
            let held = w.fake.snapshot(&cal);
            held.values().any(|e| e["summary"] == "Demo").then_some(())
        })
        .await;
        w.fake.holding(1).await;
        w.fake.fail(google::Endpoint::EventsGet, refused, u32::MAX);
        w.fake.release_next();
    });
    let (s, v) = sent.0;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    assert_eq!(occurrences(&w.api, &w.read).await, mondays);
    let e = get(&w.api, &w.read, &path).await;
    let own = json!({ "2026-11-23T09:00:00": { "title": "Demo" } });
    assert_eq!(e["canonical"]["recurrenceOverrides"], own, "{e}");

    w.fake.clear_faults();
    until("the hand-over to the listed event", async || {
        // Never twice, in between either.
        assert_eq!(occurrences(&w.api, &w.read).await, mondays);
        let e = get(&w.api, &w.read, &path).await;
        let left = e["canonical"].get("recurrenceOverrides").is_none();
        left.then_some(())
    })
    .await;
    assert_eq!(occurrences(&w.api, &w.read).await, mondays);
    let v = get(&w.api, &w.read, NOVEMBER).await;
    assert_eq!(v.to_string().matches("\"Demo\"").count(), 1, "{v}");
}

/// Mondays at 9:00 from 2 November at Google: the entity and its path.
async fn standup(w: &World, col: &str) -> (String, String) {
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
async fn renamed(w: &World, id: &str, path: &str, between: impl FnOnce(Value)) -> Value {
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
async fn titles(w: &World) -> Vec<String> {
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    all.map(|o| o["canonical"]["title"].as_str().expect("title").to_owned())
        .collect()
}

/// The changed occurrence `first` of 9 November as the one of 23 November.
fn on_23_november(mut first: Value) -> Value {
    let id = first["id"].as_str().expect("id");
    first["id"] = json!(id.replace("20261109", "20261123"));
    for at in ["start", "end", "originalStartTime"] {
        let day = first[at]["dateTime"].as_str().expect("a time");
        first[at]["dateTime"] = json!(day.replace("11-09T", "11-23T"));
    }
    first
}

/// Someone changes an occurrence at Google between two writes of our edit:
/// their event stands, ours of it is a conflict, and the rest of the edit is
/// delivered.
#[tokio::test(flavor = "multi_thread")]
async fn an_occurrence_edited_at_google_between_two_writes_is_a_conflict() {
    let (w, col) = google_calendar().await;
    let (id, path) = standup(&w, &col).await;
    let cal = w.fake.primary();
    let v = renamed(&w, &id, &path, |first| {
        let mut theirs = on_23_november(first);
        theirs["summary"] = json!("Theirs");
        w.fake.put_event(&cal, theirs);
    })
    .await;
    assert_eq!(v["state"], "synced", "{v}");

    let held = w.fake.snapshot(&cal);
    let mut at_google: Vec<&str> = held
        .values()
        .filter_map(|e| e["summary"].as_str())
        .collect();
    at_google.sort_unstable();
    assert_eq!(at_google, ["Daily", "Review", "Theirs"], "{held:#?}");
    let mondays = november(["02T09", "09T09", "16T09", "23T09", "30T09"]);
    assert_eq!(occurrences(&w.api, &w.read).await, mondays);
    let want = ["Daily", "Review", "Daily", "Theirs", "Daily"];
    assert_eq!(titles(&w).await, want);
    let v = get(&w.api, &w.read, &format!("/v1/conflicts?entity={id}")).await;
    let rows = v["conflicts"].as_array().expect("conflicts");
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(
        rows[0]["field"], "recurrenceOverrides/2026-11-23T09:00:00",
        "{v}"
    );
    assert_eq!(rows[0]["ours"], json!({ "title": "Demo" }), "{v}");
    assert_eq!(rows[0]["theirs"]["title"], "Theirs", "{v}");
}

/// The same with the occurrence cancelled at Google: it stays cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn an_occurrence_cancelled_at_google_between_two_writes_stays_cancelled() {
    let (w, col) = google_calendar().await;
    let (id, path) = standup(&w, &col).await;
    let cal = w.fake.primary();
    let v = renamed(&w, &id, &path, |first| {
        let mut theirs = on_23_november(first);
        theirs["status"] = json!("cancelled");
        w.fake.put_event(&cal, theirs);
    })
    .await;
    assert_eq!(v["state"], "synced", "{v}");
    let held = w.fake.snapshot(&cal);
    let cancelled = held.values().filter(|e| e["status"] == "cancelled").count();
    assert_eq!((held.len(), cancelled), (3, 1), "{held:#?}");
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let on_23rd = |o: &&Value| o["start"] == "2026-11-23T09:00:00Z";
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    let live = |o: &&Value| o["canonical"]["status"] != "cancelled";
    assert_eq!(all.filter(on_23rd).filter(live).count(), 0, "{v}");
    let v = get(&w.api, &w.read, &format!("/v1/conflicts?entity={id}")).await;
    assert_eq!(
        v["conflicts"].as_array().expect("conflicts").len(),
        1,
        "{v}"
    );
}

/// Google refuses one occurrence of an edit for good: the edit failed, with
/// that occurrence named, and what Google took shows once.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_occurrence_is_named_and_never_reported_synced() {
    let (w, col) = google_calendar().await;
    let (id, path) = standup(&w, &col).await;
    let v = renamed(&w, &id, &path, |_| {
        let refused = google::Fault {
            status: 400,
            reason: "invalid",
            message: "Invalid value",
            ..google::Fault::forbidden()
        };
        w.fake
            .fail(google::Endpoint::EventsPatch, refused, u32::MAX);
    })
    .await;
    assert_eq!(v["state"], "failed", "{v}");
    assert!(
        v.to_string().contains("occurrence 2026-11-23T09:00:00: "),
        "{v}"
    );
    let mondays = november(["02T09", "09T09", "16T09", "23T09", "30T09"]);
    assert_eq!(occurrences(&w.api, &w.read).await, mondays);
    let want = ["Standup", "Review", "Standup", "Standup", "Standup"];
    assert_eq!(titles(&w).await, want);
}

/// The open conflicts of the series `id`.
async fn conflicts(w: &World, id: &str) -> Vec<Value> {
    let v = get(&w.api, &w.read, &format!("/v1/conflicts?entity={id}")).await;
    v["conflicts"].as_array().expect("conflicts").clone()
}

/// Asks to restore our version of the conflict `row`, always with one key.
async fn ask(w: &World, row: &Value) -> (u16, Value) {
    let cid = row["id"].as_str().expect("id");
    let url = format!("{}/v1/conflicts/{cid}/resolve", w.api.base);
    let sent = w.api.http.post(url).bearer_auth(&w.admin);
    let sent = sent.header("Idempotency-Key", "restore");
    let sent = sent.json(&json!({ "action": "restore" })).send().await;
    let sent = sent.expect("send");
    let s = sent.status().as_u16();
    // Whoever is told to retry is told when.
    assert_eq!(sent.headers().contains_key("Retry-After"), s == 503);
    (s, sent.json().await.expect("json"))
}

/// Restores our version of the only conflict of the series `id`, twice as a
/// client that lost the answer does: the first answer. The second one is that
/// the conflict is closed, and none is left.
async fn resolved(w: &World, id: &str) -> (u16, Value) {
    let rows = conflicts(w, id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let first = ask(w, &rows[0]).await;
    let (s, v) = ask(w, &rows[0]).await;
    assert_eq!((s, &v["error"]), (409, &json!("resolved")), "{v}");
    assert_eq!(conflicts(w, id).await, [json!(null); 0]);
    first
}

/// The restore has to wait, however often it is asked for, and the conflict
/// keeps our version.
async fn waits(w: &World, id: &str) {
    let rows = conflicts(w, id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["ours"]["title"], "Demo", "{rows:?}");
    for _ in 0..2 {
        let (s, v) = ask(w, &rows[0]).await;
        assert_eq!((s, &v["error"]), (503, &json!("busy")), "{v}");
        assert_eq!(conflicts(w, id).await, rows);
    }
}

/// Nothing can bring our version back: one answer says so and ends the
/// conflict.
async fn is_lost(w: &World, id: &str) {
    let (s, v) = resolved(w, id).await;
    assert_eq!((s, &v["error"]), (422, &json!("not_restorable")), "{v}");
}

/// [`resolved`], and what it accepted reaches Google with no new conflict.
async fn restore(w: &World, id: &str) {
    let (s, v) = resolved(w, id).await;
    assert_eq!(s, 202, "{v}");
    let mutation = v["mutation"].as_str().expect("mutation").to_owned();
    let path = format!("/v1/mutations/{mutation}");
    let ended = |v: &Value| v["state"] != "pending" && v["state"] != "sent";
    let v = until("the end of the restore", async || {
        Some(get(&w.api, &w.read, &path).await).filter(ended)
    })
    .await;
    assert_eq!(v["state"], "synced", "{v}");
    assert_eq!(conflicts(w, id).await, [json!(null); 0]);
}

/// The standup whose occurrence of 23 November is an event of Google that
/// `theirs` made, and ours of it a conflict: the series.
async fn lost_to(theirs: impl FnOnce(&mut Value)) -> (World, String) {
    let (w, col) = google_calendar().await;
    let (id, path) = standup(&w, &col).await;
    let cal = w.fake.primary();
    renamed(&w, &id, &path, |first| {
        let mut event = on_23_november(first);
        theirs(&mut event);
        w.fake.put_event(&cal, event);
    })
    .await;
    (w, id)
}

/// Our version of an occurrence comes back whole, whatever `theirs` made of
/// the event Google keeps for it.
async fn restored_over(theirs: impl FnOnce(&mut Value)) {
    let (w, id) = lost_to(theirs).await;
    comes_back(&w, &id).await;
}

/// The event of the occurrence is ours again once restored, and it is the
/// only one of its day.
async fn comes_back(w: &World, id: &str) {
    restore(w, id).await;
    let held = w.fake.snapshot(&w.fake.primary());
    assert_eq!(held.len(), 3, "{held:#?}");
    let ours: Vec<&Value> = held.values().filter(|e| e["summary"] == "Demo").collect();
    assert_eq!(ours.len(), 1, "{held:#?}");
    assert_eq!(ours[0]["status"], "confirmed", "{held:#?}");
    assert!(ours[0].get("description").is_none(), "{held:#?}");
    let mondays = november(["02T09", "09T09", "16T09", "23T09", "30T09"]);
    assert_eq!(occurrences(&w.api, &w.read).await, mondays);
    let want = ["Daily", "Review", "Daily", "Demo", "Daily"];
    assert_eq!(titles(w).await, want);
}

/// Deletes the occurrence of 23 November, an event of its own, here.
async fn deleted(w: &World) {
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let mut all = v["occurrences"].as_array().expect("occurrences").iter();
    let own = all.find(|o| o["canonical"]["title"] == "Theirs");
    let own = &own.expect("their occurrence")["entity"];
    delete(w, own.as_str().expect("entity")).await;
}

async fn delete(w: &World, id: &str) {
    let e = get(&w.api, &w.read, &format!("/v1/entities/{id}")).await;
    let body = json!({ "op": "delete", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": {} });
    let (s, v) = post(&w.api, &w.admin, "delete", &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
}

const WITHOUT_23RD: [&str; 4] = ["Daily", "Review", "Daily", "Daily"];

#[tokio::test(flavor = "multi_thread")]
async fn our_version_of_an_occurrence_deleted_here_is_restored() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    deleted(&w).await;
    // Not even until the next sync does the series show the day again.
    assert_eq!(titles(&w).await, WITHOUT_23RD);
    comes_back(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_during_the_deletion_of_the_occurrence_works_after_it() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    w.fake.hold_next(google::Endpoint::EventsDelete, 1);
    tokio::join!(deleted(&w), async {
        w.fake.holding(1).await;
        waits(&w, &id).await;
        w.fake.release_next();
    });
    comes_back(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_occurrence_that_cannot_be_read_back_is_restored_after_a_sync() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    let refused = google::Fault::insufficient_permissions();
    w.fake.fail(google::Endpoint::EventsGet, refused, u32::MAX);
    deleted(&w).await;
    waits(&w, &id).await;
    w.fake.clear_faults();
    until("the cancelled occurrence of a sync", async || {
        (titles(&w).await == WITHOUT_23RD).then_some(())
    })
    .await;
    comes_back(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_is_lost_once_the_series_is_deleted() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    w.fake.hold_next(google::Endpoint::EventsDelete, 1);
    tokio::join!(delete(&w, &id), async {
        w.fake.holding(1).await;
        waits(&w, &id).await;
        w.fake.release_next();
    });
    is_lost(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_is_lost_once_the_series_ends_before_the_occurrence() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    deleted(&w).await;
    let cal = w.fake.primary();
    let held = w.fake.snapshot(&cal);
    let series = held.values().find(|e| e.get("recurrence").is_some());
    let mut series = series.expect("the series").clone();
    series["recurrence"] = json!(["RRULE:FREQ=DAILY;INTERVAL=7;COUNT=3"]);
    w.fake.put_event(&cal, series);
    w.fake.clear_faults();
    until("the shorter series", async || {
        (titles(&w).await == ["Daily", "Review", "Daily"]).then_some(())
    })
    .await;
    is_lost(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_of_an_occurrence_renamed_at_google_is_restored() {
    restored_over(|e| e["summary"] = json!("Theirs")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_of_an_occurrence_moved_at_google_is_restored() {
    restored_over(|e| {
        e["description"] = json!("Moved");
        for at in ["start", "end"] {
            let time = e[at]["dateTime"].as_str().expect("a time");
            e[at]["dateTime"] = json!(time.replace("T09:", "T15:"));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_of_an_occurrence_cancelled_at_google_is_restored() {
    restored_over(|e| e["status"] = json!("cancelled")).await;
}
