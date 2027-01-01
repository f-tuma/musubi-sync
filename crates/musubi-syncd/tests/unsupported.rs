//! A field the target provider cannot store is refused with
//! `422 unsupported_field` naming it, before anything is logged or sent
//! (docs/plan/phase3.md 5.4), for each kind of each provider.

mod common;

use std::time::{Duration, Instant};

use common::{Node, keys, name_parts, task_effort};
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Fault, Kind, Req};
use musubi_testkit::harness::Api;
use serde_json::{Value, json};

/// A node with its engine and deliveries running and one tenant.
struct World {
    n: Node,
    api: Api,
    admin: String,
    read: String,
    _running: (Box<dyn Send>, Box<dyn Send>),
}

impl World {
    async fn start() -> Self {
        let n = Node::start_with(|c| c["dav"] = json!({ "allow_private": true })).await;
        let api = Api {
            base: n.base.clone(),
            http: n.http.clone(),
        };
        let running: (Box<dyn Send>, Box<dyn Send>) = (
            Box::new(n.app.engine().start()),
            Box::new(n.app.engine().start_delivery()),
        );
        let t = n.tenant().await;
        let (admin, _) = n.key(t, "admin").await;
        let (read, _) = n.key(t, "read").await;
        Self {
            n,
            api,
            admin,
            read,
            _running: running,
        }
    }

    async fn dav() -> (Self, FakeDav) {
        Self::dav_with(&[], &[]).await
    }

    /// [`World::dav`] with `cards` in its address book and `tasks` in its
    /// task calendar from the start.
    async fn dav_with(cards: &[(&str, &str)], tasks: &[(&str, &str)]) -> (Self, FakeDav) {
        let d = FakeDav::start(DavConfig::default())
            .await
            .expect("fake dav");
        d.add_collection(Kind::Calendar(&["VEVENT"]), "work", "Work");
        let todo = d.add_collection(Kind::Calendar(&["VTODO"]), "todo", "Todo");
        for (file, body) in tasks {
            d.put(&todo, file, body);
        }
        let book = d.add_collection(Kind::AddressBook, "contacts", "Contacts");
        for (file, body) in cards {
            d.put(&book, file, body);
        }
        let w = Self::start().await;
        let connect = json!({ "profile": "generic", "server_url": d.server_url(),
                              "username": "alice", "password": "secret" });
        let (s, v) =
            w.n.call("POST", "/v1/accounts/dav", Some(&w.admin), Some(connect))
                .await;
        assert_eq!(s, 200, "{v}");
        (w, d)
    }

    async fn google() -> Self {
        let w = Self::start().await;
        w.n.google.put_task_list("todo");
        w.api.connect(&w.admin).await;
        w
    }

