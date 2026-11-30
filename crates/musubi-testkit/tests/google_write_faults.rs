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
