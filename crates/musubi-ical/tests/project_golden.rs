//! What the iCalendar and vCard codecs' `project` keeps, and shapes it keeps that
//! `encode` did not write: each case was a counterexample of
//! `project_proptest.rs`.

use std::collections::BTreeSet;

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::patch::{Map, diff};
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, KindWrite};
use musubi_model::{Contact, ContactCard, Event, Raw, Task};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn object(v: Value) -> Map {
    serde_json::from_value(v).expect("an object")
}

fn project<K: KindWrite>(doc: Value) -> Value
where
    IcalCodec: CodecWrite<K>,
    K::Canonical: Serialize + DeserializeOwned,
{
    let c: K::Canonical = serde_json::from_value(doc).expect("a canonical document");
    serde_json::to_value(<IcalCodec as CodecWrite<K>>::project(&c)).expect("JSON")
}

/// The body of a create of `project(doc)`, which reads back as it.
fn created<K: KindWrite>(doc: Value) -> String
where
    IcalCodec: CodecWrite<K>,
    K::Canonical: Serialize + DeserializeOwned,
{
    let p = project::<K>(doc);
    let mut patch = diff(&Map::new(), &object(p.clone()));
    patch.insert("updated".into(), json!("2026-11-12T10:00:00Z"));
    let patch = serde_json::from_value(Value::Object(patch)).expect("patch");
    let raw =
        <IcalCodec as CodecWrite<K>>::encode(None, &patch).expect("the projection is written");
    let base: K::Canonical = serde_json::from_value(p).expect("canonical");
    let lifted = <IcalCodec as CodecWrite<K>>::lift(&base, &raw).expect("lifts");
    let mut lifted = object(serde_json::to_value(lifted).expect("JSON"));
    lifted.remove("updated");
    assert_eq!(lifted, Map::new(), "reads back as the projection");
    String::from_utf8(raw.body).expect("utf-8")
}

/// The fields a create of `doc` as it is, is refused for.
fn refused(doc: Value) -> Vec<String> {
    let mut patch = object(doc);
    patch.insert("updated".into(), json!("2026-11-12T10:00:00Z"));
    match <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(patch)) {
        Ok(_) => Vec::new(),
        Err(e) => e.fields,
    }
}

fn timed(extra: Value) -> Value {
    let mut e = object(json!({
        "uid": "e1@example.com", "title": "Review", "start": "2026-11-12T10:00:00",
        "timeZone": "Europe/Prague", "duration": "PT1H",
    }));
    e.extend(object(extra));
    Value::Object(e)
}

fn person(email: Value, name: &str, roles: &[&str]) -> Value {
    let roles: Map = roles
        .iter()
        .map(|r| ((*r).to_owned(), json!(true)))
        .collect();
    json!({"email": email, "name": name, "roles": roles})
}

#[test]
fn members_take_the_form_a_read_gives() {
    let doc = timed(json!({
        "locations": {"x": {"name": "Room 1"}, "y": {"name": "Room 2"}},
        "alerts": {
            "late": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT5M"}, "action": "email"},
            "early": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT1H"}},
        },
        "recurrenceRules": ["FREQ=DAILY;INTERVAL=2;UNTIL=20281231T225959Z", "not a rule"],
        "useDefaultAlerts": true,
        "duration": "P1D",
    }));
    let p = project::<Event>(doc.clone());
    assert_eq!(p["locations"], json!({"location": {"name": "Room 1"}}));
    assert_eq!(p["alerts"]["1"]["trigger"]["offset"], "-PT1H");
    assert_eq!(p["alerts"]["2"]["action"], "display");
    assert_eq!(
        p["recurrenceRules"],
        json!(["FREQ=DAILY;UNTIL=20281231T225959Z;INTERVAL=2"])
    );
    assert_eq!(
        (&p["useDefaultAlerts"], &p["duration"]),
        (&json!(false), &json!("PT24H"))
    );
    assert_eq!(
        refused(doc),
        ["alerts/late/action", "locations", "recurrenceRules"]
    );
    created::<Event>(p);
}

