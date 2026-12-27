//! Our version of an occurrence that lost to the event Google has of it, and
//! the deletion of such an occurrence, through the API.

mod common;

use common::standup::{
    NOVEMBER, get, google_calendar, november, occurrences, on_23_november, post, renamed, standup,
    titles, until,
};
use common::whole::World;
use musubi_testkit::google;
use serde_json::{Value, json};

/// The open conflicts of the series `id`.
async fn conflicts(w: &World, id: &str) -> Vec<Value> {
    let v = get(&w.api, &w.read, &format!("/v1/conflicts?entity={id}")).await;
    v["conflicts"].as_array().expect("conflicts").clone()
}

/// Asks to restore our version of the conflict `row`, always with one key: the
/// status, the body and the `Retry-After`.
async fn ask(w: &World, row: &Value) -> (u16, Value, Option<u64>) {
    let cid = row["id"].as_str().expect("id");
    let url = format!("{}/v1/conflicts/{cid}/resolve", w.api.base);
    let sent = w.api.http.post(url).bearer_auth(&w.admin);
    let sent = sent.header("Idempotency-Key", "restore");
    let sent = sent.json(&json!({ "action": "restore" })).send().await;
    let sent = sent.expect("send");
    let s = sent.status().as_u16();
    let after = sent.headers().get("Retry-After");
    let after = after.map(|v| v.to_str().expect("text").parse().expect("seconds"));
    // Whoever is told to retry is told when.
    assert_eq!(after.is_some(), s == 503);
    (s, sent.json().await.expect("json"), after)
}

