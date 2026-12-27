//! After any accepted edit, everything the edit did not name is unchanged
//! at Google, including what the canonical form cannot represent.
//!
//! A body this codec created gets fields of Google's own (`metadata` and a
//! marker in every list entry, a field of its own on the object); then one
//! edit is encoded over it. An accepted edit must leave every field outside
//! the member it names as it was, and within a list every entry it does not
//! name: entries are matched by what they are, never by position. A
//! refusal is the other honest answer and names its fields.

use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_model::patch::Map;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch};
use musubi_model::{Contact, Event, Raw, Task};
use musubi_testkit::canonical::{self, object};
use musubi_testkit::laws::Laws;
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

fn raw(m: &Map) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(m).expect("JSON"),
    }
}

fn body(raw: &Raw) -> Map {
    serde_json::from_slice(&raw.body).expect("a JSON object")
}

/// The Google list fields of a person and the member each is read into,
/// with the part of an item that says which entry it is.
const LISTS: [(&str, &str, &str); 5] = [
    ("emailAddresses", "emails", "address"),
    ("phoneNumbers", "phones", "number"),
    ("addresses", "addresses", ""),
    ("urls", "links", "uri"),
    ("organizations", "organizations", ""),
];

/// `person` with what Google adds: a marker and `metadata` in every entry
/// of every list, and a field no member reads.
fn foreign(mut person: Map) -> Map {
    let mut n = 0;
    for (field, entries) in person.iter_mut() {
        for e in entries.as_array_mut().into_iter().flatten() {
            n += 1;
            e["x-keep"] = json!(format!("{field}{n}"));
            e["metadata"] = json!({"source": {"type": "CONTACT", "id": n}});
        }
    }
    person.insert(
        "memberships".into(),
        json!([{"contactGroupMembership": {"contactGroupId": "g"}}]),
    );
    person
}

#[derive(Debug, Clone)]
enum Edit {
    Member(&'static str),
    Remove(usize, Index),
    Add(usize),
    Change(usize, Index),
}

fn edit() -> impl Strategy<Value = Edit> {
    let member = proptest::sample::select(vec![
        "name",
        "nicknames",
        "notes",
        "anniversaries",
        "emails",
        "phones",
        "addresses",
        "links",
        "organizations",
        "titles",
    ]);
    prop_oneof![
        2 => member.prop_map(Edit::Member),
        3 => (0..LISTS.len(), any::<Index>()).prop_map(|(l, i)| Edit::Remove(l, i)),
        1 => (0..4usize).prop_map(Edit::Add),
        2 => (0..4usize, any::<Index>()).prop_map(|(l, i)| Edit::Change(l, i)),
    ]
}

fn list_of<'a>(d: &'a Map, member: &str) -> &'a [Value] {
    d.get(member)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn patch_of(edit: &Edit, d: &Map, to: &Map) -> Option<Map> {
    let mut p = Map::new();
    match edit {
        Edit::Member(k) => {
            p.insert((*k).to_owned(), to.get(*k).cloned().unwrap_or(Value::Null));
        }
        Edit::Remove(l, i) => {
            let n = list_of(d, LISTS[*l].1).len();
            (n > 0).then(|| p.insert(format!("{}/{}", LISTS[*l].1, i.index(n)), Value::Null))?;
        }
        Edit::Add(l) => {
            let (_, member, id) = LISTS[*l];
            let item = match id {
                "address" => json!({"address": "new@example.net"}),
                "number" => json!({"number": "+999"}),
                "uri" => json!({"uri": "https://new.example/"}),
                _ => json!({"street": "New Street 1"}),
            };
            p.insert(format!("{member}/{}", list_of(d, member).len()), item);
        }
        Edit::Change(l, i) => {
            let (_, member, id) = LISTS[*l];
            let n = list_of(d, member).len();
            (n > 0).then_some(())?;
            let at = i.index(n);
            match id {
                "" => p.insert(format!("{member}/{at}/street"), json!("Changed Street 2")),
                "uri" => p.insert(format!("{member}/{at}/label"), json!("blog")),
                _ => p.insert(format!("{member}/{at}/contexts"), json!(["work"])),
            };
        }
    }
    Some(p)
}