    /// The id of the first collection of `kind`, once discovered.
    async fn collection(&self, kind: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let (_, v) = self.get("/v1/collections").await;
            let found = v["collections"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|c| c["remote"]["kind"] == kind);
            if let Some(c) = found {
                return c["id"].as_str().expect("id").to_owned();
            }
            assert!(Instant::now() < deadline, "no {kind} collection: {v}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let read = Some(self.read.as_str());
        self.api.call("GET", path, read, None).await.expect("call")
    }

    /// Posts a mutation and waits for its deliveries.
    async fn post(&self, key: &str, body: &Value) -> (u16, Value) {
        let url = format!("{}/v1/mutations?wait=all&timeout_ms=20000", self.api.base);
        let r = self.api.http.post(url).bearer_auth(&self.admin);
        let r = r.header("Idempotency-Key", key).json(body).send().await;
        let r = r.expect("send");
        (r.status().as_u16(), r.json().await.expect("json"))
    }

    async fn head(&self) -> Value {
        self.get("/v1/changes?since=0").await.1["next"].clone()
    }

    /// Every `cases` patch over `base` is refused, as a create and as an
    /// update of a synced entity, naming exactly the given fields, and
    /// leaves no trace; then `base` with `plain` still syncs.
    async fn refuses(&self, kind: &str, base: Value, cases: &[(Value, &[&str])], plain: Value) {
        let col = self.collection(kind).await;
        let create = |patch: Value| json!({ "op": "create", "kind": kind, "collection": col, "patch": patch });
        let with = |uid: &str, extra: &Value| {
            let mut p = base.as_object().expect("base").clone();
            p.insert("uid".into(), json!(uid));
            p.extend(extra.as_object().expect("patch").clone());
            Value::Object(p)
        };
        let (s, v) = self
            .post(
                &format!("{kind}-base"),
                &create(with("base@musubi.test", &json!({}))),
            )
            .await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        let entity = v["entity"].as_str().expect("entity").to_owned();
        let (_, e) = self.get(&format!("/v1/entities/{entity}")).await;
        let update = |patch: &Value| json!({ "op": "update", "kind": kind, "entity": entity, "base_rev": e["rev"], "patch": patch });
        let head = self.head().await;
        let mut wrong = Vec::new();
        for (i, (extra, fields)) in cases.iter().enumerate() {
            let uid = format!("case-{i}@musubi.test");
            for (op, body) in [
                ("create", create(with(&uid, extra))),
                ("update", update(extra)),
            ] {
                let key = format!("{kind}-{op}-{i}");
                let (s, v) = self.post(&key, &body).await;
                let refused =
                    s == 422 && v["error"] == "unsupported_field" && v["fields"] == json!(fields);
                if !refused {
                    wrong.push(format!("{op} {extra}: {s} {v}"));
                }
            }
        }
        assert!(wrong.is_empty(), "not refused:\n{}", wrong.join("\n"));
        assert_eq!(self.head().await, head, "a refusal left a change");
        // A refused key is free: nothing of it was logged.
        let (s, v) = self
            .post(
                &format!("{kind}-create-0"),
                &create(with("plain@musubi.test", &plain)),
            )
            .await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
        let (s, v) = self
            .post(&format!("{kind}-update-0"), &update(&plain))
            .await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    }
}

fn an_event() -> Value {
    json!({ "title": "Lunch", "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H" })
}

#[tokio::test(flavor = "multi_thread")]
async fn google_events() {
    let w = World::google().await;
    let guest = |more: Value| {
        let mut p = json!({ "email": "bob@example.test", "roles": { "attendee": true } });
        p.as_object_mut()
            .expect("object")
            .extend(more.as_object().expect("object").clone());
        json!({ "participants": { "bob": p } })
    };
    w.refuses(
        "event",
        an_event(),
        &[
            // Refused by the codec: 202, then failed.
            (
                json!({ "locations": { "a": { "name": "A" }, "b": { "name": "B" } } }),
                &["locations"],
            ),
            (json!({ "privacy": "secret" }), &["privacy"]),
            (json!({ "alerts": { "1": { "trigger": { "@type": "OffsetTrigger", "offset": "-PT90S" }, "action": "display" } } }),
             &["alerts"]),
            // Dropped by the projection: 202, then synced without it.
            (json!({ "sequence": 7 }), &["sequence"]),
            (json!({ "created": "2026-01-01T00:00:00Z" }), &["created"]),
            (guest(json!({ "expectReply": true })), &["participants/bob/expectReply"]),
            (guest(json!({ "roles": { "attendee": true, "owner": true } })), &["participants/bob/roles/owner"]),
        ],
        // Rewritten by the projection, not lost: the key, the implied role,
        // the spelling of the duration.
        json!({ "participants": { "bob": { "email": "bob@example.test", "roles": { "attendee": true, "optional": true } } },
                "duration": "PT60M" }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn google_tasks() {
    let w = World::google().await;
    w.refuses(
        "task",
        json!({ "title": "buy milk" }),
        &[
            (json!({ "due": "2026-12-01T10:30:00" }), &["due"]),
            (json!({ "priority": 1 }), &["priority"]),
            (json!({ "hidden": true }), &["hidden"]),
            (json!({ "sequence": 7 }), &["sequence"]),
        ],
        json!({ "due": "2026-12-01T00:00:00", "showWithoutTime": true }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn google_contacts() {
    let w = World::google().await;
    w.refuses(
        "contact",
        json!({ "name": { "full": "Ada Lovelace", "components": [
            { "kind": "given", "value": "Ada" }, { "kind": "surname", "value": "Lovelace" }] } }),
        &[
            (json!({ "emails": [{ "address": "a@example.test", "pref": 1 }] }), &["emails/0/pref"]),
            (json!({ "phones": [{ "number": "+420123456789" }, { "number": "+420987654321", "pref": 2 }] }),
             &["phones/1/pref"]),
        ],
        json!({ "emails": [{ "address": "a@example.test" }], "name": { "full": "Ada Lovelace", "components": [
            { "kind": "surname", "value": "Lovelace" }, { "kind": "given", "value": "Ada" }] } }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn caldav_events_and_tasks() {
    let (w, _d) = World::dav().await;
    w.refuses(
        "event",
        an_event(),
        &[(json!({ "useDefaultAlerts": true }), &["useDefaultAlerts"])],
        json!({ "privacy": "secret", "sequence": 3 }),
    )
    .await;
    w.refuses(
        "task",
        json!({ "title": "buy milk" }),
        &[(json!({ "hidden": true }), &["hidden"])],
        json!({ "priority": 1 }),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn carddav_contacts() {
    let (w, _d) = World::dav().await;
    w.refuses(
        "contact",
        json!({ "name": { "full": "Ada Lovelace" } }),
        &[(
            json!({ "anniversaries": [{ "kind": "wedding", "date": { "year": 1835 } }] }),
            &["anniversaries"],
        )],
        json!({ "nicknames": ["Countess"],
                "anniversaries": [{ "kind": "wedding", "date": { "year": 1835, "month": 7, "day": 8 } }] }),
    )
    .await;
}

/// [`name_parts`]: what the fake DAV server stores of an `N` with seven
/// components is kept, and setting a part past vCard 3.0 refused; a create
/// that sets one is refused naming its member, and nothing is sent.
#[tokio::test(flavor = "multi_thread")]
async fn carddav_name_parts_past_vcard_3() {
    let (w, d) = World::dav_with(&name_parts::CARDS, &[]).await;
    let keys = keys::Keys {
        api: &w.api,
        admin: &w.admin,
        read: &w.read,
    };
    let book = d.addressbook_home() + "contacts/";
    name_parts::check(&keys, async |file: &str| {
        let all = d.bodies(&book);
        all.get(file)
            .cloned()
            .unwrap_or_else(|| panic!("{file}: {all:?}"))
    })
    .await;
    let held = d.bodies(&book);
    let col = w.collection("contact").await;
    let name = json!({ "full": "Ada Lovelace", "components": [
        { "kind": "given", "value": "Ada" },
        { "kind": "generation", "value": "III" },
    ] });
    let create = json!({ "op": "create", "kind": "contact", "collection": col,
                         "patch": { "uid": "parts-new", "name": name } });
    let (s, v) = w.post("parts-new", &create).await;
    let refused = (s, &v["error"], &v["fields"]);
    assert_eq!(
        refused,
        (422, &json!("unsupported_field"), &json!(["name"])),
        "{v}"
    );
    assert_eq!(d.bodies(&book), held);
}

/// [`task_effort`] on the fake DAV server, which takes a pair another
/// client writes.
#[tokio::test(flavor = "multi_thread")]
async fn caldav_task_effort_beside_a_due_day() {
    let [start, due, series] = task_effort::TASKS;
    let tasks = [start, due, series, task_effort::PAIR];
    let (w, d) = World::dav_with(&[], &tasks).await;
    let keys = keys::Keys {
        api: &w.api,
        admin: &w.admin,
        read: &w.read,
    };
    let todo = d.calendar_home() + "todo/";
    let stored = async |file: &str| {
        let all = d.bodies(&todo);
        all.get(file)
            .cloned()
            .unwrap_or_else(|| panic!("{file}: {all:?}"))
    };
    task_effort::check(&keys, "task", stored).await;
    task_effort::check_pair(&keys, stored).await;
}

/// An update accepted while the server held a start without an effort, and
/// delivered after another client added one: the due day it sets would make
/// the pair, so it fails as unsupported, and the server keeps its effort:
/// never synced with nothing written or the effort gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_update_that_would_make_the_pair_fails_visibly() {
    let start = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
                 UID:waiting\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261102T090000Z\r\n\
                 SUMMARY:Plan\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
    waits_then_fails(start, json!({ "due": "2026-11-05T17:00:00" })).await;
}

/// [`a_waiting_update_that_would_make_the_pair_fails_visibly`] on one
/// occurrence: its due day beside the effort another client gave the series.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_occurrence_update_that_would_make_the_pair_fails_visibly() {
    let start = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
                 UID:waiting\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261102T090000Z\r\n\
                 RRULE:FREQ=DAILY;COUNT=5\r\nSUMMARY:Plan\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
    let due = json!({ "due": "2026-11-03T17:00:00" });
    waits_then_fails(
        start,
        json!({ "recurrenceOverrides": { "2026-11-03T09:00:00": due } }),
    )
    .await;
}

/// `patch` of the task `start` (UID `waiting`) is accepted while `PUT`
/// answers 503; another client then adds `DURATION:PT1H` to it, and the
/// update ends failed as unsupported with the server's body kept.
async fn waits_then_fails(start: &str, patch: Value) {
    let (w, d) = World::dav_with(&[], &[("waiting.ics", start)]).await;
    let keys = keys::Keys {
        api: &w.api,
        admin: &w.admin,
        read: &w.read,
    };
    let (id, e) = keys.entity("task", "waiting").await;
    let todo = d.calendar_home() + "todo/";
    let unavailable = Fault::Status {
        status: 503,
        retry_after: None,
    };
    d.fail(Req::Method("PUT"), unavailable, 1);
    let update = json!({ "op": "update", "kind": "task", "entity": id, "base_rev": e["rev"],
                         "patch": patch });
    let (s, v) = keys.post_now("waiting-due", &update).await;
    assert!((200..300).contains(&s), "{v}");
    let mutation = v["mutation"].as_str().expect("mutation").to_owned();
    let effort = start.replace("SUMMARY", "DURATION:PT1H\r\nSUMMARY");
    d.put(&todo, "waiting.ics", &effort);
    let v = common::until("the end of the update", async || {
        let v = keys.get(&format!("/v1/mutations/{mutation}")).await;
        (!matches!(v["state"].as_str(), Some("pending" | "sent"))).then_some(v)
    })
    .await;
    let end = (&v["state"], &v["deliveries"][0]["reason"]);
    assert_eq!(end, (&json!("failed"), &json!("unsupported")), "{v}");
    assert_eq!(d.bodies(&todo)["waiting.ics"], effort, "{v}");
}

/// What the patch leaves as it was is no change to refuse; a server-set value
/// it changes or removes is, since the provider would keep its own.
#[tokio::test(flavor = "multi_thread")]
async fn values_google_sets_itself() {
    let w = World::google().await;
    let col = w.collection("contact").await;
    let name = json!({ "full": "Ada" });
    let create = json!({ "op": "create", "kind": "contact", "collection": col,
                         "patch": { "uid": "ada@musubi.test", "name": name } });
    let (s, v) = w.post("ada", &create).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let (_, e) = w
        .get(&format!(
            "/v1/entities/{}",
            v["entity"].as_str().expect("id")
        ))
        .await;
    let update = |e: &Value, kind: &str, patch: Value| json!({ "op": "update", "kind": kind, "entity": e["id"], "base_rev": e["rev"], "patch": patch });
    let (s, v) = w
        .post("uid", &update(&e, "contact", json!({ "uid": "other" })))
        .await;
    assert_eq!((s, &v["fields"]), (422, &json!(["uid"])), "{v}");
    let mut whole = e["canonical"].clone();
    whole["nicknames"] = json!(["Countess"]);
    let (s, v) = w.post("whole", &update(&e, "contact", whole)).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    let calendar = w.n.google.primary();
    w.n.google.put_event(
        &calendar,
        json!({ "id": "meeting1", "summary": "Meeting", "sequence": 2,
                "start": { "dateTime": "2026-12-01T10:00:00Z", "timeZone": "Etc/UTC" },
                "end": { "dateTime": "2026-12-01T11:00:00Z", "timeZone": "Etc/UTC" },
                "organizer": { "email": "org@example.test" },
                "attendees": [{ "email": "bob@example.test", "responseStatus": "accepted" }] }),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let day = "/v1/entities?kind=event&from=2026-12-01T00:00:00Z&to=2026-12-02T00:00:00Z";
    let id = loop {
        let (s, v) = w.get(day).await;
        assert_eq!(s, 200, "{v}");
        if let Some(id) = v["occurrences"][0]["entity"].as_str() {
            break id.to_owned();
        }
        assert!(Instant::now() < deadline, "the meeting is not read: {v}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (_, e) = w.get(&format!("/v1/entities/{id}")).await;
    let mut people = e["canonical"]["participants"].clone();
    let owner = people
        .as_object()
        .expect("participants")
        .iter()
        .find(|(_, p)| p["roles"]["owner"] == true)
        .map(|(k, _)| k.clone())
        .expect("the organizer");
    people.as_object_mut().expect("participants").remove(&owner);
    let patch = json!({ "participants": people });
    let (s, v) = w.post("organizer", &update(&e, "event", patch)).await;
    let field = format!("participants/{owner}");
    assert_eq!((s, &v["fields"]), (422, &json!([field])), "{v}");
    // Also as one of all, and a value Google's projection happens to say.
    let none = json!({ "participants": null });
    let (s, v) = w.post("nobody", &update(&e, "event", none)).await;
    assert_eq!((s, &v["fields"]), (422, &json!(["participants"])), "{v}");
    let zero = json!({ "sequence": 0 });
    let (s, v) = w.post("sequence", &update(&e, "event", zero)).await;
    assert_eq!((s, &v["fields"]), (422, &json!(["sequence"])), "{v}");
}

/// A list is patched whole: what of it the provider set itself is no edit,
/// wherever it then stands (Google says by `pref` which address is the
/// primary one and takes it from nobody).
#[tokio::test(flavor = "multi_thread")]
async fn a_list_repeats_what_google_set_itself() {
    let w = World::google().await;
    w.n.google.put_contact(json!({
        "names": [{ "displayName": "Ada", "givenName": "Ada" }],
        "emailAddresses": [
            { "value": "a@example.test", "metadata": { "primary": true } },
            { "value": "b@example.test" },
        ],
    }));
    let deadline = Instant::now() + Duration::from_secs(20);
    let id = loop {
        let (s, v) = w.get("/v1/entities?kind=contact").await;
        assert_eq!(s, 200, "{v}");
        if let Some(id) = v["entities"][0]["id"].as_str() {
            break id.to_owned();
        }
        assert!(Instant::now() < deadline, "the contact is not read: {v}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let entity = async || w.get(&format!("/v1/entities/{id}")).await.1;
    let update = |e: &Value, emails: &Value| {
        json!({ "op": "update", "kind": "contact", "entity": id, "base_rev": e["rev"],
                "patch": { "emails": emails } })
    };
    let e = entity().await;
    let emails = e["canonical"]["emails"].clone();
    assert_eq!(emails[0]["pref"], 1, "{e}");

    let mut added = emails.as_array().expect("emails").clone();
    added.insert(0, json!({ "address": "new@example.test" }));
    let (s, v) = w.post("front", &update(&e, &json!(added))).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    let e = entity().await;
    let mut reversed = e["canonical"]["emails"].as_array().expect("emails").clone();
    assert_eq!(reversed.len(), 3, "{e}");
    reversed.reverse();
    let (s, v) = w.post("reversed", &update(&e, &json!(reversed))).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    let e = entity().await;
    let mut second = e["canonical"]["emails"].clone();
    second[1]["pref"] = json!(2);
    let (s, v) = w.post("pref", &update(&e, &second)).await;
    assert_eq!((s, &v["fields"]), (422, &json!(["emails/1/pref"])), "{v}");
}

/// What Google adds to an event made here is no edit: the guests go, one or
/// all of them, though it lists the organizer among them, whom nobody named.
#[tokio::test(flavor = "multi_thread")]
async fn guests_leave_an_event_google_gave_an_organizer() {
    let w = World::google().await;
    let col = w.collection("event").await;
    let guest = |name: &str| json!({ "email": format!("{name}@example.test"), "roles": { "attendee": true } });
    let mut doc = an_event();
    doc["uid"] = json!("party@musubi.test");
    doc["participants"] = json!({ "bob": guest("bob") });
    let create = json!({ "op": "create", "kind": "event", "collection": col, "patch": doc });
    let (s, v) = w.post("party", &create).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let id = v["entity"].as_str().expect("entity").to_owned();
    let calendar = w.n.google.primary();
    let guests = || {
        let events = w.n.google.snapshot(&calendar);
        let event = events.values().next().expect("the event");
        let of = event["attendees"].as_array().cloned();
        let of = of.unwrap_or_default().into_iter();
        of.map(|a| a["email"].as_str().expect("email").to_owned())
            .collect::<Vec<_>>()
    };
    let steps = [
        (
            "add",
            json!({ "bob": guest("bob"), "carol": guest("carol") }),
            2,
        ),
        ("one", json!({ "bob": guest("bob") }), 1),
        ("none", Value::Null, 0),
    ];
    for (key, people, left) in steps {
        let (_, e) = w.get(&format!("/v1/entities/{id}")).await;
        let known = e["canonical"]["participants"].as_object();
        let owner = |p: &Value| p["roles"]["owner"] == true;
        assert!(!known.is_some_and(|k| k.values().any(owner)), "{e}");
        let mut whole = e["canonical"].clone();
        whole["participants"] = people;
        let update = json!({ "op": "update", "kind": "event", "entity": id, "base_rev": e["rev"], "patch": whole });
        let (s, v) = w.post(key, &update).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{key}: {v}");
        assert_eq!(guests().len(), left, "{key}: {:?}", guests());
    }
}

/// Without a due date nothing says that it has no time.
#[tokio::test(flavor = "multi_thread")]
async fn a_google_task_loses_its_due_date() {
    let w = World::google().await;
    let col = w.collection("task").await;
    let due = json!({ "due": "2026-12-01T00:00:00", "showWithoutTime": true });
    let mut patch = due.clone();
    patch["uid"] = json!("milk@musubi.test");
    patch["title"] = json!("milk");
    let create = json!({ "op": "create", "kind": "task", "collection": col, "patch": patch });
    let (s, v) = w.post("milk", &create).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let id = v["entity"].as_str().expect("entity").to_owned();
    let steps = [
        json!({ "due": null, "showWithoutTime": null }),
        due.clone(),
        json!({ "due": null, "showWithoutTime": false }),
        due.clone(),
        json!({ "due": null }),
        due,
    ];
    for (i, patch) in steps.iter().enumerate() {
        let (_, e) = w.get(&format!("/v1/entities/{id}")).await;
        let update = json!({ "op": "update", "kind": "task", "entity": id, "base_rev": e["rev"], "patch": patch });
        let (s, v) = w.post(&format!("step-{i}"), &update).await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{patch}: {v}");
        let (_, e) = w.get(&format!("/v1/entities/{id}")).await;
        let has = e["canonical"].get("due").is_some();
        assert_eq!(has, patch["due"].is_string(), "{patch}: {e}");
    }
    // With a date it does: Google keeps no time, so the flag stays.
    let (_, e) = w.get(&format!("/v1/entities/{id}")).await;
    let update = json!({ "op": "update", "kind": "task", "entity": id, "base_rev": e["rev"],
                         "patch": { "showWithoutTime": null } });
    let (s, v) = w.post("time", &update).await;
    assert_eq!((s, &v["fields"]), (422, &json!(["showWithoutTime"])), "{v}");
}