/// Restores our version of the only conflict of the series `id`, twice as a
/// client that lost the answer does: the first answer. The second one is that
/// the conflict is closed, and none is left.
async fn resolved(w: &World, id: &str) -> (u16, Value) {
    let rows = conflicts(w, id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (status, first, _) = ask(w, &rows[0]).await;
    let (s, v, _) = ask(w, &rows[0]).await;
    assert_eq!((s, &v["error"]), (409, &json!("resolved")), "{v}");
    assert_eq!(conflicts(w, id).await, [json!(null); 0]);
    (status, first)
}

/// The restore has to wait, however often it is asked for, and the conflict
/// keeps our version. It is told to come back in `after` seconds.
async fn waits(w: &World, id: &str, after: u64) {
    let rows = conflicts(w, id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["ours"]["title"], "Demo", "{rows:?}");
    for _ in 0..2 {
        let (s, v, told) = ask(w, &rows[0]).await;
        assert_eq!((s, &v["error"]), (503, &json!("busy")), "{v}");
        assert_eq!(told, Some(after));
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
    lost_with(google::Config::default(), theirs).await
}

/// [`lost_to`] at the Google `fake`.
async fn lost_with(fake: google::Config, theirs: impl FnOnce(&mut Value)) -> (World, String) {
    let (w, col) = google_calendar(fake).await;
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

/// The entity of the occurrence titled `title`.
async fn titled(w: &World, title: &str) -> String {
    let v = get(&w.api, &w.read, NOVEMBER).await;
    let mut all = v["occurrences"].as_array().expect("occurrences").iter();
    let own = all.find(|o| o["canonical"]["title"] == title);
    let own = &own.expect("the occurrence")["entity"];
    own.as_str().expect("entity").to_owned()
}

/// Deletes the occurrence of 23 November, an event of its own, here: its
/// entity.
async fn deleted(w: &World) -> String {
    let own = titled(w, "Theirs").await;
    delete(w, &own).await;
    own
}

/// [`deleted`], with the reads that follow Google's deletion failing with
/// `fault` `times`. The series was written after the occurrence was read,
/// which gave the occurrence a new etag (measured E2): the first deletion
/// meets a stale one (E3), and the read of the conflict brings the new one.
async fn deleted_failing(w: &World, fault: google::Fault, times: u32) -> String {
    let own = titled(w, "Theirs").await;
    let deletions = || {
        let all = w.fake.requests();
        all.iter().filter(|r| r.starts_with("DELETE ")).count()
    };
    let before = deletions();
    w.fake.hold_next(google::Endpoint::EventsDelete, 1);
    tokio::join!(delete(w, &own), async {
        until("the stale deletion", async || (deletions() > before).then_some(())).await;
        w.fake.hold_next(google::Endpoint::EventsDelete, 1);
        until("the deletion again", async || (deletions() > before + 1).then_some(())).await;
        w.fake.holding(1).await;
        w.fake.fail(google::Endpoint::EventsGet, fault, times);
        w.fake.release_next();
    });
    own
}

/// A sync brings the occurrence `own` deleted here, as Google keeps it.
async fn listed_cancelled(w: &World, own: &str) {
    let path = format!("/v1/entities/{own}");
    until("the cancelled occurrence of a sync", async || {
        let (s, v) = (w.api.call("GET", &path, Some(&w.read), None).await).expect("call");
        (s == 200 && v["canonical"]["status"] == "cancelled").then_some(())
    })
    .await;
}

/// The single events read from Google so far.
fn reads(w: &World) -> usize {
    let all = w.fake.requests();
    let single = |r: &&String| r.starts_with("GET ") && r.contains("/events/");
    all.iter().filter(single).count()
}

async fn delete(w: &World, id: &str) {
    let e = get(&w.api, &w.read, &format!("/v1/entities/{id}")).await;
    let body = json!({ "op": "delete", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": {} });
    let (s, v) = post(&w.api, &w.admin, &format!("delete {id}"), &body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
}

/// The `Retry-After` while the deletion is on its way to Google, and once only
/// a sync or the check minutes later shows what Google keeps.
const ON_ITS_WAY: u64 = 1;
const UNTIL_A_CHECK: u64 = 60;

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
        waits(&w, &id, ON_ITS_WAY).await;
        w.fake.release_next();
    });
    comes_back(&w, &id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_occurrence_that_cannot_be_read_back_is_restored_after_a_sync() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    let refused = google::Fault::insufficient_permissions();
    let own = deleted_failing(&w, refused, u32::MAX).await;
    assert_eq!(titles(&w).await, WITHOUT_23RD);
    waits(&w, &id, UNTIL_A_CHECK).await;
    w.fake.clear_faults();
    listed_cancelled(&w, &own).await;
    comes_back(&w, &id).await;
}

/// A sync that ends after the deletion with what Google had before it shows
/// nothing of what Google keeps.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_from_before_the_deletion_does_not_show_what_is_kept() {
    let paged = google::Config {
        empty_first_page: true,
        ..google::Config::default()
    };
    let (w, id) = lost_with(paged, |e| e["summary"] = json!("Theirs")).await;
    let synced = async || {
        let v = get(&w.api, &w.read, "/v1/collections").await;
        let mut all = v["collections"].as_array().expect("collections").iter();
        let events = all.find(|c| c["remote"]["kind"] == "event");
        events.expect("the calendar")["synced_at"].clone()
    };
    w.fake.clear_faults();
    until("the first sync", async || {
        (!synced().await.is_null() && w.channels_open()).then_some(())
    })
    .await;

    // The first page of a listing fixes the state that is listed, the second
    // has its items.
    let list = google::Endpoint::EventsList;
    let seconds = || {
        let all = w.fake.requests();
        all.iter().filter(|r| r.contains("pageToken=")).count()
    };
    w.fake.hold_next(list, 1);
    let cal = w.fake.primary();
    let held = w.fake.snapshot(&cal);
    let review = held.values().find(|e| e["summary"] == "Review");
    let mut review = review.expect("the occurrence").clone();
    review["location"] = json!("Room 1");
    w.fake.put_event(&cal, review);
    w.fake.holding(1).await;
    let (before, done) = (synced().await, seconds());
    w.fake.hold_next(list, 1);
    until("the second page", async || (seconds() > done).then_some(())).await;

    let refused = google::Fault::insufficient_permissions();
    let own = deleted_failing(&w, refused, 1).await;
    // The second page goes on, the next listing waits.
    w.fake.hold_next(list, 1);
    until("the end of the listing", async || {
        (synced().await != before).then_some(())
    })
    .await;
    assert_eq!(titles(&w).await, WITHOUT_23RD);
    waits(&w, &id, UNTIL_A_CHECK).await;

    w.fake.release_next();
    listed_cancelled(&w, &own).await;
    comes_back(&w, &id).await;
}

/// Only an occurrence our version of which can be restored costs a read; the
/// sync takes any other as it lists it.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_occurrence_without_a_conflict_is_not_read_back() {
    let (w, _) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    let before = reads(&w);
    let own = titled(&w, "Review").await;
    delete(&w, &own).await;
    assert_eq!(reads(&w), before);
    let want = ["Daily", "Daily", "Theirs", "Daily"];
    assert_eq!(titles(&w).await, want);
    // The read of the deletion's conflict (its etag is stale since the series
    // was written, measured E2 and E3), then the one read back.
    deleted(&w).await;
    assert_eq!(reads(&w), before + 2);

    // A deletion answers without the etag it gave the series (measured E2):
    // the sync tells by a read that it lists the series after it.
    w.fake.clear_faults();
    listed_cancelled(&w, &own).await;
    assert_eq!(reads(&w), before + 3);
    assert_eq!(titles(&w).await, ["Daily", "Daily", "Daily"]);
}

/// A listing that shows an occurrence deleted here may be from before the
/// deletion: one read tells that Google has it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_occurrence_brought_back_at_google_is_read_once() {
    let (w, _) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    let cal = w.fake.primary();
    let held = w.fake.snapshot(&cal);
    let review = held.values().find(|e| e["summary"] == "Review");
    let mut review = review.expect("the occurrence").clone();
    let own = titled(&w, "Review").await;
    delete(&w, &own).await;
    let before = reads(&w);

    review["summary"] = json!("Back");
    w.fake.put_event(&cal, review);
    w.fake.clear_faults();
    let want = ["Daily", "Back", "Daily", "Theirs", "Daily"];
    until("the occurrence again", async || {
        (titles(&w).await == want).then_some(())
    })
    .await;
    // And the series and its other occurrence, which the deletion gave an
    // etag no answer named (measured E2), once each.
    assert_eq!(reads(&w), before + 3);
}

/// The deletion is done, and nothing more goes to Google for now.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_of_the_read_back_makes_the_account_wait() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    let limited = google::Fault::rate_limited(Some(3600));
    deleted_failing(&w, limited, u32::MAX).await;
    assert_eq!(titles(&w).await, WITHOUT_23RD);
    waits(&w, &id, UNTIL_A_CHECK).await;
    w.fake.clear_faults();

    let e = get(&w.api, &w.read, &format!("/v1/entities/{id}")).await;
    let body = json!({ "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"],
        "patch": { "title": "Later" } });
    let url = format!("{}/v1/mutations?wait=primary&timeout_ms=1000", w.api.base);
    let sent = w.api.http.post(url).bearer_auth(&w.admin);
    let sent = sent.header("Idempotency-Key", "later").json(&body);
    let v: Value = (sent.send().await.expect("send").json().await).expect("json");
    assert_eq!(v["state"], "pending", "{v}");
    let held = w.fake.snapshot(&w.fake.primary());
    assert!(held.values().all(|e| e["summary"] != "Later"), "{held:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn our_version_is_lost_once_the_series_is_deleted() {
    let (w, id) = lost_to(|e| e["summary"] = json!("Theirs")).await;
    w.fake.hold_next(google::Endpoint::EventsDelete, 1);
    tokio::join!(delete(&w, &id), async {
        w.fake.holding(1).await;
        waits(&w, &id, ON_ITS_WAY).await;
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
