//! The untouched law on events and tasks as Google returns them: this
//! repo's fixtures (synthetic and live captures) and one event and one task
//! with the members the Calendar and Tasks resources document and the
//! canonical form does not hold (see [`documented_event`]).
//!
//! One patch makes up to three edits (a member, a reply, an attendee added
//! or removed, a reminder added or removed, a date excluded). An accepted
//! edit must leave every field of the object outside the fields of the
//! named members as it was, and inside `attendees` every entry the patch
//! does not name, value for value; a reply keeps the attendee's other
//! fields. A refusal names its fields.

use musubi_google::{GoogleCodec, TasksCodec};
use musubi_model::patch::{Map, at};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch};
use musubi_model::{Event, Raw, Task};
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

/// An event with what the Calendar API's `Event` resource documents beyond
/// the canonical form (written here after the reference, not captured):
/// conference data, attachments, extended properties, a source, gadget-era
/// and guest flags, a working-location-free `eventType`, attendees with
/// `comment`, `additionalGuests`, `resource`, `self` and `organizer`, an
/// `sms`-free set of reminder overrides, and a series with an excluded date.
fn documented_event() -> Value {
    json!({
        "kind": "calendar#event", "etag": "\"3588992401973630\"", "id": "docevent1",
        "status": "confirmed", "htmlLink": "https://www.google.com/calendar/event?eid=x",
        "created": "2026-11-01T08:00:00.000Z", "updated": "2026-11-02T08:00:00.000Z",
        "summary": "Planning", "description": "<b>Agenda</b>", "location": "Room 1",
        "colorId": "5",
        "creator": {"email": "jan@example.com", "displayName": "Jan", "self": true},
        "organizer": {"email": "jan@example.com", "displayName": "Jan", "self": true},
        "start": {"dateTime": "2026-11-02T09:00:00+01:00", "timeZone": "Europe/Prague"},
        "end": {"dateTime": "2026-11-02T10:00:00+01:00", "timeZone": "Europe/Prague"},
        "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=10", "EXDATE;TZID=Europe/Prague:20261116T090000"],
        "transparency": "opaque", "visibility": "default", "iCalUID": "docevent1@google.com", "sequence": 2,
        "attendees": [
            {"email": "jan@example.com", "displayName": "Jan", "organizer": true, "self": true, "responseStatus": "accepted"},
            {"email": "eva@example.org", "displayName": "Eva", "responseStatus": "needsAction", "comment": "Maybe",
             "additionalGuests": 2, "optional": true},
            {"email": "room1@resource.calendar.google.com", "displayName": "Room 1", "resource": true,
             "responseStatus": "accepted"},
        ],
        "attendeesOmitted": false,
        "extendedProperties": {"private": {"app": "1"}, "shared": {"team": "a"}},
        "hangoutLink": "https://meet.google.com/abc-defg-hij",
        "conferenceData": {
            "conferenceId": "abc-defg-hij",
            "conferenceSolution": {"key": {"type": "hangoutsMeet"}, "name": "Google Meet"},
            "entryPoints": [{"entryPointType": "video", "uri": "https://meet.google.com/abc-defg-hij"}],
        },
        "anyoneCanAddSelf": false, "guestsCanInviteOthers": true, "guestsCanModify": false,
        "guestsCanSeeOtherGuests": true, "privateCopy": false, "locked": false,
        "reminders": {"useDefault": false, "overrides": [{"method": "popup", "minutes": 15}, {"method": "email", "minutes": 60}]},
        "source": {"url": "https://example.com/plan", "title": "Plan"},
        "attachments": [{"fileUrl": "https://drive.google.com/file/d/1", "title": "Agenda", "mimeType": "application/pdf", "fileId": "1"}],
        "eventType": "default",
    })
}

/// A task with every member of the Tasks API's `Task` resource.
fn documented_task() -> Value {
    json!({
        "kind": "tasks#task", "id": "doctask1", "etag": "\"LTE\"", "title": "Pay the invoice",
        "updated": "2026-11-12T10:00:00.000Z", "selfLink": "https://www.googleapis.com/tasks/v1/lists/l/tasks/doctask1",
        "parent": "parent1", "position": "00000000000000000001", "notes": "Before the end of the month",
        "status": "needsAction", "due": "2026-11-30T00:00:00.000Z", "deleted": false, "hidden": false,
        "links": [{"type": "email", "description": "Invoice", "link": "https://mail.google.com/mail/#all/abc"}],
        "webViewLink": "https://tasks.google.com/task/doctask1",
        "assignmentInfo": {"linkToTask": "https://docs.google.com/document/d/1", "surfaceType": "DOCUMENT"},
    })
}