fn check(before: &Map, after: &Map, d: &Map, patch: &Map) -> Result<(), TestCaseError> {
    let mut patched = Value::Object(d.clone());
    musubi_model::patch::apply(&mut patched, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let patched = patched.as_object().cloned().unwrap_or_default();
    let show = || serde_json::to_string(after).unwrap_or_default();
    prop_assert_eq!(
        before.get("memberships"),
        after.get("memberships"),
        "{}",
        show()
    );
    let named: Vec<&str> = patch
        .keys()
        .map(|k| k.split('/').next().unwrap_or(""))
        .collect();
    for (field, member, id) in LISTS {
        let (was, now) = (list_of(d, member), list_of(&patched, member));
        let (old, new) = (list_of(before, field), list_of(after, field));
        if !named.contains(&member) && !(field == "organizations" && named.contains(&"titles")) {
            prop_assert_eq!(old, new, "a list the edit did not name changed: {}", show());
            continue;
        }
        if field == "organizations" || old.len() != was.len() {
            // Organizations and titles share entries: not one item each.
            continue;
        }
        for (item, entry) in was.iter().zip(old) {
            let key = |v: &Value| match id {
                "" => None,
                k => v.get(k).cloned(),
            };
            // Of two entries with one address a patch cannot say which it
            // means.
            let twice = |all: &[Value]| {
                all.iter()
                    .filter(|v| *v == item || (key(v).is_some() && key(v) == key(item)))
                    .count()
                    > 1
            };
            if twice(was) || twice(now) {
                continue;
            }
            let marker = &entry["x-keep"];
            let holders: Vec<&Value> = new.iter().filter(|e| &e["x-keep"] == marker).collect();
            if now.contains(item) {
                prop_assert_eq!(
                    &holders,
                    &vec![entry],
                    "an entry the edit did not name changed: {}",
                    show()
                );
            } else if key(item).is_some() && now.iter().any(|v| key(v) == key(item)) {
                prop_assert_eq!(
                    holders.len(),
                    1,
                    "a changed entry lost its fields: {}",
                    show()
                );
                prop_assert_eq!(&holders[0]["metadata"], &entry["metadata"], "{}", show());
            } else {
                // Gone, or changed in what says which entry it is.
                prop_assert!(holders.len() <= 1, "{}", show());
            }
        }
    }
    Ok(())
}

/// `event` with what Google adds: a field in every attendee and fields of
/// its own on the event.
fn foreign_event(mut event: Map) -> Map {
    for (n, a) in event
        .get_mut("attendees")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .enumerate()
    {
        a["comment"] = json!(format!("comment {n}"));
        a["additionalGuests"] = json!(n);
    }
    event.insert("conferenceData".into(), json!({"conferenceId": "abc"}));
    event.insert("hangoutLink".into(), json!("https://meet.example/abc"));
    event
}

proptest! {
    #[test]
    fn a_contact_edit_leaves_the_rest_of_the_person_alone(
        a in canonical::contact(),
        b in canonical::contact(),
        edit in edit(),
    ) {
        let laws: Laws<Contact, PeopleCodec> = Laws::new(|raw| {
            let mut m = body(&raw);
            m.insert("resourceName".into(), json!("people/c1"));
            self::raw(&m)
        });
        let before = foreign(body(&laws.created(&a)?));
        let base = raw(&before);
        let Decoded::Canonical(d) = PeopleCodec::decode(&base) else {
            return Err(TestCaseError::fail("the body does not decode"));
        };
        let d = object(&d);
        let to = object(&<PeopleCodec as CodecWrite<Contact>>::project(&b));
        let Some(patch) = patch_of(&edit, &d, &to) else {
            return Ok(());
        };
        match PeopleCodec::encode(Some(&base), &ContactPatch(patch.clone())) {
            Err(e) => prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}"),
            Ok(out) => check(&before, &body(&out), &d, &patch)?,
        }
    }

    #[test]
    fn an_event_edit_leaves_the_rest_of_the_event_alone(
        a in canonical::event(),
        b in canonical::event(),
        member in proptest::sample::select(vec![
            "title", "description", "locations", "status", "privacy", "alerts", "participants",
            "start", "duration", "recurrenceRules",
        ]),
        who in any::<Index>(),
    ) {
        let mut laws: Laws<Event, GoogleCodec> = Laws::new(|raw| {
            let mut m = body(&raw);
            m.insert("id".into(), json!("e1"));
            self::raw(&m)
        });
        // A series alone: a changed occurrence is an event of its own.
        laws.first = |c| {
            let mut c = c.clone();
            c.recurrence_overrides.retain(|_, o| o.is_empty() || o.contains_key("excluded"));
            c
        };
        let before = foreign_event(body(&laws.created(&(laws.first)(&a))?));
        let base = raw(&before);
        let Decoded::Canonical(d) = GoogleCodec::decode(&base) else {
            return Err(TestCaseError::fail("the body does not decode"));
        };
        let d = object(&d);
        let to = object(&<GoogleCodec as CodecWrite<Event>>::project(&(laws.first)(&b)));
        let people: Vec<String> = d
            .get("participants")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default();
        let mut patch = Map::new();
        match (member, people.get(who.index(people.len().max(1)))) {
            // One attendee goes; the others are not named.
            ("participants", Some(key)) => {
                patch.insert(format!("participants/{}", key.replace('~', "~0").replace('/', "~1")), Value::Null);
            }
            _ => {
                patch.insert(member.to_owned(), to.get(member).cloned().unwrap_or(Value::Null));
            }
        }
        let out = match <GoogleCodec as CodecWrite<Event>>::encode(Some(&base), &EventPatch(patch.clone())) {
            Err(e) => {
                prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}");
                return Ok(());
            }
            Ok(out) => body(&out),
        };
        for field in ["conferenceData", "hangoutLink"] {
            prop_assert_eq!(before.get(field), out.get(field));
        }
        let attendees = |m: &Map| m.get("attendees").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut patched = Value::Object(d.clone());
        musubi_model::patch::apply(&mut patched, &patch).map_err(|e| TestCaseError::fail(format!("{e}")))?;
        for was in attendees(&before) {
            let email = was["email"].as_str().unwrap_or_default().to_owned();
            let pointer = format!("participants/{}", email.replace('~', "~0").replace('/', "~1"));
            let same = musubi_model::patch::at(&d, &pointer)
                == musubi_model::patch::at(patched.as_object().unwrap_or(&d), &pointer);
            if same && member != "participants" || same && patch.keys().all(|k| *k != pointer) && d.get("participants").is_some() {
                let now = attendees(&out).into_iter().find(|a| a["email"] == was["email"]);
                if musubi_model::patch::at(patched.as_object().unwrap_or(&d), &pointer).is_some() {
                    prop_assert_eq!(now, Some(was), "an attendee the edit did not name changed");
                }
            }
        }
    }

    #[test]
    fn a_task_edit_leaves_the_rest_of_the_task_alone(
        a in canonical::task(),
        b in canonical::task(),
        member in proptest::sample::select(vec!["title", "description", "due", "progress", "progressUpdated"]),
    ) {
        let laws: Laws<Task, TasksCodec> = Laws::new(|raw| {
            let mut m = body(&raw);
            m.insert("id".into(), json!("t1"));
            self::raw(&m)
        });
        let mut before = body(&laws.created(&a)?);
        // What Google keeps of a task besides what a member reads.
        before.insert("position".into(), json!("00000000000000000001"));
        before.insert("links".into(), json!([{"type": "email", "link": "https://mail.example/1"}]));
        before.insert("parent".into(), json!("t0"));
        let to = object(&<TasksCodec as CodecWrite<Task>>::project(&b));
        let patch = Map::from_iter([(member.to_owned(), to.get(member).cloned().unwrap_or(Value::Null))]);
        let field = match member {
            "title" => "title",
            "description" => "notes",
            "due" => "due",
            _ => "status",
        };
        match TasksCodec::encode(Some(&raw(&before)), &TaskPatch(patch)) {
            Err(e) => prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}"),
            Ok(out) => {
                let (mut was, mut now) = (before, body(&out));
                for m in [&mut was, &mut now] {
                    m.remove(field);
                    // `status` and `completed` are one member's two fields.
                    m.remove("completed");
                    m.remove("status");
                }
                prop_assert_eq!(was, now);
            }
        }
    }
}
