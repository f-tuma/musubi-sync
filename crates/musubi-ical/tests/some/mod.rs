//! An item of some occurrences (components with a `RECURRENCE-ID`, no
//! master) and the test's own check of an edit of it: each component of the
//! written body is decoded alone and compared with the patched item's
//! occurrence. The codec's tests and the engine's use it.

use std::collections::BTreeMap;

use musubi_ical::IcalCodec;
use musubi_model::event::PatchObject;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::{CalendarEvent, Event, Raw};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

/// What an override cannot patch: not compared per occurrence.
pub const SHARED: &[&str] = &[
    "uid",
    "relatedTo",
    "privacy",
    "recurrenceId",
    "recurrenceIdTimeZone",
    "recurrenceRules",
    "excludedRecurrenceRules",
    "recurrenceOverrides",
    "timeZones",
];

pub const FIRST: &str = "2026-12-03T15:00:00";
pub const SECOND: &str = "2026-12-10T15:00:00";

/// `exceptions_only.ics` with the first and the second occurrence live
/// (`true`) or cancelled.
pub fn body(first: bool, second: bool) -> String {
    let mut s = include_str!("../fixtures/events/exceptions_only.ics").to_owned();
    let end = "ORGANIZER:mailto:alex@example.com\nEND:VEVENT\n";
    let cancelled = "ORGANIZER:mailto:alex@example.com\nSTATUS:CANCELLED\nEND:VEVENT\n";
    // The second occurrence's component comes first in the file.
    let at = |s: &str, n: usize| s.match_indices(end).nth(n).map(|(i, _)| i);
    for (n, live) in [(1, first), (0, second)] {
        if !live {
            let i = at(&s, n).expect("component");
            s.replace_range(i..i + end.len(), cancelled);
        }
    }
    s
}

pub fn raw(body: &str) -> Raw {
    Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    }
}

pub fn decoded(body: &str) -> Map<String, Value> {
    match <IcalCodec as Codec<Event>>::decode(&raw(body)) {
        Decoded::Canonical(e) => match serde_json::to_value::<CalendarEvent>(e) {
            Ok(Value::Object(m)) => m,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?} of {body}"),
    }
}

/// Each component of `body` decoded alone, by its recurrence id: its
/// members an override can patch.
pub fn components(body: &str) -> BTreeMap<String, Map<String, Value>> {
    let (head, rest) = body.split_once("BEGIN:VEVENT\n").expect("a component");
    let mut out = BTreeMap::new();
    for c in format!("BEGIN:VEVENT\n{rest}").split_inclusive("END:VEVENT\n") {
        if !c.starts_with("BEGIN:VEVENT\n") {
            continue;
        }
        let mut m = decoded(&format!("{head}{c}END:VCALENDAR\n"));
        let at = m["recurrenceId"]
            .as_str()
            .expect("recurrence id")
            .to_owned();
        m.retain(|k, _| !SHARED.contains(&k.as_str()));
        assert!(
            out.insert(at, m).is_none(),
            "two components of one occurrence"
        );
    }
    out
}

/// The occurrences of `item` by key: `None` excluded, else its members.
pub fn occurrences(item: &Map<String, Value>) -> BTreeMap<String, Option<Map<String, Value>>> {
    let first = item["recurrenceId"]
        .as_str()
        .expect("recurrence id")
        .to_owned();
    let mut base = item.clone();
    base.retain(|k, _| !SHARED.contains(&k.as_str()));
    let all = item
        .get("recurrenceOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    let keys = std::iter::once(&first).chain(all.keys().filter(|k| **k != first));
    for at in keys {
        let o = all
            .get(at)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if o.get("excluded") == Some(&Value::Bool(true)) {
            out.insert(at.clone(), None);
            continue;
        }
        let mut m = Value::Object(base.clone());
        if *at != first {
            m["start"] = json!(at);
        }
        musubi_model::patch::apply(&mut m, &PatchObject::from_iter(o)).expect("override applies");
        let Value::Object(m) = m else { unreachable!() };
        out.insert(at.clone(), Some(m));
    }
    out
}

/// `out`, the edit of `from` by `patch`, holds exactly what was asked:
/// one component per occurrence of the patched item, each with its members,
/// a cancelled one included, and each excluded one cancelled.
pub fn holds(from: &str, patch: &Map<String, Value>, out: &str) -> Result<(), String> {
    let mut item = Value::Object(decoded(from));
    musubi_model::patch::apply(&mut item, &PatchObject::from_iter(patch.clone()))
        .map_err(|e| format!("the patch does not apply: {e:?}"))?;
    let Value::Object(item) = item else {
        unreachable!()
    };
    let want = occurrences(&item);
    let known = occurrences(&decoded(from));
    let got = components(out);
    if want.keys().ne(got.keys()) {
        return Err(format!(
            "occurrences {:?}, components {:?}",
            want.keys(),
            got.keys()
        ));
    }
    let overrides = item.get("recurrenceOverrides").and_then(Value::as_object);
    for (at, w) in &want {
        let g = &got[at];
        // An occurrence `from` holds as excluded: its members are not known,
        // and only those its override sets are asked for.
        let set = |w: &Map<String, Value>| {
            let o = overrides.and_then(|o| o.get(at)).and_then(Value::as_object);
            o.into_iter().flatten().all(|(k, _)| w.get(k) == g.get(k))
        };
        let unknown = known.get(at).is_some_and(Option::is_none);
        match w {
            None if g.get("status") == Some(&json!("cancelled")) => {}
            Some(w) if w == g || unknown && set(w) => {}
            _ => return Err(format!("{at}: want {w:?}, the component gives {g:?}")),
        }
    }
    Ok(())
}

pub fn patch(v: Value) -> Map<String, Value> {
    let Value::Object(m) = v else {
        panic!("a patch is an object")
    };
    m
}

/// Edits of either occurrence and of the item, one to three at once.
pub fn edit() -> impl Strategy<Value = (String, Value)> {
    let at = prop_oneof![Just(FIRST), Just(SECOND)];
    let whole = prop_oneof![
        Just(("status".to_owned(), json!("cancelled"))),
        Just(("status".to_owned(), json!("confirmed"))),
        Just(("title".to_owned(), json!("Edited"))),
        Just(("duration".to_owned(), json!("PT45M"))),
        Just(("sequence".to_owned(), json!(9))),
        Just(("start".to_owned(), json!("2026-12-03T17:00:00"))),
        Just(("start".to_owned(), json!("2026-12-10T17:00:00"))),
        Just((
            "participants/blake@example.com/participationStatus".to_owned(),
            json!("declined")
        )),
    ];
    let one = (
        at,
        prop_oneof![
            Just(json!({"excluded": true})),
            Just(json!({"excluded": true, "title": "Gone"})),
            Just(json!({"title": "Moved"})),
            Just(json!({"status": "cancelled"})),
            Just(json!({"status": "confirmed"})),
            Just(json!({"status": "cancelled", "title": "Moved"})),
            Just(json!({"sequence": 3})),
            Just(json!({"start": "2026-12-10T18:00:00"})),
        ],
    )
        .prop_map(|(at, v)| (format!("recurrenceOverrides/{at}"), v));
    prop_oneof![whole, one]
}