fn objects(dirs: &[&str], extra: Value) -> Vec<Map> {
    let mut out = vec![extra.as_object().cloned().unwrap_or_default()];
    for dir in dirs {
        let dir = format!("{}/tests/fixtures/{dir}", env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{dir}: {e}"))
            .filter_map(|f| Some(f.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            // A capture of one object; lists and error bodies are not items.
            if let Ok(Value::Object(m)) = serde_json::from_str(&text) {
                out.push(m);
            }
        }
    }
    out
}

fn raw(m: &Map) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(m).expect("JSON"),
    }
}

fn step(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

#[derive(Debug, Clone)]
enum Edit {
    Text(&'static str),
    Enum(&'static str, &'static str),
    Location,
    Reply(Index),
    RemovePerson(Index),
    AddPerson,
    RemoveAlert(Index),
    AddAlert,
    Exclude,
    Due,
}

fn edit() -> impl Strategy<Value = Edit> {
    let text = proptest::sample::select(vec!["title", "description"]);
    let value = proptest::sample::select(vec![
        ("status", "tentative"),
        ("privacy", "private"),
        ("freeBusyStatus", "free"),
        ("progress", "completed"),
    ]);
    prop_oneof![
        2 => text.prop_map(Edit::Text),
        2 => value.prop_map(|(k, v)| Edit::Enum(k, v)),
        1 => Just(Edit::Location),
        2 => any::<Index>().prop_map(Edit::Reply),
        2 => any::<Index>().prop_map(Edit::RemovePerson),
        1 => Just(Edit::AddPerson),
        2 => any::<Index>().prop_map(Edit::RemoveAlert),
        1 => Just(Edit::AddAlert),
        1 => Just(Edit::Exclude),
        1 => Just(Edit::Due),
    ]
}

fn keys(d: &Map, member: &str) -> Vec<String> {
    d.get(member)
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn pointer(edit: &Edit, d: &Map, task: bool) -> Option<(String, Value)> {
    let pick = |member: &str, i: &Index| {
        let all = keys(d, member);
        (!all.is_empty()).then(|| all[i.index(all.len())].clone())
    };
    Some(match edit {
        Edit::Text(k) => ((*k).to_owned(), json!(format!("edited {k}"))),
        Edit::Enum(k, v) => {
            let ours = (*k == "progress") == task;
            (ours && d.get(*k) != Some(&json!(v))).then(|| ((*k).to_owned(), json!(v)))?
        }
        Edit::Location => (!task).then(|| {
            (
                "locations".to_owned(),
                json!({"location": {"name": "Another room"}}),
            )
        })?,
        Edit::Reply(i) => {
            let key = pick("participants", i)?;
            let p = format!("participants/{}/participationStatus", step(&key));
            let next = if at(d, &p) == Some(&json!("declined")) {
                "accepted"
            } else {
                "declined"
            };
            (p, json!(next))
        }
        Edit::RemovePerson(i) => (
            format!("participants/{}", step(&pick("participants", i)?)),
            Value::Null,
        ),
        Edit::AddPerson => {
            d.get("participants")?;
            let new = json!({"email": "new@example.net", "roles": {"attendee": true}});
            ("participants/new@example.net".to_owned(), new)
        }
        Edit::RemoveAlert(i) => (format!("alerts/{}", step(&pick("alerts", i)?)), Value::Null),
        Edit::AddAlert => {
            d.get("alerts")?;
            let new = json!({"trigger": {"@type": "OffsetTrigger", "offset": "-PT9M"}, "action": "display"});
            ("alerts/99".to_owned(), new)
        }
        Edit::Exclude => {
            d.get("recurrenceRules")?;
            let start = d.get("start")?.as_str()?.to_owned();
            let overrides = d
                .get("recurrenceOverrides")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut overrides = overrides.as_object()?.clone();
            overrides.insert(start, json!({"excluded": true}));
            ("recurrenceOverrides".to_owned(), Value::Object(overrides))
        }
        Edit::Due => task.then(|| ("due".to_owned(), json!("2027-01-15T00:00:00")))?,
    })
}

/// The Google fields an edit of `member` may change.
fn fields(member: &str) -> &'static [&'static str] {
    match member {
        "title" => &["summary", "title"],
        "description" => &["description", "notes"],
        "locations" => &["location"],
        "status" => &["status"],
        "privacy" => &["visibility"],
        "freeBusyStatus" => &["transparency"],
        "alerts" => &["reminders"],
        "participants" => &["attendees"],
        "recurrenceOverrides" => &["recurrence"],
        "progress" | "progressUpdated" => &["status", "completed"],
        "due" => &["due"],
        _ => &[],
    }
}

fn check(before: &Map, after: &Map, d: &Map, patch: &Map) -> Result<(), TestCaseError> {
    let named: Vec<&str> = patch
        .keys()
        .flat_map(|k| fields(k.split('/').next().unwrap_or("")).iter().copied())
        .collect();
    let show = || serde_json::to_string(after).unwrap_or_default();
    for k in before.keys().chain(after.keys()) {
        if !named.contains(&k.as_str()) {
            prop_assert_eq!(before.get(k), after.get(k), "{} changed: {}", k, show());
        }
    }
    let mut patched = Value::Object(d.clone());
    musubi_model::patch::apply(&mut patched, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let patched = patched.as_object().cloned().unwrap_or_default();
    let list = |m: &Map| {
        m.get("attendees")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let now = list(after);
    for was in list(before) {
        let Some(email) = was.get("email").and_then(Value::as_str) else {
            continue;
        };
        let key = format!("participants/{}", step(email));
        // Still an attendee by the patch: with a role of its own.
        let attends = |m: &Map| {
            let roles = at(m, &format!("{key}/roles")).and_then(Value::as_object);
            roles.is_some_and(|r| r.keys().any(|k| k != "owner"))
        };
        if !attends(&patched) {
            continue;
        }
        let entry = now.iter().find(|a| a.get("email") == was.get("email"));
        if at(d, &key) == at(&patched, &key) {
            prop_assert_eq!(
                entry,
                Some(&was),
                "an attendee the edit did not name changed: {}",
                show()
            );
        } else {
            let rest = |a: &Value| {
                let mut a = a.as_object().cloned().unwrap_or_default();
                a.remove("responseStatus");
                a
            };
            prop_assert_eq!(
                entry.map(rest),
                Some(rest(&was)),
                "a reply changed the attendee's other fields: {}",
                show()
            );
        }
    }
    Ok(())
}

fn run(object: &Map, edits: &[Edit], task: bool) -> Result<bool, TestCaseError> {
    let base = raw(object);
    let decoded = match task {
        true => match TasksCodec::decode(&base) {
            Decoded::Canonical(c) => serde_json::to_value(&c).ok(),
            _ => None,
        },
        false => match GoogleCodec::decode(&base) {
            Decoded::Canonical(c) => serde_json::to_value(&c).ok(),
            _ => None,
        },
    };
    let Some(d) = decoded.and_then(|v| v.as_object().cloned()) else {
        return Ok(false);
    };
    let mut patch = Map::new();
    for e in edits {
        if let Some((k, v)) = pointer(e, &d, task) {
            let clash = patch.keys().any(|p| {
                p == &k || p.starts_with(&format!("{k}/")) || k.starts_with(&format!("{p}/"))
            });
            if !clash {
                patch.insert(k, v);
            }
        }
    }
    if patch.is_empty() {
        return Ok(false);
    }
    let out = match task {
        true => <TasksCodec as CodecWrite<Task>>::encode(Some(&base), &TaskPatch(patch.clone())),
        false => {
            <GoogleCodec as CodecWrite<Event>>::encode(Some(&base), &EventPatch(patch.clone()))
        }
    };
    match out {
        Err(e) => {
            prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}");
            Ok(false)
        }
        Ok(out) => {
            let after: Map = serde_json::from_slice(&out.body).expect("JSON");
            check(object, &after, &d, &patch)?;
            Ok(true)
        }
    }
}

proptest! {
    #[test]
    fn an_edit_on_a_real_event_leaves_the_rest_alone(
        which in any::<Index>(),
        documented in any::<bool>(),
        edits in prop::collection::vec(edit(), 1..4),
    ) {
        let all = objects(&["events", "live"], documented_event());
        let object = if documented { &all[0] } else { &all[which.index(all.len())] };
        run(object, &edits, false)?;
    }

    #[test]
    fn an_edit_on_a_real_task_leaves_the_rest_alone(
        which in any::<Index>(),
        edits in prop::collection::vec(edit(), 1..3),
    ) {
        let all = objects(&["tasks"], documented_task());
        run(&all[which.index(all.len())], &edits, true)?;
    }
}

/// The law is not empty-handed: edits of every kind are accepted somewhere.
#[test]
fn edits_of_every_kind_are_accepted_somewhere() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let events = objects(&["events", "live"], documented_event());
    let tasks = objects(&["tasks"], documented_task());
    let mut accepted = std::collections::BTreeSet::new();
    for n in 0..3000 {
        let e = edit().new_tree(&mut runner).expect("an edit").current();
        let event =
            run(&events[n % events.len()], std::slice::from_ref(&e), false).expect("the law holds");
        let task =
            run(&tasks[n % tasks.len()], std::slice::from_ref(&e), true).expect("the law holds");
        if event || task {
            let kind = format!("{e:?}");
            accepted.insert(kind.split('(').next().unwrap_or("").to_owned());
        }
    }
    let kinds = [
        "AddAlert",
        "AddPerson",
        "Due",
        "Enum",
        "Exclude",
        "Location",
        "RemoveAlert",
        "RemovePerson",
        "Reply",
        "Text",
    ];
    assert_eq!(accepted.into_iter().collect::<Vec<_>>(), kinds);
}
