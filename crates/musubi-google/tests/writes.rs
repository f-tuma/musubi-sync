//! Google writes against the fake Google server, no engine (plan K5).

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use musubi_google::{GoogleCodec, GoogleConfig, GoogleProvider, PeopleCodec, TasksCodec};
use musubi_model::capability::ConditionalWrite;
use musubi_model::provider::{Clock, Codec, Credential, Decoded};
use musubi_model::remote::{MediaType, RemoteRef, Validator};
use musubi_model::store::reserved_key;
use musubi_model::write::{
    CodecWrite, ContactPatch, EventPatch, SendUpdates, TaskPatch, WriteBase,
};
use musubi_model::{
    AccountCx, AccountId, ApplyOutcome, CollectionRef, EntityKind, Located, PlacementId, Provider,
    ProviderWrite, Raw, Rejection, RemoteKey, RemoteObject, StoreError, SyncError, WriteOp,
    WriteRequest,
};
use musubi_testkit::account_cx;
use musubi_testkit::google::{Config, Endpoint, FakeGoogle, Fault};
use secrecy::SecretString;
use serde_json::{Map, Value, json};

const CONTACTS: &str = "people/me/connections";

struct WallClock;

impl Clock for WallClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

struct Env {
    g: FakeGoogle,
    p: GoogleProvider,
    cx: AccountCx,
}

/// Accounts 1 and 2 are two tenants' accounts of one Google user, 3 is
/// another user's; the store cannot read 4.
fn user_of(a: AccountId) -> Result<String, StoreError> {
    match a.as_u128() {
        1 | 2 => Ok("ada".into()),
        3 => Ok("bea".into()),
        _ => Err(StoreError::NotFound),
    }
}

async fn env() -> Env {
    let g = FakeGoogle::start(Config::default()).await.unwrap();
    let mut google = GoogleConfig::new("client", SecretString::from("secret"));
    google.api_base = g.calendar_api().parse().unwrap();
    google.tasks_base = g.tasks_api().parse().unwrap();
    google.people_base = g.people_api().parse().unwrap();
    google.token_url = g.token_url().parse().unwrap();
    google.discover_tasks_people = true;
    let p = GoogleProvider::new(google, Arc::new(WallClock), user_of).unwrap();
    let mut cx = account_cx(AccountId::from_u128(1), Timestamp::now());
    cx.credential = Credential::Bearer(g.access_token().into());
    cx.clock = Arc::new(WallClock);
    Env { g, p, cx }
}

fn map(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("not an object"),
    }
}

fn cal() -> CollectionRef {
    CollectionRef("primary".into())
}

fn contacts() -> CollectionRef {
    CollectionRef(CONTACTS.into())
}

fn event_patch(title: &str) -> Value {
    json!({
        "uid": "u1@musubi",
        "title": title,
        "start": "2026-12-07T09:00:00",
        "timeZone": "Europe/Prague",
        "duration": "PT30M",
    })
}

fn raw_json(v: &Value) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(v).unwrap(),
    }
}

fn new_event(title: &str) -> Raw {
    GoogleCodec::encode(None, &EventPatch(map(event_patch(title)))).unwrap()
}

fn new_task(title: &str) -> Raw {
    let patch = json!({ "uid": "t", "title": title, "due": "2026-12-01T00:00:00" });
    TasksCodec::encode(None, &TaskPatch(map(patch))).unwrap()
}

fn new_contact(given: &str) -> Raw {
    let patch = json!({
        "uid": "c",
        "name": {
            "components": [{ "kind": "given", "value": given }, { "kind": "surname", "value": "Lovelace" }],
            "full": format!("{given} Lovelace"),
        },
        "emails": [{ "address": "ada@example.com", "contexts": ["private"] }],
    });
    PeopleCodec::encode(None, &ContactPatch(map(patch))).unwrap()
}

/// The reserved key the engine gives the create named `name` (plan 4.1).
fn key(name: &str) -> RemoteKey {
    let mut b = [0; 16];
    b[..name.len()].copy_from_slice(name.as_bytes());
    reserved_key(PlacementId::from_bytes(b))
}

fn create(kind: EntityKind, col: CollectionRef, name: &str, body: Raw) -> WriteRequest {
    WriteRequest::new(
        kind,
        WriteOp::create(col, key(name), body),
        Timestamp::now(),
    )
}

fn update(kind: EntityKind, base: &RemoteObject, col: CollectionRef, body: Raw) -> WriteRequest {
    let target = RemoteRef {
        collection: col,
        key: base.key.clone(),
    };
    let base = WriteBase::new(base.validator.clone(), base.raw.clone());
    WriteRequest::new(kind, WriteOp::update(target, base, body), Timestamp::now())
}

fn delete(kind: EntityKind, base: &RemoteObject, col: CollectionRef) -> WriteRequest {
    let target = RemoteRef {
        collection: col,
        key: base.key.clone(),
    };
    WriteRequest::new(
        kind,
        WriteOp::delete(target, base.validator.clone()),
        Timestamp::now(),
    )
}

fn applied(out: ApplyOutcome) -> RemoteObject {
    match out {
        ApplyOutcome::Applied {
            object: Some(o),
            refetch: false,
            ..
        } => o,
        other => panic!("expected Applied with the object, got {other:?}"),
    }
}

fn is_deleted(out: &ApplyOutcome) -> bool {
    matches!(
        out,
        ApplyOutcome::Applied {
            object: None,
            validator: None,
            refetch: false,
            ..
        }
    )
}

fn body(o: &RemoteObject) -> Value {
    serde_json::from_slice(&o.raw.body).unwrap()
}

/// The write requests to `path` the fake received.
fn writes(g: &FakeGoogle, method: &str) -> Vec<String> {
    g.requests()
        .into_iter()
        .filter(|r| r.starts_with(method))
        .collect()
}

impl Env {
    /// `call` in the turn of `cx`'s account, as the engine delivers.
    async fn in_turn<T>(
        &self,
        cx: &AccountCx,
        kind: EntityKind,
        call: impl Future<Output = T>,
    ) -> T {
        let _turn = self.p.turn(cx.account, kind).await.unwrap();
        call.await
    }

    /// `req` applied; an update the engine reads back ([`ApplyOutcome::Applied`]
    /// with `refetch`) as it reads it, at the version the answer names.
    async fn apply(&self, req: &WriteRequest) -> ApplyOutcome {
        let out = self.p.apply(&self.cx, req).await.unwrap();
        let (
            ApplyOutcome::Applied {
                object: None,
                validator,
                refetch: true,
                ..
            },
            WriteOp::Update { target, .. },
        ) = (&out, &req.op)
        else {
            return out;
        };
        let o = self
            .p
            .fetch(&self.cx, std::slice::from_ref(target))
            .await
            .unwrap();
        let o = o.into_iter().next().expect("the object read back");
        if let Some(v) = validator {
            assert_eq!(&o.validator, v, "read back at the version written");
        }
        ApplyOutcome::applied(o)
    }