#[test]
fn participants_are_one_line_each_under_their_address() {
    let doc = timed(json!({"participants": {
        "a": person(json!("Ann@Example.com"), "Ann \"A\" \\ ^Lee", &["attendee", "chair"]),
        "b": person(json!("bob@example.com"), "Bob", &["owner"]),
        "c": person(json!("cy@example.com"), "Cy", &["owner", "optional"]),
        "d": person(Value::Null, "Dee", &["attendee"]),
        "urn:uuid:1": person(Value::Null, "Room", &["informational"]),
    }}));
    let p = project::<Event>(doc.clone());
    let got = p["participants"].as_object().expect("participants");
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        [
            "ann@example.com",
            "bob@example.com",
            "cy@example.com",
            "urn:uuid:1"
        ]
    );
    assert_eq!(got["ann@example.com"]["name"], "Ann 'A' / Lee");
    // `CHAIR` says `attendee` too, so nothing of these roles is refused.
    assert_eq!(got["ann@example.com"]["roles"], json!({"chair": true}));
    assert_eq!(got["bob@example.com"]["participationStatus"], "accepted");
    // One ORGANIZER: the second owner is an attendee only.
    assert_eq!(got["cy@example.com"]["roles"], json!({"optional": true}));
    assert_eq!(
        refused(doc),
        [
            "participants/a/name",
            "participants/c/roles",
            "participants/d"
        ]
    );
    let body = created::<Event>(p);
    assert!(
        body.contains("ORGANIZER;CN=Bob:mailto:bob@example.com"),
        "{body}"
    );
    assert!(
        body.contains("ATTENDEE;CN=Ann 'A' / Lee;ROLE=CHAIR:mailto:Ann@Example.com"),
        "{body}"
    );
    assert!(
        body.contains("ATTENDEE;CN=Room;ROLE=NON-PARTICIPANT:urn:uuid:1"),
        "{body}"
    );
}

