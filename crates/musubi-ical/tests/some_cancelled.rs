//! An item of some occurrences (components with a `RECURRENCE-ID`, no
//! master) in any mix of live and cancelled occurrences: an edit is either
//! written exactly, each component holding the members the patched item
//! gives its occurrence, or refused. Never accepted and lost.
//!
//! The check here is the test's own: each component of the written body is
//! decoded alone and compared with the patched item's occurrence.

use std::collections::BTreeMap;

use musubi_ical::IcalCodec;
use musubi_model::event::PatchObject;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch, Unsupported};
use musubi_model::{CalendarEvent, Event, Raw};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

/// What an override cannot patch: not compared per occurrence.
const SHARED: &[&str] = &[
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

const FIRST: &str = "2026-12-03T15:00:00";
const SECOND: &str = "2026-12-10T15:00:00";

/// `exceptions_only.ics` with the first and the second occurrence live
/// (`true`) or cancelled.
fn body(first: bool, second: bool) -> String {
    let path = format!(
        "{}/tests/fixtures/events/exceptions_only.ics",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut s = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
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

fn raw(body: &str) -> Raw {
    Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    }
}

fn decoded(body: &str) -> Map<String, Value> {
    match <IcalCodec as Codec<Event>>::decode(&raw(body)) {
        Decoded::Canonical(e) => match serde_json::to_value::<CalendarEvent>(e) {
            Ok(Value::Object(m)) => m,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?} of {body}"),
    }
}

fn encode(base: &str, patch: &Map<String, Value>) -> Result<String, Unsupported> {
    let out =
        <IcalCodec as CodecWrite<Event>>::encode(Some(&raw(base)), &EventPatch(patch.clone()))?;
    Ok(String::from_utf8(out.body).expect("utf-8"))
}

/// Each component of `body` decoded alone, by its recurrence id: its
/// members an override can patch.
fn components(body: &str) -> BTreeMap<String, Map<String, Value>> {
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
fn occurrences(item: &Map<String, Value>) -> BTreeMap<String, Option<Map<String, Value>>> {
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
fn holds(from: &str, patch: &Map<String, Value>, out: &str) -> Result<(), String> {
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

fn patch(v: Value) -> Map<String, Value> {
    let Value::Object(m) = v else {
        panic!("a patch is an object")
    };
    m
}

/// With every occurrence cancelled, each edit of the base is written to its
/// component; the other occurrence keeps its component.
#[test]
fn edits_with_every_occurrence_cancelled_are_written() {
    let from = body(false, false);
    for p in [
        json!({"title": "Moved on"}),
        json!({"duration": "PT45M"}),
        json!({"sequence": 9}),
        json!({"start": "2026-12-03T17:00:00"}),
    ] {
        let p = patch(p);
        let out = encode(&from, &p).unwrap_or_else(|e| panic!("{p:?}: {e:?}"));
        holds(&from, &p, &out).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        assert_eq!(out.matches("STATUS:CANCELLED").count(), 2, "{p:?}: {out}");
    }
    // Through an override, the first is an occurrence held as excluded,
    // which keeps no members; and so is the second.
    for at in [FIRST, SECOND] {
        let field = format!("recurrenceOverrides/{at}");
        let p = patch(json!({field.clone(): {"status": "cancelled", "title": "Moved"}}));
        let e = encode(&from, &p).expect_err(&format!("{p:?} is refused"));
        assert_eq!(e.fields, vec![field], "{p:?}");
    }
}

/// A cancelled occurrence beside the first live one decodes as excluded:
/// a patch that sets its members with the cancellation is refused by name,
/// and nothing is written.
#[test]
fn members_of_a_cancelled_occurrence_beside_the_base_are_refused() {
    let from = body(true, true);
    let first = format!("recurrenceOverrides/{FIRST}");
    let second = format!("recurrenceOverrides/{SECOND}");
    for (p, field) in [
        (
            json!({first.clone(): {"status": "cancelled", "title": "Gone"}}),
            &first,
        ),
        (
            json!({first.clone(): {"status": "cancelled", "sequence": 9}}),
            &first,
        ),
        (
            json!({first.clone(): {"status": "cancelled", "participants/blake@example.com/participationStatus": "declined"}}),
            &first,
        ),
        (
            json!({second.clone(): {"excluded": true, "title": "Gone"}}),
            &second,
        ),
        (
            json!({second.clone(): {"status": "cancelled", "title": "Gone"}}),
            &second,
        ),
        // The second inherits the sequence, and is cancelled beside the
        // first, which keeps it.
        (json!({"status": "cancelled", "sequence": 9}), &second),
    ] {
        let p = patch(p);
        let e = encode(&from, &p).expect_err(&format!("{p:?} is refused"));
        assert_eq!(e.fields, vec![field.clone()], "{p:?}");
    }
    // The cancellation alone is written, and so is the item's, which the
    // other occurrence inherits, with a member of the first.
    for p in [
        json!({first.clone(): {"status": "cancelled"}}),
        json!({"status": "cancelled", "title": "Gone"}),
    ] {
        let p = patch(p);
        let out = encode(&from, &p).unwrap_or_else(|e| panic!("{p:?}: {e:?}"));
        holds(&from, &p, &out).unwrap_or_else(|e| panic!("{p:?}: {e}"));
    }
}

/// Edits the review named, each written exactly or refused, and each
/// refusal changing nothing.
#[test]
fn named_edits_are_written_exactly_or_refused() {
    let reply = "participants/blake@example.com/participationStatus";
    for (first, second, p) in [
        (
            false,
            false,
            json!({format!("recurrenceOverrides/{FIRST}"): {"title": "Back"}}),
        ),
        (
            false,
            false,
            json!({format!("recurrenceOverrides/{SECOND}"): {"title": "Back"}}),
        ),
        (
            true,
            true,
            json!({"status": "cancelled", reply: "declined"}),
        ),
        (
            true,
            false,
            json!({"status": "cancelled", reply: "declined"}),
        ),
        (false, false, json!({reply: "declined"})),
    ] {
        let from = body(first, second);
        let p = patch(p);
        match encode(&from, &p) {
            Ok(out) => holds(&from, &p, &out).unwrap_or_else(|e| panic!("{p:?}: {e}\n{out}")),
            Err(e) => assert!(!e.fields.is_empty(), "{p:?} names what it refuses: {e:?}"),
        }
    }
}

/// Edits of either occurrence and of the item, one to three at once.
fn edit() -> impl Strategy<Value = (String, Value)> {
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

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn an_edit_in_any_mix_of_cancelled_occurrences_is_written_exactly_or_refused(
        first in any::<bool>(),
        second in any::<bool>(),
        edits in prop::collection::vec(edit(), 1..=3),
    ) {
        let from = body(first, second);
        let p: Map<String, Value> = edits.into_iter().collect();
        if let Ok(out) = encode(&from, &p)
            && let Err(e) = holds(&from, &p, &out)
        {
            prop_assert!(false, "{p:?} on {first}/{second}: {e}\n{out}");
        }
    }
}