    async fn locate(&self, req: &WriteRequest) -> Located {
        self.p.locate(&self.cx, req).await.unwrap()
    }
}

// --------------------------------------------------------------- Calendar

#[tokio::test]
async fn calendar_insert_patch_delete() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k1", new_event("Standup"));
    let o = applied(e.apply(&req).await);
    // The id is the reserved key, the same for the same delivery.
    assert_eq!(o.key, key("k1"));
    assert!(e.g.snapshot("primary").contains_key(&o.key.0));
    assert_eq!(body(&o)["summary"], "Standup");
    assert_eq!(body(&o)["start"]["timeZone"], "Europe/Prague");

    let base = o.raw.clone();
    let mut patch = Map::new();
    patch.insert("title".into(), json!("Retro"));
    let next = GoogleCodec::encode(Some(&base), &EventPatch(patch)).unwrap();
    let o2 = applied(
        e.apply(&update(EntityKind::Event, &o, cal(), next.clone()))
            .await,
    );
    assert_ne!(o2.validator, o.validator);
    assert_eq!(body(&o2)["summary"], "Retro");
    // Only the changed field went out.
    let patches = writes(&e.g, "PATCH");
    assert_eq!(patches.len(), 1);

    // The stale validator is a conflict, for patch and delete alike (412).
    let stale = e.apply(&update(EntityKind::Event, &o, cal(), next)).await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");
    let stale = e.apply(&delete(EntityKind::Event, &o, cal())).await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");

    let gone = e.apply(&delete(EntityKind::Event, &o2, cal())).await;
    assert!(is_deleted(&gone), "{gone:?}");
    assert_eq!(e.g.snapshot("primary")[&o.key.0]["status"], "cancelled");
    // A cancelled event is absent: the delete took effect, the create is gone.
    assert_eq!(
        e.locate(&delete(EntityKind::Event, &o2, cal())).await,
        Located::Absent
    );
    assert_eq!(e.locate(&req).await, Located::Absent);
}

#[tokio::test]
async fn calendar_lost_insert_is_located_and_taken_by_ourselves() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k1", new_event("Standup"));
    assert_eq!(e.locate(&req).await, Located::Absent);
    e.g.lose_answers(Endpoint::EventsInsert, 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    let Located::Found { object, .. } = e.locate(&req).await else {
        panic!("not found");
    };
    assert_eq!(body(&object)["summary"], "Standup");
    // A second send meets its own event: `409`, the engine compares content.
    match e.apply(&req).await {
        ApplyOutcome::KeyTaken {
            current: Some(now), ..
        } => assert_eq!(now, object),
        other => panic!("expected KeyTaken, got {other:?}"),
    }
}

#[tokio::test]
async fn calendar_collisions() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k1", new_event("Standup"));
    let id = applied(e.apply(&req).await).key;
    // Someone else's event under a derived id: `KeyTaken` with its content,
    // which the engine compares (and fails as `remote_id_collision`).
    let other = create(EntityKind::Event, cal(), "k2", new_event("Mine"));
    let other_id = musubi_google::event_id(&key("k2")).unwrap();
    e.g.put_event(
        "primary",
        json!({ "id": other_id, "summary": "Theirs", "start": { "date": "2026-12-01" }, "end": { "date": "2026-12-02" } }),
    );
    match e.apply(&other).await {
        ApplyOutcome::KeyTaken {
            current: Some(now), ..
        } => assert_eq!(body(&now)["summary"], "Theirs"),
        out => panic!("expected KeyTaken, got {out:?}"),
    }
    // A tombstone holds its id for good: a re-create with the same key is a
    // collision, never an overwrite.
    e.g.delete_event("primary", &id.0);
    let again = e.apply(&req).await;
    assert_eq!(again, ApplyOutcome::rejected(Rejection::RemoteIdCollision));
}

#[tokio::test]
async fn send_updates_is_never_none() {
    let e = env().await;
    let mut patch = event_patch("Meeting");
    patch["participants"] = json!({
        "c": { "email": "c@example.com", "roles": { "attendee": true } },
    });
    let raw = GoogleCodec::encode(None, &EventPatch(map(patch))).unwrap();
    let mut req = create(EntityKind::Event, cal(), "k1", raw);
    let o = applied(e.apply(&req).await);
    assert_eq!(body(&o)["attendees"][0]["email"], "c@example.com");
    req.send_updates = SendUpdates::ExternalOnly;
    let mut d = delete(EntityKind::Event, &o, cal());
    d.send_updates = SendUpdates::ExternalOnly;
    assert!(is_deleted(&e.apply(&d).await));
    let lines: Vec<_> =
        e.g.requests()
            .into_iter()
            .filter(|r| !r.starts_with("GET"))
            .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("sendUpdates=all"), "{lines:?}");
    assert!(lines[1].contains("sendUpdates=externalOnly"), "{lines:?}");
    assert!(lines.iter().all(|l| !l.contains("sendUpdates=none")));
}

/// A daily series of five from 2026-12-07 09:00 Prague under the client key
/// `key`, and the update that retitles its second occurrence.
async fn series_and_moved(e: &Env, key: &str) -> (RemoteObject, WriteRequest) {
    let s = series(e, key, event_patch("Daily")).await;
    let req = occurrence(
        &s,
        "2026-12-08T09:00:00",
        json!({ "title": "Moved occurrence" }),
    );
    (s, req)
}

/// A daily series of five from `patch` (its start, zone and length).
async fn series(e: &Env, key: &str, mut patch: Value) -> RemoteObject {
    patch["recurrenceRules"] = json!(["FREQ=DAILY;COUNT=5"]);
    let raw = GoogleCodec::encode(None, &EventPatch(map(patch))).unwrap();
    applied(e.apply(&create(EntityKind::Event, cal(), key, raw)).await)
}

/// The update of the series `s` that changes its occurrence `at` by `o`.
fn occurrence(s: &RemoteObject, at: &str, o: Value) -> WriteRequest {
    let over = json!({ "recurrenceOverrides": { at: o } });
    let next = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(over))).unwrap();
    update(EntityKind::Event, s, cal(), next)
}