/// Every combination of roles is stored whole or refused. [`created`] checks
/// that the projection is what the codec reads back.
#[test]
fn roles_are_refused_exactly_when_the_body_loses_one() {
    const ROLES: [&str; 5] = ["attendee", "optional", "chair", "informational", "owner"];
    // `OPT-PARTICIPANT` and `CHAIR` take part, `NON-PARTICIPANT` does not
    // (RFC 5545, 3.2.16).
    let told = |roles: &[&str]| -> BTreeSet<String> {
        let attends = roles.iter().any(|r| ["optional", "chair"].contains(r));
        let implied = attends.then_some("attendee");
        let all = roles.iter().copied().chain(implied);
        all.map(str::to_owned).collect()
    };
    let mut stored = Vec::new();
    for set in 1..1u32 << ROLES.len() {
        let has = |(i, r): (usize, &&'static str)| (set >> i & 1 == 1).then_some(*r);
        let roles: Vec<&str> = ROLES.iter().enumerate().filter_map(has).collect();
        let guest = person(json!("ann@x.test"), "Ann", &roles);
        let doc = timed(json!({ "participants": { "ann@x.test": guest } }));
        let p = project::<Event>(doc.clone());
        let read = p["participants"]["ann@x.test"]["roles"].as_object();
        let read: Vec<&str> = read.expect("roles").keys().map(String::as_str).collect();
        created::<Event>(p.clone());
        let whole = told(&read) == told(&roles);
        let expected: &[&str] = match whole {
            true => &[],
            false => &["participants/ann@x.test/roles"],
        };
        assert_eq!(refused(doc), expected, "{roles:?} reads back as {read:?}");
        if whole {
            stored.push(roles.join(" "));
        }
    }
    let guests = [
        "attendee",
        "optional",
        "attendee optional",
        "chair",
        "attendee chair",
        "informational",
    ];
    let mut expected: Vec<String> = guests.map(str::to_owned).into();
    expected.push("owner".to_owned());
    expected.extend(guests.map(|g| format!("{g} owner")));
    assert_eq!(stored, expected);
}

#[test]
fn an_all_day_event_starts_at_midnight_without_a_zone() {
    let doc = json!({
        "uid": "e1@example.com", "start": "2026-11-12T09:30:00", "timeZone": "Europe/Prague",
        "showWithoutTime": true, "duration": "PT36H",
        "recurrenceRules": ["FREQ=DAILY;COUNT=3"],
        "recurrenceOverrides": {"2026-11-13T09:30:00": {"excluded": true}},
    });
    let p = project::<Event>(doc.clone());
    assert_eq!(
        (&p["start"], &p["duration"]),
        (&json!("2026-11-12T00:00:00"), &json!("P1D"))
    );
    assert_eq!(p.get("timeZone"), Some(&Value::Null));
    assert_eq!(
        p["recurrenceOverrides"],
        json!({"2026-11-13T00:00:00": {"excluded": true}})
    );
    assert_eq!(
        refused(doc),
        [
            "duration",
            "recurrenceOverrides/2026-11-13T09:30:00",
            "start",
            "timeZone"
        ]
    );
    let body = created::<Event>(p);
    assert!(body.contains("EXDATE;VALUE=DATE:20261113"), "{body}");
}

#[test]
fn a_custom_zone_is_written_with_its_vtimezone() {
    let doc = timed(json!({
        "timeZone": "/Custom", "timeZones": {"/Custom": "CET-1CEST,M3.5.0,M10.5.0/3"},
    }));
    let p = project::<Event>(doc);
    assert_eq!(
        p["timeZones"],
        json!({"/Custom": "CET-1CEST-2,M3.5.0/2,M10.5.0/3"})
    );
    let body = created::<Event>(p);
    assert!(body.contains("TZID:Custom\r\n"), "{body}");
    assert!(
        body.contains("RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"),
        "{body}"
    );
    assert!(
        body.contains("DTSTART;TZID=Custom:20261112T100000"),
        "{body}"
    );
    // Without its rule there is no VTIMEZONE to write: the wall time stays.
    let lone = timed(json!({"timeZone": "/Custom"}));
    assert_eq!(
        project::<Event>(lone.clone()).get("timeZone"),
        Some(&Value::Null)
    );
    assert_eq!(refused(lone), ["timeZone"]);
}

#[test]
fn added_dates_excluded_rules_and_changed_occurrences_are_created() {
    let body = created::<Event>(timed(json!({
        "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        "excludedRecurrenceRules": ["FREQ=WEEKLY;BYDAY=SA"],
        "recurrenceOverrides": {
            "2026-11-13T10:00:00": {"title": "Moved", "start": "2026-11-13T12:00:00"},
            "2026-11-14T10:00:00": {"excluded": true},
            "2026-11-20T15:00:00": {},
            "2026-11-15T10:00:00": {"status": "cancelled"},
        },
    })));
    assert!(body.contains("EXRULE:FREQ=WEEKLY;BYDAY=SA"), "{body}");
    assert!(
        body.contains("RDATE;TZID=Europe/Prague:20261120T150000"),
        "{body}"
    );
    assert!(
        body.contains("RECURRENCE-ID;TZID=Europe/Prague:20261113T100000"),
        "{body}"
    );
    // A cancelled occurrence reads as an excluded one.
    assert_eq!(
        body.matches("EXDATE;TZID=Europe/Prague:").count(),
        2,
        "{body}"
    );
}

fn update<K: KindWrite>(base: &str, from: Value, to: Value) -> Result<String, Vec<String>>
where
    IcalCodec: CodecWrite<K>,
    K::Canonical: Serialize + DeserializeOwned,
{
    let (from, to) = (object(project::<K>(from)), object(project::<K>(to)));
    let mut change = diff(&from, &to);
    change.remove("updated");
    let patch = serde_json::from_value(Value::Object(change)).expect("patch");
    let raw = Raw {
        media_type: musubi_model::remote::MediaType::Calendar,
        body: base.as_bytes().to_vec(),
    };
    match <IcalCodec as CodecWrite<K>>::encode(Some(&raw), &patch) {
        Ok(out) => Ok(String::from_utf8(out.body).expect("utf-8")),
        Err(e) => Err(e.fields),
    }
}

/// Another zone or date form, and a moved series whose overrides the patch
/// replaces: the time lines are written anew, the other lines stay.
#[test]
fn a_series_takes_another_time_frame_with_its_new_overrides() {
    let a = timed(json!({
        "description": "Weekly sync",
        "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        "recurrenceOverrides": {
            "2026-11-13T10:00:00": {"title": "Moved"},
            "2026-11-14T10:00:00": {"excluded": true},
        },
    }));
    let base = created::<Event>(a.clone());
    let b = json!({
        "uid": "e1@example.com", "title": "Review", "description": "Weekly sync",
        "start": "2026-12-01T00:00:00", "showWithoutTime": true, "duration": "P1D",
        "recurrenceRules": ["FREQ=WEEKLY;COUNT=4"],
        "recurrenceOverrides": {
            "2026-12-08T00:00:00": {"title": "Shorter"},
            "2026-12-15T00:00:00": {"excluded": true},
        },
    });
    let out = update::<Event>(&base, a.clone(), b).expect("written");
    assert!(out.contains("DTSTART;VALUE=DATE:20261201"), "{out}");
    assert!(out.contains("EXDATE;VALUE=DATE:20261215"), "{out}");
    assert!(out.contains("RECURRENCE-ID;VALUE=DATE:20261208"), "{out}");
    assert!(
        !out.contains("VTIMEZONE") && !out.contains("20261113"),
        "{out}"
    );
    assert!(out.contains("DESCRIPTION:Weekly sync"), "{out}");
    // Overrides that stay as they were are keyed by the old times: refused.
    let mut moved = object(a.clone());
    moved.insert("start".into(), json!("2026-11-12T11:00:00"));
    assert_eq!(
        update::<Event>(&base, a, Value::Object(moved)),
        Err(vec!["start".to_owned(), "recurrenceOverrides".to_owned()])
    );
}

