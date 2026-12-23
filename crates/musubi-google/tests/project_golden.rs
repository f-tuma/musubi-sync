//! What the Google codecs' `project` keeps of documents richer than Google
//! stores: each case was a counterexample of `project_proptest.rs`
//! (`encode` refused what `project` kept, or read it back differently).
//! `project` drops or approximates it; `encode` writes the projection and
//! still refuses a patch that sets the value itself, naming it.

use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_model::patch::{Map, diff};
use musubi_model::write::{CodecWrite, KindWrite};
use musubi_model::{Contact, Event, Task};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn object(v: Value) -> Map {
    serde_json::from_value(v).expect("an object")
}

/// `project(doc)`, the fields `encode` refuses a create of `doc` for, and
/// the proof that a create of the projection is written.
fn projected<K: KindWrite, C: CodecWrite<K>>(doc: Value) -> (Value, Vec<String>)
where
    K::Canonical: Serialize + DeserializeOwned,
{
    let c: K::Canonical = serde_json::from_value(doc.clone()).expect("a canonical document");
    let p = serde_json::to_value(C::project(&c)).expect("JSON");
    let patch = |v: &Value| -> K::Patch {
        serde_json::from_value(Value::Object(diff(&Map::new(), &object(v.clone())))).expect("patch")
    };
    C::encode(None, &patch(&p)).expect("the projection is written");
    let refused = match C::encode(None, &patch(&doc)) {
        Ok(_) => Vec::new(),
        Err(e) => e.fields,
    };
    (p, refused)
}

fn task(doc: Value) -> (Value, Vec<String>) {
    projected::<Task, TasksCodec>(doc)
}

fn event(doc: Value) -> (Value, Vec<String>) {
    projected::<Event, GoogleCodec>(doc)
}

fn contact(doc: Value) -> (Value, Vec<String>) {
    projected::<Contact, PeopleCodec>(doc)
}