#[tokio::test]
async fn calendar_changed_occurrence_is_its_instance() {
    let e = env().await;
    let (s, req) = series_and_moved(&e, "k1").await;
    let o = applied(e.apply(&req).await);
    // The series itself is untouched but for its etag (measured, E2); the
    // instance is its own event.
    assert_eq!(body(&o)["summary"], "Daily");
    assert_eq!(body(&o)["etag"], e.g.snapshot("primary")[&s.key.0]["etag"]);
    assert_ne!(o.validator, s.validator);
    let id = format!("{}_20261208T080000Z", s.key.0);
    // The engine hands the occurrence over to the instance's own item.
    let handed = musubi_google::exceptions(&req);
    let [(key, occurrence, wanted)] = &handed[..] else {
        panic!("{handed:?}");
    };
    assert_eq!(
        (key.0.as_str(), occurrence.as_str()),
        (id.as_str(), "2026-12-08T09:00:00")
    );
    let patches = writes(&e.g, "PATCH");
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(patches[0].contains(&id), "{patches:?}");
    let inst = &e.g.snapshot("primary")[&id];
    assert_eq!(inst["summary"], "Moved occurrence");
    assert_eq!(inst["recurringEventId"], s.key.0.as_str());
    // What the instance is to hold is told from any other content of it.
    let holds = |v: &Value| musubi_google::holds(&raw_json(v), wanted);
    assert!(holds(inst));
    for (k, v) in [("summary", "Other"), ("status", "cancelled")] {
        let mut other = inst.clone();
        other[k] = v.into();
        assert!(!holds(&other), "{k}");
    }
    assert_eq!(
        inst["originalStartTime"]["dateTime"],
        "2026-12-08T09:00:00+01:00"
    );
    assert_eq!(inst["start"]["dateTime"], "2026-12-08T09:00:00+01:00");
    // Only the change went to the instance.
    assert!(!patches[0].contains("recurrence"), "{patches:?}");
    // A resend (lost answer, merge round) finds it ours: nothing is written.
    assert_eq!(applied(e.apply(&req).await), o);
    assert_eq!(writes(&e.g, "PATCH").len(), 1);
    // A create has no instances to write yet.
    let mut patch = event_patch("Daily");
    patch["recurrenceRules"] = json!(["FREQ=DAILY;COUNT=5"]);
    patch["recurrenceOverrides"] = json!({ "2026-12-08T09:00:00": { "title": "x" } });
    assert!(GoogleCodec::encode(None, &EventPatch(map(patch))).is_err());
}

/// An instance without the series' private `musubi.uid` (decoded with
/// Google's `iCalUID`) is still the unchanged occurrence: the edit applies.
#[tokio::test]
async fn calendar_instance_without_the_private_uid_is_written() {
    let e = env().await;
    let (s, req) = series_and_moved(&e, "k1").await;
    let id = format!("{}_20261208T080000Z", s.key.0);
    let mut inst = e.g.snapshot("primary")[&s.key.0].clone();
    let o = inst.as_object_mut().unwrap();
    assert!(o.remove("extendedProperties").is_some(), "{o:?}");
    o.remove("recurrence");
    let at = json!({ "dateTime": "2026-12-08T09:00:00+01:00", "timeZone": "Europe/Prague" });
    inst["id"] = json!(id);
    inst["recurringEventId"] = json!(s.key.0);
    inst["originalStartTime"] = at.clone();
    inst["start"] = at;
    inst["end"] = json!({ "dateTime": "2026-12-08T09:30:00+01:00", "timeZone": "Europe/Prague" });
    e.g.put_event("primary", inst);
    applied(e.apply(&req).await);
    assert_eq!(e.g.snapshot("primary")[&id]["summary"], "Moved occurrence");
}

#[tokio::test]
async fn calendar_instance_ids_follow_the_original_start() {
    let e = env().await;
    // All-day: the day of the occurrence.
    let day = json!({
        "uid": "d@musubi", "title": "Day", "start": "2026-12-07T00:00:00",
        "showWithoutTime": true, "duration": "P1D",
    });
    let s = series(&e, "d", day).await;
    let out = e
        .apply(&occurrence(
            &s,
            "2026-12-09T00:00:00",
            json!({ "title": "Third" }),
        ))
        .await;
    applied(out);
    let id = format!("{}_20261209", s.key.0);
    let inst = &e.g.snapshot("primary")[&id];
    assert_eq!(inst["summary"], "Third");
    assert_eq!(inst["start"]["date"], "2026-12-09");
    // A series from summer time: its winter occurrence is an hour later in UTC.
    let summer = json!({
        "uid": "s@musubi", "title": "Late", "start": "2026-10-23T09:00:00",
        "timeZone": "Europe/Prague", "duration": "PT30M",
    });
    let s = series(&e, "s", summer).await;
    let a = occurrence(&s, "2026-10-24T09:00:00", json!({ "title": "Summer" }));
    applied(e.apply(&a).await);
    let b = occurrence(&s, "2026-10-26T09:00:00", json!({ "title": "Winter" }));
    applied(e.apply(&b).await);
    let snap = e.g.snapshot("primary");
    assert_eq!(
        snap[&format!("{}_20261024T070000Z", s.key.0)]["summary"],
        "Summer"
    );
    assert_eq!(
        snap[&format!("{}_20261026T080000Z", s.key.0)]["summary"],
        "Winter"
    );
}

/// An edit that moves nothing writes the occurrence first and the series last,
/// conditional on the etag the occurrence's write gave it (measured E2), so a
/// refused occurrence leaves the series as it is.
#[tokio::test]
async fn calendar_an_edit_that_moves_nothing_writes_its_instances_first() {
    let e = env().await;
    let s = series(&e, "k1", event_patch("Daily")).await;
    let both = json!({
        "title": "Daily 2",
        "recurrenceOverrides": { "2026-12-08T09:00:00": { "description": "Bring cake" } },
    });
    let req = |s: &RemoteObject| {
        let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(both.clone()))).unwrap();
        update(EntityKind::Event, s, cal(), raw)
    };
    let id = format!("{}_20261208T080000Z", s.key.0);
    let refused = Fault {
        status: 400,
        reason: "invalid",
        message: "Invalid value",
        ..Fault::forbidden()
    };
    e.g.fail(Endpoint::EventsPatch, refused, 1);
    let out = e.apply(&req(&s)).await;
    assert!(matches!(out, ApplyOutcome::Rejected { .. }), "{out:?}");
    assert_eq!(e.g.snapshot("primary")[&s.key.0], body(&now(&e, &s.key.0).await));
    assert_eq!(e.g.snapshot("primary")[&s.key.0]["summary"], "Daily");

    let o = applied(e.apply(&req(&s)).await);
    assert_eq!(body(&o)["summary"], "Daily 2");
    // The refused write, then the two of the resend.
    let patches = writes(&e.g, "PATCH");
    assert_eq!(patches.len(), 3, "{patches:?}");
    assert!(
        patches[1].contains(&id) && !patches[2].contains(&id),
        "{patches:?}"
    );
    // The instance has the series' change too.
    let inst = &e.g.snapshot("primary")[&id];
    assert_eq!(
        (&inst["summary"], &inst["description"]),
        (&json!("Daily 2"), &json!("Bring cake"))
    );
}

/// The event `id` as Google holds it now.
async fn now(e: &Env, id: &str) -> RemoteObject {
    let r = RemoteRef {
        collection: cal(),
        key: RemoteKey(id.into()),
    };
    e.p.fetch(&e.cx, &[r]).await.unwrap().remove(0)
}