#[test]
fn a_task_keeps_its_parent_and_repeats_from_its_due_time() {
    let doc = json!({
        "uid": "t1", "title": "Water the plants", "due": "2026-11-12T00:00:00",
        "showWithoutTime": true, "relatedTo": "parent-1", "hidden": true,
        "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
        "recurrenceOverrides": {"2026-11-14T00:00:00": {"excluded": true}},
        "locations": {"1": {"name": "Balcony"}},
    });
    let body = created::<Task>(doc.clone());
    assert!(body.contains("RELATED-TO:parent-1"), "{body}");
    assert!(body.contains("EXDATE;VALUE=DATE:20261114"), "{body}");
    assert_eq!(project::<Task>(doc.clone())["hidden"], false);
    // The first time of a task, and the parent removed.
    let timeless = json!({"uid": "t1", "title": "Water the plants"});
    let base = created::<Task>(timeless.clone());
    let out = update::<Task>(
        &base,
        timeless,
        json!({
            "uid": "t1", "title": "Water the plants", "due": "2026-11-12T18:00:00",
            "timeZone": "Europe/Prague",
        }),
    )
    .expect("written");
    assert!(
        out.contains("DUE;TZID=Europe/Prague:20261112T180000"),
        "{out}"
    );
    assert!(out.contains("BEGIN:VTIMEZONE"), "{out}");
}

fn card(doc: Value) -> (Value, String) {
    let c: ContactCard = serde_json::from_value(doc).expect("a contact");
    let p = <VCardCodec as CodecWrite<Contact>>::project(&c);
    let v = serde_json::to_value(&p).expect("JSON");
    let patch = ContactPatch(diff(&Map::new(), &object(v.clone())));
    let raw = VCardCodec::encode(None, &patch).expect("the projection is written");
    let lifted = VCardCodec::lift(&p, &raw).expect("lifts");
    assert_eq!(
        lifted,
        ContactPatch::default(),
        "reads back as the projection"
    );
    (v, String::from_utf8(raw.body).expect("utf-8"))
}

fn card_update(base: &str, patch: Value) -> Result<String, Vec<String>> {
    let raw = Raw {
        media_type: musubi_model::remote::MediaType::VCard,
        body: base.as_bytes().to_vec(),
    };
    match VCardCodec::encode(Some(&raw), &ContactPatch(object(patch))) {
        Ok(out) => Ok(String::from_utf8(out.body).expect("utf-8")),
        Err(e) => Err(e.fields),
    }
}

