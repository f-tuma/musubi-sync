//! Response shapes of the fake Google's write faults (plan 8, K10): a
//! validator made stale by a concurrent version, a client id the server
//! finds taken, and faults on every write endpoint.

mod common;

use common::{post_json, write};
use musubi_testkit::google::{Config, Endpoint, FakeGoogle, Fault};
use serde_json::{Value, json};

async fn start() -> FakeGoogle {
    FakeGoogle::start(Config::default()).await.expect("start")
}

fn event(id: &str) -> Value {
    json!({ "id": id, "start": { "date": "2026-12-01" }, "end": { "date": "2026-12-02" } })
}

#[tokio::test]
async fn a_stale_validator_answers_412_after_a_concurrent_version() {
    let g = start().await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    let made = post_json(&events, &t, &event("abcde12345")).await;
    let etag = made.json["etag"].as_str().expect("etag").to_owned();
    g.stale_validators(Endpoint::EventsPatch, json!({ "description": "Theirs" }), 1);
    let one = format!("{events}/abcde12345");
    let r = write(
        "PATCH",
        &one,
        &t,
        &etag,
        Some(&json!({ "summary": "Ours" })),
    )
    .await;
    assert_eq!(r.status, 412);
    assert_eq!(
        r.json["error"]["errors"][0]["reason"], "failedPrecondition",
        "as T13 recorded"
    );
    let now = &g.snapshot("primary")["abcde12345"];
    assert_eq!(
        now["description"], "Theirs",
        "the concurrent version is stored"
    );
    assert_ne!(now["etag"], etag.as_str(), "as a new version");
    assert_ne!(now["summary"], "Ours");
    // Worn off: the current validator passes.
    let etag = now["etag"].as_str().expect("etag").to_owned();
    let r = write(
        "PATCH",
        &one,
        &t,
        &etag,
        Some(&json!({ "summary": "Ours" })),
    )
    .await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn a_stale_contact_etag_is_400_failed_precondition() {
    let g = start().await;
    let t = g.access_token();
    let name = g.put_contact(json!({ "names": [{ "givenName": "A" }] }));
    let etag = g
        .contacts()
        .into_iter()
        .find(|c| c["resourceName"] == name.as_str())
        .and_then(|c| c["etag"].as_str().map(str::to_owned))
        .expect("etag");
    let change = json!({ "nicknames": [{ "value": "Theirs" }] });
    g.stale_validators(Endpoint::PeopleUpdate, change, 1);
    let url = format!(
        "{}/{name}:updateContact?updatePersonFields=names",
        g.people_api()
    );
    let body = json!({ "etag": etag, "names": [{ "givenName": "B" }] });
    let r = write("PATCH", &url, &t, "*", Some(&body)).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json["error"]["status"], "FAILED_PRECONDITION");
    let now = g
        .contacts()
        .into_iter()
        .find(|c| c["resourceName"] == name.as_str())
        .expect("contact");
    assert_eq!(now["nicknames"][0]["value"], "Theirs");
}

/// Live Google (K11 8.1): `id` and `iCalUID` each alone, never together.
#[tokio::test]
async fn a_client_id_next_to_an_ical_uid_is_400_invalid() {
    let g = start().await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    let mut both = event("abcde12345");
    both["iCalUID"] = json!("u@example.com");
    let r = post_json(&events, &t, &both).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json["error"]["errors"][0]["reason"], "invalid");
    assert_eq!(r.json["error"]["message"], "Invalid resource id value.");
    assert!(g.snapshot("primary").is_empty());
    let r = post_json(&events, &t, &event("abcde12345")).await;
    assert_eq!(r.status, 200);
    let mut only = event("abcde12345");
    only.as_object_mut().unwrap().remove("id");
    only["iCalUID"] = json!("u@example.com");
    let r = post_json(&events, &t, &only).await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn an_occupied_id_answers_409_duplicate_with_other_content() {
    let g = start().await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    g.occupy_ids(1);
    let r = post_json(&events, &t, &event("abcde12345")).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.json["error"]["errors"][0]["reason"], "duplicate");
    assert_eq!(g.snapshot("primary")["abcde12345"]["summary"], "Occupied");
    // Worn off.
    let r = post_json(&events, &t, &event("abcde67890")).await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn tasks_insert_ignores_the_client_id() {
    let g = start().await;
    let t = g.access_token();
    let list = g.put_task_list("Tasks");
    let url = format!("{}/lists/{list}/tasks", g.tasks_api());
    let r = post_json(&url, &t, &json!({ "id": "client-chosen", "title": "A" })).await;
    assert_eq!(r.status, 200);
    let id = r.json["id"].as_str().expect("id");
    assert_ne!(id, "client-chosen", "the server names the task (T10)");
    assert_eq!(g.tasks(&list)[0]["id"], id);
}

#[tokio::test]
async fn held_writes_wait_and_reads_go_on() {
    let g = start().await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    g.hold();
    assert_eq!(common::get(&events, &t).await.status, 200, "a read passes");
    let (url, token) = (events.clone(), t.clone());
    let put =
        tokio::spawn(async move { post_json(&url, &token, &event("abcde12345")).await.status });
    g.reached(1).await;
    assert!(
        g.snapshot("primary").is_empty(),
        "held before it is handled"
    );
    g.release();
    assert_eq!(put.await.expect("join"), 200);
}

#[tokio::test]
async fn any_write_faults_writes_and_not_reads() {
    let g = start().await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    g.fail(Endpoint::AnyWrite, Fault::forbidden(), 1);
    assert_eq!(common::get(&events, &t).await.status, 200, "a read passes");
    let r = post_json(&events, &t, &event("abcde12345")).await;
    assert_eq!(r.status, 403);
    assert_eq!(
        post_json(&events, &t, &event("abcde12345")).await.status,
        200
    );
}