/// The event of the changed occurrence `id` that a conflict brought.
fn instance(out: ApplyOutcome, id: &str) -> Value {
    let ApplyOutcome::Conflict {
        current: Some(o), ..
    } = out
    else {
        panic!("{out:?}");
    };
    assert_eq!(o.key.0, id);
    body(&o)
}

#[tokio::test]
async fn calendar_existing_exception_is_never_written_over() {
    let e = env().await;
    let (s, req) = series_and_moved(&e, "k1").await;
    applied(e.apply(&req).await);
    let id = format!("{}_20261208T080000Z", s.key.0);
    // Someone retitles the exception on Google; the old override comes again
    // with a change of the series (H2). The occurrence goes first, and is
    // theirs: a conflict with the series, which their write gave a new etag
    // (measured, E2), nothing written.
    let mut theirs = e.g.snapshot("primary")[&id].clone();
    theirs["summary"] = json!("Z");
    e.g.put_event("primary", theirs);
    let both = json!({
        "title": "Daily 2",
        "recurrenceOverrides": { "2026-12-08T09:00:00": { "title": "Moved occurrence" } },
    });
    let retitle = |s: &RemoteObject| {
        let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(both.clone()))).unwrap();
        update(EntityKind::Event, s, cal(), raw)
    };
    let before = writes(&e.g, "PATCH").len();
    let out = e.apply(&retitle(&s)).await;
    assert_eq!(out, ApplyOutcome::conflict(Some(now(&e, &s.key.0).await)));
    assert_eq!(writes(&e.g, "PATCH").len(), before);
    assert_eq!(e.g.snapshot("primary")[&s.key.0]["summary"], "Daily");
    // Over the series as it is: the conflict brings the exception itself,
    // and nothing is written.
    let s = now(&e, &s.key.0).await;
    assert_eq!(instance(e.apply(&retitle(&s)).await, &id)["summary"], "Z");
    assert_eq!(writes(&e.g, "PATCH").len(), before);
    let snap = e.g.snapshot("primary");
    assert_eq!(snap[&id]["summary"], "Z");
    assert_eq!(snap[&s.key.0]["summary"], "Daily");
    // An exception we never saw, and a cancelled occurrence, alike.
    let other = format!("{}_20261209T080000Z", s.key.0);
    let mut inst = snap[&id].clone();
    inst["id"] = json!(other);
    inst["originalStartTime"]["dateTime"] = json!("2026-12-09T09:00:00+01:00");
    inst["start"]["dateTime"] = json!("2026-12-09T09:00:00+01:00");
    inst["end"]["dateTime"] = json!("2026-12-09T09:30:00+01:00");
    e.g.put_event("primary", inst);
    let s = now(&e, &s.key.0).await;
    let req = occurrence(&s, "2026-12-09T09:00:00", json!({ "title": "Mine" }));
    let out = e.apply(&req).await;
    instance(out, &other);
    e.g.delete_event("primary", &id);
    let s = now(&e, &s.key.0).await;
    let out = e
        .apply(&occurrence(
            &s,
            "2026-12-08T09:00:00",
            json!({ "title": "Mine" }),
        ))
        .await;
    assert_eq!(instance(out, &id)["status"], "cancelled");
    assert_eq!(writes(&e.g, "PATCH").len(), before);
}

/// An exception made between the read of the occurrence and its write is not
/// written over either: the refused `If-Match` ends as a conflict, first with
/// the series, whose etag it changed (measured, E2), then with the exception.
#[tokio::test]
async fn calendar_an_exception_made_before_the_instance_write_is_a_conflict() {
    let e = env().await;
    let (s, req) = series_and_moved(&e, "k1").await;
    let id = format!("{}_20261208T080000Z", s.key.0);
    e.g.hold_next(Endpoint::EventsPatch, 1);
    let (out, ()) = tokio::join!(e.apply(&req), async {
        e.g.holding(1).await;
        let mut theirs = e.g.snapshot("primary")[&s.key.0].clone();
        let theirs = theirs.as_object_mut().unwrap();
        theirs.remove("recurrence");
        theirs.insert("id".into(), json!(id));
        theirs.insert("recurringEventId".into(), json!(s.key.0));
        theirs.insert(
            "originalStartTime".into(),
            json!({ "dateTime": "2026-12-08T09:00:00+01:00", "timeZone": "Europe/Prague" }),
        );
        theirs.insert(
            "start".into(),
            json!({ "dateTime": "2026-12-08T09:00:00+01:00", "timeZone": "Europe/Prague" }),
        );
        theirs.insert(
            "end".into(),
            json!({ "dateTime": "2026-12-08T09:30:00+01:00", "timeZone": "Europe/Prague" }),
        );
        theirs.insert("summary".into(), json!("Z"));
        e.g.put_event("primary", Value::Object(theirs.clone()));
        e.g.release_next();
    });
    let s = now(&e, &s.key.0).await;
    assert_eq!(out, ApplyOutcome::conflict(Some(s.clone())));
    let again = occurrence(&s, "2026-12-08T09:00:00", json!({ "title": "Mine" }));
    assert_eq!(instance(e.apply(&again).await, &id)["summary"], "Z");
    assert_eq!(e.g.snapshot("primary")[&id]["summary"], "Z");
}

/// A refusal of an occurrence names it.
#[tokio::test]
async fn calendar_a_refused_instance_is_named() {
    let e = env().await;
    let (s, _) = series_and_moved(&e, "k1").await;
    let refused = Fault {
        status: 400,
        reason: "invalid",
        message: "Invalid value",
        ..Fault::forbidden()
    };
    e.g.fail(Endpoint::EventsPatch, refused, 1);
    let req = occurrence(&s, "2026-12-08T09:00:00", json!({ "title": "Mine" }));
    let out = e.apply(&req).await;
    let ApplyOutcome::Rejected {
        rejection: Rejection::Other(why),
        ..
    } = &out
    else {
        panic!("{out:?}");
    };
    assert!(why.starts_with("occurrence 2026-12-08T09:00:00: "), "{why}");
}

