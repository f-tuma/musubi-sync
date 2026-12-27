//! An item of some occurrences (components with a `RECURRENCE-ID`, no
//! master) in any mix of live and cancelled occurrences, edited through the
//! engine to the provider: afterwards the provider holds exactly what was
//! asked, every occurrence that was there included, or the edit was refused
//! and its body is the same to the byte. Nothing follows the start of such
//! an item: it has no rules to follow.

use std::sync::LazyLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use musubi_model::Raw;
use musubi_model::patch::Map;
use musubi_model::store::DeliveryState;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};
use serde_json::json;

use crate::check::{body, edit, holds};
use crate::shapes::{self, Shape};
use crate::world::World;

/// The iCalendar event of `exceptions_only.ics`, as the laws read it.
static ONLY: LazyLock<Shape> = LazyLock::new(|| {
    let all = shapes::all().into_iter();
    let mut of = all.filter(|s| s.provider == "iCalendar event" && s.name == "exceptions_only.ics");
    of.next().expect("the shape")
});

/// The shape with the first and the second occurrence live (`true`) or
/// cancelled.
fn shape(first: bool, second: bool) -> Shape {
    let raw = Raw {
        body: body(first, second).into_bytes(),
        ..ONLY.raw.clone()
    };
    let doc = (ONLY.read)(&raw).expect("the body reads");
    Shape {
        name: format!("exceptions_only.ics {first}/{second}"),
        raw,
        doc,
        ..*ONLY
    }
}

/// How `edit` of the shape `first`/`second` ends at the provider.
#[derive(Debug, PartialEq)]
enum End {
    Written,
    Refused,
}

/// `edit` of the shape `first`/`second` through the engine, checked.
fn end(first: bool, second: bool, edit: &Map) -> Result<End, String> {
    let s = shape(first, second);
    let mut w = World::new(&s);
    let from = String::from_utf8(s.raw.body.clone()).expect("UTF-8");
    let unchanged = |w: &World| match w.remote() {
        Some(raw) if raw == s.raw => Ok(End::Refused),
        other => Err(format!("refused, and the body is now {other:?}")),
    };
    let accepted = match w.accept(&s, edit, None)? {
        Ok(accepted) => accepted,
        Err(fields) if fields.is_empty() => return Err("refused for no field".into()),
        Err(_) => return unchanged(&w),
    };
    match w.delivered(&accepted)?.0.as_slice() {
        [DeliveryState::Synced] => {
            let raw = w.remote().ok_or("the provider has it no more")?;
            let got = String::from_utf8(raw.body).expect("UTF-8");
            holds(&from, edit, &got).map_err(|e| format!("{e}\n{got}"))?;
            Ok(End::Written)
        }
        [DeliveryState::Failed] => unchanged(&w),
        other => {
            let (why, now) = (w.why(&accepted), w.remote().map(|r| r.body));
            let now = now.map(|b| String::from_utf8(b).expect("UTF-8"));
            Err(format!("accepted, then {other:?}: {why:?}\n{now:?}"))
        }
    }
}

/// A move of the item, in every mix, is written with every component kept:
/// no cancelled occurrence is taken for one of a series that moved.
#[test]
fn a_move_keeps_every_occurrence() {
    let mut wrong = Vec::new();
    for (first, second) in [(true, true), (true, false), (false, true), (false, false)] {
        for start in [
            "2026-12-03T17:00:00",
            "2026-12-04T15:00:00",
            "2026-12-02T09:30:00",
            "2026-12-17T15:00:00",
        ] {
            let edit = Map::from_iter([("start".to_owned(), json!(start))]);
            match end(first, second, &edit) {
                Ok(End::Written) => {}
                other => wrong.push(format!("{first}/{second} {start}: {other:?}")),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Edits a random run found wrong, and what each ends as.
#[test]
fn found_edits_end_as_they_should() {
    let second = "recurrenceOverrides/2026-12-10T15:00:00";
    for (first, live, edit, want) in [
        (
            true,
            true,
            json!({"duration": "PT45M", "status": "cancelled"}),
            End::Refused,
        ),
        (
            true,
            false,
            json!({"sequence": 9, second: {"title": "Moved"}}),
            End::Written,
        ),
        (
            false,
            true,
            json!({second: {"status": "cancelled"}}),
            End::Refused,
        ),
    ] {
        let p: Map = edit.as_object().expect("a patch").clone();
        let got = end(first, live, &p);
        assert_eq!(got, Ok(want), "{p:?} on {first}/{live}");
    }
}

/// Random edits of either occurrence and of the item, in every mix: each
/// is written exactly or changes nothing, and both happen.
#[test]
fn an_edit_through_the_engine_is_written_exactly_or_changes_nothing() {
    let config = ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let (written, refused) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let cases = (
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(edit(), 1..=3),
    );
    let run = TestRunner::new(config).run(&cases, |(first, second, edits)| {
        let p: Map = edits.into_iter().collect();
        match end(first, second, &p) {
            Ok(End::Written) => written.fetch_add(1, SeqCst),
            Ok(End::Refused) => refused.fetch_add(1, SeqCst),
            Err(e) => {
                return Err(TestCaseError::fail(format!(
                    "{p:?} on {first}/{second}: {e}"
                )));
            }
        };
        Ok(())
    });
    if let Err(e) = run {
        panic!("{e}");
    }
    let (written, refused) = (written.into_inner(), refused.into_inner());
    assert!(
        written >= 64 && refused >= 16,
        "{written} written, {refused} refused"
    );
}