#[test]
fn a_task_keeps_its_title_notes_due_date_and_whether_it_is_done() {
    let (p, refused) = task(json!({
        "uid": "t1", "title": "Tax return", "description": "Box 7",
        "start": "2026-11-10T09:00:00", "due": "2026-11-12T15:00:00",
        "timeZone": "Europe/Prague", "estimatedDuration": "PT2H",
        "progress": "in-process", "progressUpdated": "2026-11-01T08:00:00Z",
        "percentComplete": 40, "priority": 3, "relatedTo": "parent",
        "recurrenceRules": ["FREQ=YEARLY"],
        "recurrenceOverrides": {"2027-11-12T15:00:00": {"excluded": true}},
        "alerts": {"1": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT15M"}}},
        "locations": {"1": {"name": "Office"}}, "keywords": ["money"],
    }));
    assert_eq!(
        p,
        json!({
            "uid": "", "title": "Tax return", "description": "Box 7",
            "due": "2026-11-12T00:00:00", "showWithoutTime": true,
            "progress": "needs-action", "hidden": false, "priority": 0, "sequence": 0,
        })
    );
    assert_eq!(
        refused,
        [
            "alerts",
            "due",
            "estimatedDuration",
            "keywords",
            "locations",
            "percentComplete",
            "priority",
            "progress",
            "progressUpdated",
            "recurrenceOverrides",
            "recurrenceRules",
            "relatedTo",
            "start",
            "timeZone",
        ]
    );
}

#[test]
fn a_done_task_keeps_when_it_was_done() {
    let (p, refused) = task(json!({
        "uid": "t1", "title": "Done", "due": "2026-11-12T00:00:00", "showWithoutTime": true,
        "progress": "completed", "progressUpdated": "2026-11-01T08:00:00Z",
    }));
    assert_eq!(p["progressUpdated"], "2026-11-01T08:00:00Z");
    assert_eq!(refused, [""; 0]);
}

fn timed(extra: Value) -> Value {
    let mut e = object(json!({
        "uid": "e1@example.com", "title": "Review", "start": "2026-11-12T10:00:00",
        "timeZone": "Europe/Prague", "duration": "PT1H",
    }));
    e.extend(object(extra));
    Value::Object(e)
}

#[test]
fn an_event_keeps_one_location_and_googles_statuses() {
    let (p, refused) = event(timed(json!({
        "locations": {"a": {"name": "Room 1"}, "b": {"name": "Room 2"}},
        "status": "cancelled", "privacy": "secret",
    })));
    assert_eq!(p["locations"], json!({"location": {"name": "Room 1"}}));
    assert_eq!(
        (&p["status"], &p["privacy"]),
        (&json!("confirmed"), &json!("private"))
    );
    assert_eq!(refused, ["locations", "privacy", "status"]);
}

#[test]
fn an_all_day_event_lasts_whole_days_from_midnight_without_a_zone() {
    let (p, refused) = event(json!({
        "uid": "e1@example.com", "start": "2026-11-12T09:30:00", "timeZone": "Europe/Prague",
        "showWithoutTime": true, "duration": "PT0S",
    }));
    assert_eq!(p["start"], "2026-11-12T00:00:00");
    assert_eq!(
        (&p["duration"], &p["timeZone"]),
        (&json!("P1D"), &Value::Null)
    );
    assert_eq!(refused, ["duration", "start", "timeZone"]);
    // A length in hours that ends at midnight is the same days.
    let (p, refused) = event(json!({
        "uid": "e1@example.com", "start": "2026-11-12T00:00:00",
        "showWithoutTime": true, "duration": "PT48H",
    }));
    assert_eq!(p["duration"], "P2D");
    assert_eq!(refused, [""; 0]);
}

#[test]
fn a_custom_zone_becomes_the_same_instants_in_utc() {
    let (p, refused) = event(timed(json!({
        "timeZone": "/Custom", "timeZones": {"/Custom": "CET-1CEST,M3.5.0,M10.5.0/3"},
        "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        "recurrenceOverrides": {"2026-11-13T10:00:00": {"excluded": true}},
    })));
    assert_eq!(
        (&p["start"], &p["timeZone"]),
        (&json!("2026-11-12T09:00:00"), &json!("Etc/UTC"))
    );
    assert_eq!(
        p["recurrenceOverrides"],
        json!({"2026-11-13T09:00:00": {"excluded": true}})
    );
    assert_eq!(p.get("timeZones"), None);
    assert_eq!(refused, ["timeZone"]);
}

#[test]
fn a_time_in_a_daylight_saving_gap_is_the_time_after_it() {
    let (p, refused) = event(json!({
        "uid": "e1@example.com", "start": "2026-03-01T02:30:00",
        "timeZone": "America/New_York", "duration": "PT1H",
        "recurrenceRules": ["FREQ=WEEKLY;COUNT=3"],
        "recurrenceOverrides": {"2026-03-08T02:30:00": {"excluded": true}},
    }));
    assert_eq!(
        p["recurrenceOverrides"],
        json!({"2026-03-08T03:30:00": {"excluded": true}})
    );
    assert_eq!(refused, ["recurrenceOverrides/2026-03-08T02:30:00"]);
    let (p, refused) = event(json!({
        "uid": "e1@example.com", "start": "2026-03-08T02:30:00",
        "timeZone": "America/New_York", "duration": "PT1H",
    }));
    assert_eq!(p["start"], "2026-03-08T03:30:00");
    assert_eq!(refused, ["start"]);
}

fn alert(trigger: Value, action: &str) -> Value {
    json!({"trigger": trigger, "action": action})
}

fn offset(offset: &str, relative_to: &str) -> Value {
    json!({"@type": "OffsetTrigger", "offset": offset, "relativeTo": relative_to})
}

#[test]
fn reminders_are_whole_minutes_before_the_start() {
    let (p, refused) = event(timed(json!({"alerts": {
        "a": alert(offset("-PT15M", "start"), "display"),
        "b": alert(offset("-PT90M", "end"), "email"),
        "b2": alert(offset("-PT10M", "end"), "display"),
        "c": alert(offset("-PT90S", "start"), "display"),
        "d": alert(offset("PT5M", "start"), "display"),
        // 10:00 in Prague is 09:00 UTC.
        "e": alert(json!({"@type": "AbsoluteTrigger", "when": "2026-11-12T08:30:00Z"}), "display"),
        "f": alert(offset("-PT720H", "start"), "display"),
    }, "useDefaultAlerts": true})));
    let minutes: Vec<(Value, Value)> = p["alerts"]
        .as_object()
        .expect("alerts")
        .values()
        .map(|a| (a["trigger"]["offset"].clone(), a["action"].clone()))
        .collect();
    assert_eq!(
        minutes,
        [
            (json!("-PT15M"), json!("display")),
            (json!("-PT30M"), json!("email")),
            (json!("-PT2M"), json!("display")),
            (json!("-PT30M"), json!("display")),
            (json!("-PT672H"), json!("display")),
        ]
    );
    assert_eq!(p["useDefaultAlerts"], false);
    assert_eq!(
        refused,
        [
            "alerts/b",
            "alerts/b2",
            "alerts/c",
            "alerts/d",
            "alerts/e",
            "alerts/f",
            "useDefaultAlerts"
        ]
    );
}

#[test]
fn a_reminder_at_a_fixed_instant_of_a_series_is_dropped() {
    let (p, refused) = event(timed(json!({
        "recurrenceRules": ["FREQ=DAILY"],
        "alerts": {"1": alert(json!({"@type": "AbsoluteTrigger", "when": "2026-11-12T08:30:00Z"}), "display")},
    })));
    assert_eq!(p.get("alerts"), None);
    assert_eq!(refused, ["alerts/1"]);
}

#[test]
fn attendees_have_an_address_one_of_two_roles_and_googles_replies() {
    let person = |email: Value, role: &str, status: &str| json!({"email": email, "roles": {role: true}, "participationStatus": status});
    let (p, refused) = event(timed(json!({"participants": {
        "a": person(json!("ann@example.com"), "chair", "accepted"),
        "b": person(json!("bob@example.com"), "attendee", "delegated"),
        "c": person(Value::Null, "attendee", "accepted"),
        "d": person(json!("dan@example.com"), "optional", "declined"),
    }})));
    let got = p["participants"].as_object().expect("participants");
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        ["ann@example.com", "bob@example.com", "dan@example.com"]
    );
    assert_eq!(got["ann@example.com"]["roles"], json!({"attendee": true}));
    assert_eq!(
        got["bob@example.com"]["participationStatus"],
        "needs-action"
    );
    assert_eq!(got["dan@example.com"]["roles"], json!({"optional": true}));
    assert_eq!(
        refused,
        [
            "participants/a/roles",
            "participants/b/participationStatus",
            "participants/c"
        ]
    );
}