#[test]
fn a_new_card_holds_labels_ranks_dates_services_and_a_photo_address() {
    let (p, body) = card(json!({
        "uid": "c1", "kind": "org", "name": {"full": " Acme "},
        "emails": [
            {"address": "a@example.com", "contexts": ["home"], "pref": 2, "label": "Club"},
            {"address": "b@example.com", "pref": 1},
        ],
        "phones": [{"number": "+1", "features": ["cell", "satellite"], "contexts": ["work"]}],
        "addresses": [{"full": "1 Main St\nSpringfield", "street": "1 Main St", "contexts": ["work"]}, {}],
        "links": [{"uri": "https://example.org/a", "label": "Blog"}],
        "onlineServices": [{"uri": "xmpp:a@example.org", "service": "Jabber"}],
        "anniversaries": [
            {"kind": "wedding", "date": {"year": 2010, "month": 5, "day": 6}},
            {"kind": "birth", "date": {"month": 3, "day": 6}},
            {"kind": "death", "date": {"year": 2020}},
        ],
        "photos": [
            {"source": "embedded", "size": 10, "mediaType": "image/jpeg"},
            {"source": "uri", "uri": "https://example.org/p.jpg"},
        ],
        "notes": ["", " kept "],
    }));
    assert_eq!(p["name"], json!({"full": "Acme"}));
    assert_eq!(p["emails"][0]["contexts"], json!(["private"]));
    assert_eq!(p["phones"][0]["features"], json!(["cell"]));
    assert_eq!(p["addresses"].as_array().map(Vec::len), Some(1));
    assert_eq!(p["anniversaries"].as_array().map(Vec::len), Some(2));
    assert_eq!(p["anniversaries"][0]["kind"], "birth");
    assert_eq!(
        p["photos"],
        json!([{"source": "uri", "uri": "https://example.org/p.jpg"}])
    );
    assert_eq!(p["notes"], json!(["kept"]));
    for line in [
        "X-ADDRESSBOOKSERVER-KIND:org",
        "item1.EMAIL;TYPE=INTERNET;TYPE=HOME;PREF=2:a@example.com",
        "item1.X-ABLabel:Club",
        "EMAIL;TYPE=INTERNET;TYPE=pref:b@example.com",
        "TEL;TYPE=CELL;TYPE=WORK:+1",
        "ADR;LABEL=\"1 Main St\\nSpringfield\";TYPE=WORK:;;1 Main St;;;;",
        "item2.URL:https://example.org/a",
        "IMPP;X-SERVICE-TYPE=Jabber:xmpp:a@example.org",
        "BDAY;X-APPLE-OMIT-YEAR=1604:16040306",
        "ANNIVERSARY:20100506",
        "PHOTO;VALUE=uri:https://example.org/p.jpg",
    ] {
        assert!(body.contains(&format!("{line}\r\n")), "{line}\n{body}");
    }
}

/// Types, a preference and a label change on the item's own line; the
/// other lines stay byte for byte. The bytes of an embedded photo are not
/// in the document, so no edit of one reaches the card.
#[test]
fn a_changed_entry_gets_its_line_anew_and_the_others_stay() {
    let base = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Ann\r\nN:;Ann;;;\r\n\
        EMAIL;TYPE=INTERNET;X-KEEP=1:a@example.com\r\n\
        EMAIL;TYPE=INTERNET;TYPE=WORK:b@example.com\r\n\
        PHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ\r\nEND:VCARD\r\n";
    let out = card_update(
        base,
        json!({
            "emails/1": {"address": "b@example.com", "contexts": ["private"], "label": "Club"},
            "emails/2": {"address": "c@example.com"},
            "kind": "location",
        }),
    )
    .expect("written");
    assert!(
        out.contains("EMAIL;TYPE=INTERNET;X-KEEP=1:a@example.com\r\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "item1.EMAIL;TYPE=INTERNET;TYPE=HOME:b@example.com\r\nitem1.X-ABLabel:Club\r\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("EMAIL;TYPE=INTERNET:c@example.com\r\n") && !out.contains("TYPE=WORK"),
        "{out}"
    );
    assert!(
        out.contains("PHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ\r\n"),
        "{out}"
    );
    assert!(
        out.contains("X-ADDRESSBOOKSERVER-KIND:location\r\n"),
        "{out}"
    );
    assert_eq!(
        card_update(base, json!({"photos": null})),
        Err(vec!["photos/0".to_owned()])
    );
    let more = json!({"photos/1": {"source": "embedded", "size": 3}});
    assert_eq!(card_update(base, more), Err(vec!["photos/1".to_owned()]));
}

/// A body whose end is in another zone than its start (another client's):
/// a new length writes both time lines in the item's zone.
#[test]
fn an_end_in_another_zone_is_written_in_the_items_zone() {
    let base = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:e1\r\n\
        DTSTAMP:20261101T000000Z\r\nDTSTART;TZID=Europe/Prague:20261112T100000\r\n\
        DTEND;TZID=Europe/London:20261112T100000\r\nSUMMARY:Call\r\nX-KEEP:1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let raw = Raw {
        media_type: musubi_model::remote::MediaType::Calendar,
        body: base.as_bytes().to_vec(),
    };
    let patch = EventPatch(object(json!({"duration": "PT2H"})));
    let out = <IcalCodec as CodecWrite<Event>>::encode(Some(&raw), &patch).expect("written");
    let out = String::from_utf8(out.body).expect("utf-8");
    assert!(
        out.contains("DTSTART;TZID=Europe/Prague:20261112T100000\r\n"),
        "{out}"
    );
    assert!(
        out.contains("DURATION:PT2H\r\n") && !out.contains("DTEND"),
        "{out}"
    );
    assert!(
        out.contains("X-KEEP:1\r\n") && out.contains("TZID:Europe/Prague\r\n"),
        "{out}"
    );
}
