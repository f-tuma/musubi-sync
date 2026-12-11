//! Golden `encode` fixtures for the three Google kinds (plan K5): a create
//! from a full item and an update over a live T13 response, which must keep
//! every field it does not patch.

use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch};
use musubi_model::{CalendarEvent, Raw};
use serde_json::{Map, Value, json};

/// The response body of a T13 live fixture.
fn live(name: &str) -> Raw {
    let path = format!(
        "{}/tests/fixtures/live/t13/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let v: Value = serde_json::from_slice(&text).unwrap();
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(&v["body"]).unwrap(),
    }
}

fn map(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("not an object"),
    }
}

fn json(raw: &Raw) -> Value {
    serde_json::from_slice(&raw.body).unwrap()
}

/// Fields of `after` that differ from `before`, `null` for removed ones.
fn changed(before: &Raw, after: &Raw) -> Value {
    let (b, a) = (map(json(before)), map(json(after)));
    let mut out = Map::new();
    for k in b.keys().chain(a.keys()) {
        if b.get(k) != a.get(k) {
            out.insert(k.clone(), a.get(k).cloned().unwrap_or(Value::Null));
        }
    }
    Value::Object(out)
}

#[test]
fn event_create() {
    let patch = json!({
        "uid": "u1@musubi",
        "title": "Standup",
        "description": "Daily",
        "locations": { "l": { "name": "Room 1" } },
        "start": "2026-12-07T09:00:00",
        "timeZone": "Europe/Prague",
        "duration": "PT30M",
        "freeBusyStatus": "free",
        "recurrenceRules": ["FREQ=WEEKLY;BYDAY=MO"],
        "participants": { "c": { "email": "c@example.com", "name": "C", "roles": { "attendee": true, "optional": true } } },
        "alerts": { "a": { "trigger": { "@type": "OffsetTrigger", "offset": "-PT10M" } } },
    });
    let raw = GoogleCodec::encode(None, &EventPatch(map(patch))).unwrap();
    insta::assert_json_snapshot!(json(&raw));
}

#[test]
fn event_update() {
    let base = live("calendar.events.insert");
    let patch = map(json!({ "title": "Retro", "duration": "PT1H" }));
    let raw = GoogleCodec::encode(Some(&base), &EventPatch(patch)).unwrap();
    insta::assert_json_snapshot!(changed(&base, &raw));
    // `lift` of the result gives the patch back.
    let lifted = GoogleCodec::lift(&decode_event(&base), &raw).unwrap();
    assert_eq!(lifted.0.get("title"), Some(&json!("Retro")));
}

fn decode_event(raw: &Raw) -> CalendarEvent {
    match GoogleCodec::decode(raw) {
        Decoded::Canonical(e) => e,
        _ => panic!("decode"),
    }
}

#[test]
fn task_create() {
    let patch =
        json!({ "uid": "t", "title": "Milk", "description": "2 l", "due": "2026-12-01T00:00:00" });
    let raw = TasksCodec::encode(None, &TaskPatch(map(patch))).unwrap();
    insta::assert_json_snapshot!(json(&raw));
}

#[test]
fn task_update() {
    let base = live("tasks.insert");
    let patch = map(json!({ "progress": "completed", "progressUpdated": "2026-12-02T10:00:00Z" }));
    let raw = TasksCodec::encode(Some(&base), &TaskPatch(patch)).unwrap();
    insta::assert_json_snapshot!(changed(&base, &raw));
}

#[test]
fn contact_create() {
    let patch = json!({
        "uid": "c",
        "name": {
            "components": [{ "kind": "given", "value": "Ada" }, { "kind": "surname", "value": "Lovelace" }],
            "full": "Ada Lovelace",
        },
        "emails": [{ "address": "ada@example.com", "contexts": ["work"] }],
        "phones": [{ "number": "+1 202 555 0100", "features": ["cell"], "contexts": ["work"] }],
        "notes": ["Analyst"],
    });
    let raw = PeopleCodec::encode(None, &ContactPatch(map(patch))).unwrap();
    insta::assert_json_snapshot!(json(&raw));
}

#[test]
fn contact_update() {
    let base = live("people.createContact.clientData");
    let patch =
        map(json!({ "nicknames": ["Countess"], "emails": [{ "address": "ada@example.com" }] }));
    let raw = PeopleCodec::encode(Some(&base), &ContactPatch(patch)).unwrap();
    // `names`, `clientData` and `metadata` stay as Google sent them.
    insta::assert_json_snapshot!(changed(&base, &raw));
}

#[test]
fn unwritable_members_are_refused_by_name() {
    let base = live("calendar.events.insert");
    let patch = map(json!({ "privacy": "secret" }));
    let err = GoogleCodec::encode(Some(&base), &EventPatch(patch)).unwrap_err();
    assert_eq!(err.fields, ["privacy"]);
    let base = live("tasks.insert");
    let patch = map(json!({ "progress": "in-process" }));
    let err = TasksCodec::encode(Some(&base), &TaskPatch(patch)).unwrap_err();
    assert_eq!(err.fields, ["progress"]);
}

fn name(order: &[(&str, &str)]) -> Value {
    let components: Vec<Value> = order
        .iter()
        .map(|(kind, value)| json!({ "kind": kind, "value": value }))
        .collect();
    json!({ "components": components, "full": "Ada Lovelace" })
}

/// People keeps no order of the components: a name in any order is written
/// and decodes in People's (given, surname).
#[test]
fn name_components_round_trip_in_either_order() {
    let given_first = [("given", "Ada"), ("surname", "Lovelace")];
    let surname_first = [("surname", "Lovelace"), ("given", "Ada")];
    for (create, update) in [(given_first, surname_first), (surname_first, given_first)] {
        let card = map(json!({ "uid": "c", "name": name(&create) }));
        let raw = PeopleCodec::encode(None, &ContactPatch(card))
            .unwrap_or_else(|e| panic!("create {create:?}: {e}"));
        // As People answers the create.
        let mut stored = json(&raw);
        stored["resourceName"] = json!("people/c1");
        let raw = Raw {
            media_type: MediaType::Json,
            body: serde_json::to_vec(&stored).unwrap(),
        };
        let mut changed = update;
        changed[0].1 = if changed[0].0 == "given" {
            "Augusta"
        } else {
            "Byron"
        };
        let patch = map(json!({ "name": name(&changed) }));
        let raw = PeopleCodec::encode(Some(&raw), &ContactPatch(patch))
            .unwrap_or_else(|e| panic!("update {changed:?}: {e}"));
        let Decoded::Canonical(c) = <PeopleCodec as Codec<musubi_model::Contact>>::decode(&raw)
        else {
            panic!("decodes");
        };
        let kinds: Vec<Value> = serde_json::to_value(&c.name.expect("name").components)
            .expect("json")
            .as_array()
            .expect("list")
            .iter()
            .map(|c| c["kind"].clone())
            .collect();
        assert_eq!(kinds, [json!("given"), json!("surname")]);
    }
}
