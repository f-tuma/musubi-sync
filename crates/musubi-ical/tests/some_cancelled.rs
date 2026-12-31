//! An item of some occurrences (components with a `RECURRENCE-ID`, no
//! master) in any mix of live and cancelled occurrences: an edit is either
//! written exactly, each component holding the members the patched item
//! gives its occurrence, or refused. Never accepted and lost.

mod some;

use musubi_ical::IcalCodec;
use musubi_model::Event;
use musubi_model::write::{CodecWrite, EventPatch, Unsupported};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

use some::{FIRST, SECOND, body, edit, holds, patch, raw};

fn encode(base: &str, patch: &Map<String, Value>) -> Result<String, Unsupported> {
    let out =
        <IcalCodec as CodecWrite<Event>>::encode(Some(&raw(base)), &EventPatch(patch.clone()))?;
    Ok(String::from_utf8(out.body).expect("utf-8"))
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
    // Through an override at its own key the first, the base, is edited in
    // place; the second is an occurrence held as excluded, which keeps no
    // members.
    let field = format!("recurrenceOverrides/{FIRST}");
    let p = patch(json!({field: {"status": "cancelled", "title": "Moved"}}));
    let out = encode(&from, &p).unwrap_or_else(|e| panic!("{p:?}: {e:?}"));
    holds(&from, &p, &out).unwrap_or_else(|e| panic!("{p:?}: {e}"));
    assert!(out.contains("SUMMARY:Moved\n"), "{out}");
    let field = format!("recurrenceOverrides/{SECOND}");
    let p = patch(json!({field.clone(): {"status": "cancelled", "title": "Moved"}}));
    let e = encode(&from, &p).expect_err(&format!("{p:?} is refused"));
    assert_eq!(e.fields, vec![field], "{p:?}");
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