#[test]
fn a_changed_occurrence_keeps_what_an_event_of_its_own_stores() {
    let series = timed(json!({
        "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        "recurrenceOverrides": {
            "2026-11-13T10:00:00": {"title": "Moved", "privacy": "secret"},
            "2026-11-14T10:00:00": {"sequence": 5},
            "2026-11-15T10:00:00": {"excluded": true, "title": "Gone"},
        },
    }));
    let c = serde_json::from_value(series).expect("an event");
    let p = serde_json::to_value(GoogleCodec::project(&c)).expect("JSON");
    assert_eq!(
        p["recurrenceOverrides"],
        json!({
            "2026-11-13T10:00:00": {"title": "Moved", "privacy": "private"},
            "2026-11-15T10:00:00": {"excluded": true},
        })
    );
}

/// An occurrence is an event of its own at Google, the series' instance,
/// which exists once the series does: the series is created first, the
/// changed occurrence follows as an update.
#[test]
fn a_changed_occurrence_is_written_once_its_series_exists() {
    let plain = timed(json!({"recurrenceRules": ["FREQ=DAILY;COUNT=5"]}));
    let patch = |from: &Map, to: &Value| {
        serde_json::from_value(Value::Object(diff(from, &object(to.clone())))).expect("patch")
    };
    let mut changed = object(plain.clone());
    changed.insert(
        "recurrenceOverrides".into(),
        json!({"2026-11-13T10:00:00": {"title": "Moved"}}),
    );
    let changed = Value::Object(changed);
    let refused = GoogleCodec::encode(None, &patch(&Map::new(), &changed)).unwrap_err();
    assert_eq!(refused.fields, ["recurrenceOverrides/2026-11-13T10:00:00"]);
    let created = GoogleCodec::encode(None, &patch(&Map::new(), &plain)).expect("the series");
    let mut stored: Map = serde_json::from_slice(&created.body).expect("JSON");
    stored.insert("id".into(), json!("series"));
    let stored = musubi_model::Raw {
        media_type: created.media_type,
        body: serde_json::to_vec(&stored).expect("JSON"),
    };
    let base = serde_json::to_value(GoogleCodec::project(
        &serde_json::from_value(plain).expect("an event"),
    ))
    .expect("JSON");
    let body = GoogleCodec::encode(Some(&stored), &patch(&object(base), &changed))
        .expect("the changed occurrence");
    let body: Value = serde_json::from_slice(&body.body).expect("JSON");
    assert_eq!(body["musubi.instances"][0]["id"], "20261113T090000Z");
    assert_eq!(
        body["musubi.instances"][0]["patch"],
        json!({"summary": "Moved"})
    );
}