#[tokio::test]
async fn calendar_lost_or_stale_instance_writes() {
    let e = env().await;
    let (_, req) = series_and_moved(&e, "k1").await;
    e.g.lose_answers(Endpoint::EventsPatch, 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    // A stale series: its occurrence is not the one Google has, a conflict
    // before anything is written; the merged resend writes both.
    let s = series(&e, "k2", event_patch("Daily")).await;
    let mut retitle = Map::new();
    retitle.insert("title".into(), json!("Other"));
    let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(retitle)).unwrap();
    let newer = applied(e.apply(&update(EntityKind::Event, &s, cal(), raw)).await);
    let both = json!({
        "title": "Mine",
        "recurrenceOverrides": { "2026-12-08T09:00:00": { "title": "x" } },
    });
    let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(both.clone()))).unwrap();
    let out = e.apply(&update(EntityKind::Event, &s, cal(), raw)).await;
    assert_eq!(out, ApplyOutcome::conflict(Some(newer.clone())));
    assert_eq!(e.g.snapshot("primary")[&s.key.0], body(&newer));
    let n = writes(&e.g, "PATCH").len();
    let raw = GoogleCodec::encode(Some(&newer.raw), &EventPatch(map(both))).unwrap();
    let o = applied(
        e.apply(&update(EntityKind::Event, &newer, cal(), raw))
            .await,
    );
    assert_eq!(body(&o)["summary"], "Mine");
    assert_eq!(writes(&e.g, "PATCH").len(), n + 2);
    let id = format!("{}_20261208T080000Z", s.key.0);
    assert_eq!(e.g.snapshot("primary")[&id]["summary"], "x");
}

/// A move of the series with a changed occurrence (measured, M1 and M2): the
/// series first, then the occurrence under the id its new start gives it. An
/// answer lost at either step leaves what the resend over the series as it is
/// then finishes, without writing anything twice.
#[tokio::test]
async fn calendar_a_moved_series_takes_its_changed_occurrence_along() {
    for lost in [None, Some(0), Some(1)] {
        let e = env().await;
        let s = series(&e, "k1", event_patch("Daily")).await;
        let moved = json!({
            "start": "2026-12-07T10:00:00",
            "recurrenceOverrides": {
                "2026-12-08T10:00:00": { "title": "Mine" },
                "2026-12-09T10:00:00": { "excluded": true },
            },
        });
        let req = |s: &RemoteObject| {
            let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(moved.clone()))).unwrap();
            update(EntityKind::Event, s, cal(), raw)
        };
        let out = match lost {
            None => e.apply(&req(&s)).await,
            Some(at) => {
                e.g.hold_next(Endpoint::EventsPatch, 1);
                let first = req(&s);
                let (out, ()) = tokio::join!(e.apply(&first), async {
                    e.g.holding(1).await;
                    if at == 0 {
                        e.g.lose_answers(Endpoint::EventsPatch, 1);
                        e.g.release_next();
                    } else {
                        e.g.release_next();
                        e.g.hold_next(Endpoint::EventsPatch, 1);
                        e.g.holding(1).await;
                        e.g.lose_answers(Endpoint::EventsPatch, 1);
                        e.g.release_next();
                    }
                });
                assert_eq!(out, ApplyOutcome::Uncertain, "{at}");
                assert_eq!(e.apply(&first).await, ApplyOutcome::conflict(None), "{at}");
                e.apply(&req(&now(&e, &s.key.0).await)).await
            }
        };
        let o = applied(out);
        assert_eq!(o, now(&e, &s.key.0).await);
        assert_eq!(body(&o)["start"]["dateTime"], "2026-12-07T10:00:00+01:00");
        let snap = e.g.snapshot("primary");
        let id = format!("{}_20261208T090000Z", s.key.0);
        assert_eq!(snap[&id]["summary"], "Mine");
        let patches = writes(&e.g, "PATCH");
        let of = |id: &str| patches.iter().filter(|p| p.contains(id)).count();
        assert_eq!(of(&id), 1, "{lost:?} {patches:?}");
        assert!(!patches[0].contains(&id), "{patches:?}");
    }
}

/// A move drops every changed occurrence at Google (measured M1): one that
/// Google then refuses does not keep the others from being put back. The
/// write is uncertain (it took the series), and the resend over the series as
/// it is then is refused, naming that occurrence.
#[tokio::test]
async fn calendar_a_refused_occurrence_of_a_move_does_not_keep_the_others_back() {
    let e = env().await;
    let s = series(&e, "k1", event_patch("Daily")).await;
    let moved = json!({
        "start": "2026-12-07T10:00:00",
        "recurrenceOverrides": {
            "2026-12-08T10:00:00": { "title": "Refused" },
            "2026-12-09T10:00:00": { "title": "Kept" },
        },
    });
    let req = |s: &RemoteObject| {
        let raw = GoogleCodec::encode(Some(&s.raw), &EventPatch(map(moved.clone()))).unwrap();
        update(EntityKind::Event, s, cal(), raw)
    };
    let refused = Fault {
        status: 400,
        reason: "invalid",
        message: "Invalid value",
        ..Fault::forbidden()
    };
    // The read of the first occurrence, after the series is written.
    e.g.hold_next(Endpoint::EventsGet, 1);
    let first = req(&s);
    let (out, ()) = tokio::join!(e.apply(&first), async {
        e.g.holding(1).await;
        e.g.fail(Endpoint::EventsPatch, refused.clone(), 1);
        e.g.release_next();
    });
    assert_eq!(out, ApplyOutcome::Uncertain);
    let snap = e.g.snapshot("primary");
    let kept = format!("{}_20261209T090000Z", s.key.0);
    let lost = format!("{}_20261208T090000Z", s.key.0);
    assert_eq!(snap[&kept]["summary"], "Kept");
    assert!(!snap.contains_key(&lost), "{snap:#?}");

    e.g.fail(Endpoint::EventsPatch, refused, 1);
    let out = e.apply(&req(&now(&e, &s.key.0).await)).await;
    let ApplyOutcome::Rejected {
        rejection: Rejection::Other(why),
        ..
    } = &out
    else {
        panic!("{out:?}");
    };
    assert!(why.starts_with("occurrence 2026-12-08T10:00:00: "), "{why}");
}

// ------------------------------------------------------------------ Tasks

#[tokio::test]
async fn tasks_insert_patch_delete() {
    let e = env().await;
    let list = e.g.put_task_list("Inbox");
    let col = CollectionRef(format!("tasks/{list}"));
    let o = applied(
        e.apply(&create(
            EntityKind::Task,
            col.clone(),
            "k1",
            new_task("Milk"),
        ))
        .await,
    );
    // Google assigns the id.
    assert!(o.key.0.starts_with('T'), "{}", o.key.0);
    assert_eq!(body(&o)["due"], "2026-12-01T00:00:00.000Z");

    let mut patch = Map::new();
    patch.insert("progress".into(), json!("completed"));
    patch.insert("progressUpdated".into(), json!("2026-12-02T10:00:00Z"));
    let next = TasksCodec::encode(Some(&o.raw), &TaskPatch(patch)).unwrap();
    let o2 = applied(
        e.apply(&update(EntityKind::Task, &o, col.clone(), next.clone()))
            .await,
    );
    assert_eq!(body(&o2)["status"], "completed");
    assert_eq!(body(&o2)["title"], "Milk");

    let stale = e
        .apply(&update(EntityKind::Task, &o, col.clone(), next))
        .await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");
    let stale = e.apply(&delete(EntityKind::Task, &o, col.clone())).await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");
    assert!(is_deleted(
        &e.apply(&delete(EntityKind::Task, &o2, col.clone())).await
    ));
    assert_eq!(
        e.locate(&delete(EntityKind::Task, &o2, col)).await,
        Located::Absent
    );
}