#[test]
fn a_contact_is_a_person_with_one_name_of_five_parts() {
    let part = |kind: &str, value: &str| json!({"kind": kind, "value": value});
    let (p, refused) = contact(json!({
        "uid": "c1", "kind": "org",
        "name": {"full": "Dr Ana Maria Silva Santos Jr", "components": [
            part("surname", "Silva"), part("given", "Ana"), part("given", "Maria"),
            part("surname2", "Santos"), part("generation", "Jr"), part("title", "Dr"),
        ]},
    }));
    assert_eq!(p["kind"], "individual");
    assert_eq!(
        p["name"]["components"],
        json!([
            part("title", "Dr"),
            part("given", "Ana Maria"),
            part("surname", "Silva")
        ])
    );
    assert_eq!(refused, ["kind", "name/components"]);
}

#[test]
fn contact_entries_take_googles_types() {
    let (p, refused) = contact(json!({
        "uid": "c1",
        "emails": [
            {"address": "a@example.com", "contexts": ["private", "work"], "pref": 1},
            {"address": "b@example.com", "contexts": ["work"], "label": "Club"},
        ],
        "phones": [
            {"number": "+1", "contexts": ["private"], "features": ["cell"]},
            {"number": "+2", "features": ["voice"]},
            {"number": "+3", "contexts": ["work"], "features": ["cell"]},
        ],
        "addresses": [{"street": "Main 1", "contexts": ["private", "work"]}, {}],
        "organizations": [{"name": "Acme", "units": ["R&D", "Lab"]}, {}],
    }));
    assert_eq!(
        p["emails"],
        json!([
            {"address": "a@example.com", "contexts": ["private"]},
            {"address": "b@example.com", "label": "Club"},
        ])
    );
    assert_eq!(
        p["phones"],
        json!([
            {"number": "+1", "contexts": ["private"]},
            {"number": "+2"},
            {"number": "+3", "contexts": ["work"], "features": ["cell"]},
        ])
    );
    assert_eq!(
        p["addresses"],
        json!([{"street": "Main 1", "contexts": ["private"]}])
    );
    assert_eq!(
        p["organizations"],
        json!([{"name": "Acme", "units": ["R&D"]}])
    );
    assert_eq!(
        refused,
        [
            "addresses/0",
            "emails/0",
            "emails/1",
            "organizations/0",
            "organizations/1",
            "phones/0",
            "phones/1"
        ]
    );
}

#[test]
fn a_contact_has_one_note_and_one_birthday() {
    let day = |kind: &str, month: u8| json!({"kind": kind, "date": {"month": month, "day": 6}});
    let (p, refused) = contact(json!({
        "uid": "c1", "notes": ["first", "", "second"], "nicknames": ["", "Al"],
        "anniversaries": [day("birth", 3), day("birth", 3), day("wedding", 5), day("birth", 4)],
        "onlineServices": [{"uri": "xmpp:al@example.org"}],
        "photos": [{"source": "uri", "uri": "https://example.org/p.jpg"}],
    }));
    assert_eq!(p["notes"], json!(["first\nsecond"]));
    assert_eq!(p["nicknames"], json!(["Al"]));
    assert_eq!(p["anniversaries"], json!([day("birth", 3)]));
    assert_eq!((p.get("onlineServices"), p.get("photos")), (None, None));
    assert_eq!(
        refused,
        [
            "anniversaries/2",
            "anniversaries/3",
            "notes",
            "onlineServices",
            "photos"
        ]
    );
}

/// An entry is matched by what it is, never by where it stands: with the
/// first address gone, the second keeps its own `metadata` (it used to take
/// the first one's), and a changed entry keeps its fields.
#[test]
fn a_list_entry_keeps_its_fields_wherever_it_stands() {
    let person = json!({
        "resourceName": "people/c1",
        "addresses": [
            {"streetAddress": "First 1", "metadata": {"source": {"id": "a"}}},
            {"streetAddress": "Second 2", "metadata": {"source": {"id": "b"}}, "formattedType": "Home"},
        ],
        "emailAddresses": [
            {"value": "a@example.com", "metadata": {"source": {"id": "c"}}},
            {"value": "b@example.com", "metadata": {"source": {"id": "d"}}},
        ],
    });
    let base = musubi_model::Raw {
        media_type: musubi_model::remote::MediaType::Json,
        body: serde_json::to_vec(&person).expect("JSON"),
    };
    let patch = |p: Value| serde_json::from_value(p).expect("patch");
    let out =
        PeopleCodec::encode(Some(&base), &patch(json!({"addresses/0": null}))).expect("written");
    let out: Value = serde_json::from_slice(&out.body).expect("JSON");
    assert_eq!(out["addresses"], json!([person["addresses"][1]]));
    assert_eq!(out["emailAddresses"], person["emailAddresses"]);
    let work = json!({"emails": [{"address": "b@example.com", "contexts": ["work"]}]});
    let out = PeopleCodec::encode(Some(&base), &patch(work)).expect("written");
    let out: Value = serde_json::from_slice(&out.body).expect("JSON");
    assert_eq!(
        out["emailAddresses"],
        json!([{"value": "b@example.com", "type": "work", "metadata": {"source": {"id": "d"}}}])
    );
}

/// A list edit is made on the entries Google gave us: one that stays is
/// copied value for value, with what no member reads (a PO box, a country
/// code, `metadata`, a type of Google's own); a changed one gets only the
/// field that changed; and where an entry would have to go without the
/// documents saying what became of it, the edit is refused.
#[test]
fn a_list_edit_keeps_the_entries_google_gave_us() {
    let person = json!({
        "resourceName": "people/c1",
        "addresses": [
            {"type": "home", "poBox": "12", "streetAddress": "Dlouha 1", "extendedAddress": "Apt 3", "city": "Praha",
             "country": "CZ", "countryCode": "CZ", "formattedType": "Home", "metadata": {"source": {"id": "a"}}},
            {"type": "work", "streetAddress": "Kratka 2", "city": "Brno", "metadata": {"source": {"id": "b"}}},
        ],
        "phoneNumbers": [
            {"value": "+420 111", "type": "googleVoice", "metadata": {"source": {"id": "c"}}},
            {"value": "+420 222", "type": "work", "metadata": {"source": {"id": "d"}}},
        ],
        "organizations": [
            {"name": "Acme", "title": "Engineer", "jobDescription": "Builds", "startDate": {"year": 2020}},
            {"name": "Globex"},
        ],
    });
    let base = musubi_model::Raw {
        media_type: musubi_model::remote::MediaType::Json,
        body: serde_json::to_vec(&person).expect("JSON"),
    };
    let encode = |p: Value| {
        PeopleCodec::encode(Some(&base), &serde_json::from_value(p).expect("patch"))
            .map(|raw| serde_json::from_slice::<Value>(&raw.body).expect("JSON"))
            .map_err(|e| e.fields)
    };
    let out = encode(json!({"addresses/1": null})).expect("written");
    assert_eq!(out["addresses"], json!([person["addresses"][0]]));
    let out = encode(json!({"addresses/2": {"street": "Nova 3"}})).expect("written");
    assert_eq!(out["addresses"][0], person["addresses"][0]);
    assert_eq!(out["addresses"][1], person["addresses"][1]);
    let out = encode(json!({"phones/1": null})).expect("written");
    assert_eq!(out["phoneNumbers"], json!([person["phoneNumbers"][0]]));
    // A new number keeps the type of Google's own and the metadata.
    let out = encode(json!({"phones/0/number": "+420 999"})).expect("written");
    assert_eq!(
        out["phoneNumbers"][0],
        json!({"value": "+420 999", "type": "googleVoice", "metadata": {"source": {"id": "c"}}})
    );
    // Renamed, the organization keeps its other fields, also while the
    // other one goes.
    let out = encode(json!({"organizations/0/name": "Acme s.r.o."})).expect("written");
    assert_eq!(out["organizations"][0]["jobDescription"], "Builds");
    assert_eq!(out["organizations"][1], person["organizations"][1]);
    let renamed = json!({"organizations": [{"name": "Acme s.r.o."}], "titles": ["Engineer"]});
    let out = encode(renamed).expect("written");
    let acme = json!({"name": "Acme s.r.o.", "title": "Engineer", "jobDescription": "Builds", "startDate": {"year": 2020}});
    assert_eq!(out["organizations"], json!([acme]));
    // The street of an address with a PO box: the lines go back to their
    // fields, and the rest of the entry stays.
    let out = encode(json!({"addresses/0/street": "12\nDlouha 5\nApt 3"})).expect("written");
    assert_eq!(out["addresses"][0]["streetAddress"], "Dlouha 5");
    assert_eq!(out["addresses"][0]["poBox"], "12");
    assert_eq!(out["addresses"][0]["countryCode"], "CZ");
    let out = encode(json!({"addresses/0/street": "Nova 9"})).expect("written");
    assert_eq!(out["addresses"][0]["streetAddress"], "Nova 9");
    assert_eq!(out["addresses"][0].get("poBox"), None);
    assert_eq!(out["addresses"][0]["countryCode"], "CZ");
}