#[tokio::test]
async fn tasks_locate_by_content_from_sent_at() {
    let e = env().await;
    let list = e.g.put_task_list("Inbox");
    let col = CollectionRef(format!("tasks/{list}"));
    let mut req = create(EntityKind::Task, col.clone(), "k1", new_task("Milk"));
    // The fake's `updated` runs on its logical clock from the epoch.
    req.sent_at = Config::default().epoch;
    // A different task does not match.
    e.g.put_task(&list, json!({ "title": "Bread" }));
    assert_eq!(e.locate(&req).await, Located::Absent);
    e.g.lose_answers(Endpoint::TasksInsert, 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    let Located::Found { object, .. } = e.locate(&req).await else {
        panic!("not found");
    };
    assert_eq!(body(&object)["title"], "Milk");
    let since = (req.sent_at - jiff::SignedDuration::from_secs(60)).to_string();
    let line = e.g.requests().pop().unwrap();
    assert!(
        line.contains(&format!("updatedMin={}", since.replace(':', "%3A"))),
        "{line}"
    );

    // Two identical copies: the application decides.
    e.g.put_task(
        &list,
        json!({ "title": "Milk", "due": "2026-12-01T00:00:00Z" }),
    );
    match e.locate(&req).await {
        Located::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            assert!(candidates.iter().any(|c| c.key == object.key));
            assert!(candidates.iter().all(|c| c.collection == col));
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

// ----------------------------------------------------------------- People

#[tokio::test]
async fn people_create_update_delete() {
    let e = env().await;
    let req = create(EntityKind::Contact, contacts(), "k1", new_contact("Ada"));
    let o = applied(e.apply(&req).await);
    assert!(o.key.0.starts_with("people/c"));
    let b = body(&o);
    assert_eq!(
        b["clientData"],
        json!([{ "key": musubi_google::PEOPLE_MARKER, "value": key("k1").0 }])
    );
    assert_eq!(b["names"][0]["givenName"], "Ada");
    assert_eq!(b["emailAddresses"][0]["type"], "home");
    // The marker finds it.
    let Located::Found { object, .. } = e.locate(&req).await else {
        panic!("not found");
    };
    assert_eq!(object.key, o.key);

    let mut patch = Map::new();
    patch.insert("nicknames".into(), json!(["Countess"]));
    let next = PeopleCodec::encode(Some(&o.raw), &ContactPatch(patch)).unwrap();
    let o2 = applied(
        e.apply(&update(EntityKind::Contact, &o, contacts(), next.clone()))
            .await,
    );
    assert_eq!(body(&o2)["nicknames"][0]["value"], "Countess");
    assert_eq!(body(&o2)["clientData"], b["clientData"]);
    let line = writes(&e.g, "PATCH").pop().unwrap();
    assert!(line.contains("updatePersonFields=nicknames&"), "{line}");

    // A stale etag: `400 FAILED_PRECONDITION` is a conflict.
    let stale = e
        .apply(&update(EntityKind::Contact, &o, contacts(), next.clone()))
        .await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");
    // `400 INVALID_ARGUMENT` (no etag, T13) is a rejection.
    let invalid = Fault {
        status: 400,
        domain: "people.googleapis.com",
        reason: "",
        rpc_status: Some("INVALID_ARGUMENT"),
        message: "Request must set person.etag.",
        retry_after: None,
        legacy: None,
    };
    e.g.fail(Endpoint::PeopleUpdate, invalid, 1);
    let mut patch = Map::new();
    patch.insert("nicknames".into(), json!(["Ada"]));
    let other = PeopleCodec::encode(Some(&o2.raw), &ContactPatch(patch)).unwrap();
    let out = e
        .apply(&update(EntityKind::Contact, &o2, contacts(), other))
        .await;
    assert!(matches!(out, ApplyOutcome::Rejected { .. }), "{out:?}");

    // `deleteContact` takes no etag: a stale validator is caught first.
    let stale = e.apply(&delete(EntityKind::Contact, &o, contacts())).await;
    assert!(matches!(stale, ApplyOutcome::Conflict { .. }), "{stale:?}");
    assert!(is_deleted(
        &e.apply(&delete(EntityKind::Contact, &o2, contacts())).await
    ));
    assert_eq!(
        e.locate(&delete(EntityKind::Contact, &o2, contacts()))
            .await,
        Located::Absent
    );
}

/// `updateContact` answers 400 to a second name, note or birthday, and one
/// of the Google profile is not the contact's: only the contact's own is
/// sent, and the profile's stays.
#[tokio::test]
async fn a_single_value_is_sent_without_the_profiles() {
    let e = env().await;
    let person = include_str!("fixtures/people/two_sources.json");
    let person: Value = serde_json::from_str(person).unwrap();
    let key = e.g.put_contact(person.clone());
    let stored = e.g.contacts().pop().unwrap();
    let base = RemoteObject::new(
        RemoteKey(key),
        EntityKind::Contact,
        Validator(stored["etag"].as_str().unwrap().into()),
        Raw {
            media_type: MediaType::Json,
            body: serde_json::to_vec(&stored).unwrap(),
        },
    );
    let patch = json!({
        "anniversaries": [{"kind": "birth", "date": {"year": 1990, "month": 5, "day": 8}}],
        "notes": ["Met in Praha"],
        "name": {"full": "Jana Malá", "components": [
            {"kind": "given", "value": "Jana"}, {"kind": "surname", "value": "Malá"}]},
    });
    let patch = ContactPatch(patch.as_object().unwrap().clone());
    let next = PeopleCodec::encode(Some(&base.raw), &patch).unwrap();
    let o = applied(
        e.apply(&update(EntityKind::Contact, &base, contacts(), next))
            .await,
    );
    let now = body(&o);
    for field in ["names", "biographies", "birthdays"] {
        let all = now[field].as_array().unwrap();
        assert_eq!(all.len(), 2, "{field}: {all:?}");
        assert!(all.contains(&person[field][0]), "{field}: {all:?}");
    }
    let Decoded::Canonical(c) = PeopleCodec::decode(&o.raw) else {
        panic!("not a contact");
    };
    assert_eq!(c.notes, ["Met in Praha"]);
    assert_eq!(c.anniversaries[0].date.day, Some(8));
}

/// Google counts by user (O8): two tenants may have connected the same one.
#[tokio::test]
async fn people_writes_of_two_accounts_of_one_user_run_one_at_a_time() {
    let e = env().await;
    let cx = |id| {
        let mut cx = account_cx(AccountId::from_u128(id), Timestamp::now());
        cx.credential = Credential::Bearer(e.g.access_token().into());
        cx
    };
    let (ada, ada2, bea) = (cx(1), cx(2), cx(3));
    let contact = EntityKind::Contact;
    let a = create(EntityKind::Contact, contacts(), "a", new_contact("Ada"));
    let b = create(EntityKind::Contact, contacts(), "b", new_contact("Bea"));
    // The latency gives a second request room to overlap the first.
    e.g.set_latency(Duration::from_millis(100));
    let (x, y) = tokio::join!(
        e.in_turn(&ada, contact, e.p.apply(&ada, &a)),
        e.in_turn(&ada2, contact, e.p.apply(&ada2, &b)),
    );
    applied(x.unwrap());
    applied(y.unwrap());
    assert_eq!(e.g.max_in_flight(), 1);
    // Another user does not wait.
    e.g.set_latency(Duration::ZERO);
    e.g.hold();
    let c = create(EntityKind::Contact, contacts(), "c", new_contact("Cyd"));
    let d = create(EntityKind::Contact, contacts(), "d", new_contact("Dee"));
    let both = async {
        tokio::time::timeout(Duration::from_secs(30), e.g.reached(2))
            .await
            .expect("two users were serialised");
        e.g.release();
    };
    let (x, y, ()) = tokio::join!(
        e.in_turn(&ada, contact, e.p.apply(&ada, &c)),
        e.in_turn(&bea, contact, e.p.apply(&bea, &d)),
        both,
    );
    applied(x.unwrap());
    applied(y.unwrap());
}

#[tokio::test]
async fn an_unknown_user_gets_no_turn_for_a_contact() {
    let e = env().await;
    let unknown = AccountId::from_u128(4);
    let err = e.p.turn(unknown, EntityKind::Contact).await.unwrap_err();
    assert!(matches!(err, SyncError::Transient(_)), "{err:?}");
    // The other kinds have no order.
    assert!(
        e.p.turn(unknown, EntityKind::Event)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn people_lost_create_and_visibility_delay() {
    let e = env().await;
    let req = create(EntityKind::Contact, contacts(), "k1", new_contact("Ada"));
    // Within the listing delay a miss is not proof.
    assert_eq!(e.locate(&req).await, Located::NotVisibleYet);
    let mut late = account_cx(AccountId::from_u128(1), Timestamp::now());
    late.credential = Credential::Bearer(e.g.access_token().into());
    late.clock = Arc::new(musubi_testkit::FixedClock(
        req.sent_at + jiff::SignedDuration::from_mins(11),
    ));
    assert_eq!(e.p.locate(&late, &req).await.unwrap(), Located::Absent);

    e.g.lose_answers(Endpoint::PeopleCreate, 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    assert!(matches!(e.locate(&req).await, Located::Found { .. }));
}

/// Every request of a write or a `locate`, whatever the operation.
#[tokio::test]
async fn people_writes_run_one_at_a_time_per_account() {
    let e = env().await;
    let contact = |k| create(EntityKind::Contact, contacts(), k, new_contact(k));
    let changed = applied(e.apply(&contact("c")).await);
    let deleted = applied(e.apply(&contact("d")).await);
    let mut patch = Map::new();
    patch.insert("nicknames".into(), json!(["Ada"]));
    let next = PeopleCodec::encode(Some(&changed.raw), &ContactPatch(patch)).unwrap();
    let (a, b) = (contact("a"), contact("b"));
    let update = update(EntityKind::Contact, &changed, contacts(), next);
    let delete = delete(EntityKind::Contact, &deleted, contacts());
    let kind = EntityKind::Contact;
    // The latency gives a second request room to overlap the first.
    e.g.set_latency(Duration::from_millis(100));
    let (w, x, y, z, lc, lu, ld) = tokio::join!(
        e.in_turn(&e.cx, kind, e.p.apply(&e.cx, &a)),
        e.in_turn(&e.cx, kind, e.p.apply(&e.cx, &b)),
        e.in_turn(&e.cx, kind, e.p.apply(&e.cx, &update)),
        e.in_turn(&e.cx, kind, e.p.apply(&e.cx, &delete)),
        e.in_turn(&e.cx, kind, e.p.locate(&e.cx, &a)),
        e.in_turn(&e.cx, kind, e.p.locate(&e.cx, &update)),
        e.in_turn(&e.cx, kind, e.p.locate(&e.cx, &delete)),
    );
    for out in [w, x, y] {
        applied(out.unwrap());
    }
    assert!(is_deleted(&z.unwrap()));
    for located in [lc, lu, ld] {
        located.unwrap();
    }
    assert_eq!(e.g.max_in_flight(), 1);
    // Calendar writes are not serialised: both wait in the fake at once.
    e.g.set_latency(Duration::ZERO);
    e.g.hold();
    let a = create(EntityKind::Event, cal(), "a", new_event("A"));
    let b = create(EntityKind::Event, cal(), "b", new_event("B"));
    let both = async {
        // A serialised second request would never arrive while the first waits.
        tokio::time::timeout(Duration::from_secs(30), e.g.reached(2))
            .await
            .expect("calendar writes were serialised");
        e.g.release();
    };
    let (x, y, ()) = tokio::join!(
        e.in_turn(&e.cx, EntityKind::Event, e.p.apply(&e.cx, &a)),
        e.in_turn(&e.cx, EntityKind::Event, e.p.apply(&e.cx, &b)),
        both,
    );
    applied(x.unwrap());
    applied(y.unwrap());
    assert_eq!(e.g.max_in_flight(), 2);
}

/// The fake's power-loss controls (`musubi-syncd/tests/powerloss.rs`): a
/// dropped request writes nothing; a held answer comes after the write.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_request_writes_nothing_and_a_held_answer_follows_the_write() {
    let e = env().await;
    let events = || e.g.snapshot("primary").len();
    let before = events();
    e.g.hold();
    let a = create(EntityKind::Event, cal(), "a", new_event("A"));
    let drop = async {
        e.g.reached(1).await;
        e.g.drop_held().await;
    };
    let (x, ()) = tokio::join!(e.p.apply(&e.cx, &a), drop);
    // A 503 after the request went out: the provider cannot tell.
    assert!(matches!(x, Ok(ApplyOutcome::Uncertain)), "{x:?}");
    assert_eq!(events(), before, "nothing written");

    e.g.hold_answers();
    let b = create(EntityKind::Event, cal(), "b", new_event("B"));
    let answered = std::cell::Cell::new(false);
    let apply = async {
        let r = e.p.apply(&e.cx, &b).await;
        answered.set(true);
        r
    };
    let check = async {
        while events() == before {
            tokio::task::yield_now().await;
        }
        assert!(!answered.get(), "the answer waits");
        e.g.release_answers();
    };
    let (y, ()) = tokio::join!(apply, check);
    applied(y.unwrap());
    assert_eq!(events(), before + 1);
}

// ----------------------------------------------------------------- errors

#[tokio::test]
async fn refusals_before_applying_are_errors() {
    let e = env().await;
    let list = e.g.put_task_list("Inbox");
    let tasks = CollectionRef(format!("tasks/{list}"));
    let cases = [
        (
            Endpoint::EventsInsert,
            Fault::insufficient_permissions(),
            create(EntityKind::Event, cal(), "k", new_event("E")),
        ),
        (
            Endpoint::TasksInsert,
            Fault::insufficient_permissions(),
            create(EntityKind::Task, tasks.clone(), "k", new_task("T")),
        ),
        (
            Endpoint::PeopleCreate,
            Fault::scope_insufficient(),
            create(EntityKind::Contact, contacts(), "k", new_contact("C")),
        ),
    ];
    for (endpoint, fault, req) in cases {
        e.g.fail(endpoint, fault, 1);
        let err = e.p.apply(&e.cx, &req).await.unwrap_err();
        assert!(
            matches!(err, SyncError::MissingScope { kind } if kind == req.kind),
            "{err:?}"
        );
        e.g.fail(endpoint, Fault::rate_limited(Some(7)), 1);
        let err = e.p.apply(&e.cx, &req).await.unwrap_err();
        assert!(
            matches!(err, SyncError::RateLimited { retry_after: Some(d) } if d == Duration::from_secs(7)),
            "{err:?}"
        );
    }
    assert!(e.g.snapshot("primary").is_empty());
    e.g.expire_access_tokens();
    let req = create(EntityKind::Event, cal(), "k", new_event("E"));
    let err = e.p.apply(&e.cx, &req).await.unwrap_err();
    assert!(matches!(err, SyncError::Unauthorized), "{err:?}");
}

#[tokio::test]
async fn failures_after_sending_are_uncertain() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k", new_event("E"));
    e.g.fail(Endpoint::EventsInsert, Fault::backend_error(), 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    let o = applied(e.apply(&req).await);
    e.g.fail(
        Endpoint::EventsPatch,
        Fault {
            status: 500,
            ..Fault::backend_error()
        },
        1,
    );
    let mut patch = Map::new();
    patch.insert("title".into(), json!("F"));
    let next = GoogleCodec::encode(Some(&o.raw), &EventPatch(patch)).unwrap();
    assert_eq!(
        e.apply(&update(EntityKind::Event, &o, cal(), next)).await,
        ApplyOutcome::Uncertain
    );
    e.g.lose_answers(Endpoint::EventsDelete, 1);
    assert_eq!(
        e.apply(&delete(EntityKind::Event, &o, cal())).await,
        ApplyOutcome::Uncertain
    );
    // The delete went through.
    assert_eq!(
        e.locate(&delete(EntityKind::Event, &o, cal())).await,
        Located::Absent
    );
    // A `403` that is neither scope nor rate is a rejection.
    let req = create(EntityKind::Event, cal(), "k2", new_event("E"));
    e.g.fail(Endpoint::EventsInsert, Fault::forbidden(), 1);
    assert!(matches!(e.apply(&req).await, ApplyOutcome::Rejected { .. }));
}

#[tokio::test]
async fn unreadable_success_is_uncertain_and_located() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k", new_event("E"));
    e.g.garble_answers(Endpoint::EventsInsert, 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::Uncertain);
    let Located::Found { object, .. } = e.locate(&req).await else {
        panic!("not found");
    };
    assert_eq!(body(&object)["summary"], "E");
}

#[tokio::test]
async fn a_failed_get_after_409_is_key_taken_without_content() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k", new_event("E"));
    applied(e.apply(&req).await);
    e.g.fail(Endpoint::EventsGet, Fault::backend_error(), 1);
    assert_eq!(e.apply(&req).await, ApplyOutcome::key_taken(None));
}

#[tokio::test]
async fn dot_segment_and_slash_keys_are_refused_before_sending() {
    let e = env().await;
    let req = create(EntityKind::Event, cal(), "k", new_event("E"));
    let o = applied(e.apply(&req).await);
    let before = e.g.requests().len();
    for key in ["", ".", "..", "a/b"] {
        let mut bad = o.clone();
        bad.key = RemoteKey(key.into());
        for req in [
            delete(EntityKind::Event, &bad, cal()),
            update(EntityKind::Event, &bad, cal(), o.raw.clone()),
        ] {
            let err = e.p.apply(&e.cx, &req).await.unwrap_err();
            assert!(matches!(err, SyncError::Permanent(_)), "{key:?}: {err:?}");
            let err = e.p.locate(&e.cx, &req).await.unwrap_err();
            assert!(matches!(err, SyncError::Permanent(_)), "{key:?}: {err:?}");
        }
    }
    assert_eq!(e.g.requests().len(), before);
}

#[tokio::test]
async fn a_create_key_that_is_no_reserved_key_is_refused_before_sending() {
    let e = env().await;
    let req = WriteRequest::new(
        EntityKind::Event,
        WriteOp::create(cal(), RemoteKey("k1".into()), new_event("E")),
        Timestamp::now(),
    );
    let err = e.p.apply(&e.cx, &req).await.unwrap_err();
    assert!(matches!(err, SyncError::Permanent(_)), "{err:?}");
    let err = e.p.locate(&e.cx, &req).await.unwrap_err();
    assert!(matches!(err, SyncError::Permanent(_)), "{err:?}");
    assert!(e.g.requests().is_empty());
}

#[tokio::test]
async fn a_kind_goes_only_to_its_api() {
    let e = env().await;
    let req = create(EntityKind::Task, cal(), "k", new_task("T"));
    assert!(matches!(
        e.p.apply(&e.cx, &req).await,
        Err(SyncError::Permanent(_))
    ));
    assert!(e.g.requests().is_empty());
}

#[test]
fn capabilities_after_t13() {
    let p = GoogleProvider::new(
        GoogleConfig::new("client", SecretString::from("secret")),
        Arc::new(WallClock),
        user_of,
    )
    .unwrap();
    assert!(p.writer().is_some());
    let d = p.descriptor();
    let kind = |k| d.kinds.iter().find(|c| c.kind == k).unwrap();
    for k in [EntityKind::Event, EntityKind::Task, EntityKind::Contact] {
        assert!(kind(k).write, "{k:?}");
        assert_eq!(
            kind(k).conditional_update,
            ConditionalWrite::StrongValidator
        );
    }
    assert_eq!(
        kind(EntityKind::Event).conditional_delete,
        ConditionalWrite::StrongValidator
    );
    assert_eq!(
        kind(EntityKind::Task).conditional_delete,
        ConditionalWrite::StrongValidator
    );
    assert_eq!(
        kind(EntityKind::Contact).conditional_delete,
        ConditionalWrite::None
    );
    assert!(kind(EntityKind::Event).client_id.is_some());
    assert!(kind(EntityKind::Task).client_id.is_none());
}
