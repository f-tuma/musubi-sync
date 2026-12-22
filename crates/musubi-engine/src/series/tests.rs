use serde_json::json;

use super::*;

fn patch(v: Value) -> PatchObject {
    v.as_object().expect("object").clone()
}

/// The Monday standup of 2 Nov 2026 at 9:00 with `exceptions`.
fn standup(exceptions: Value) -> CanonicalJson {
    let doc = json!({
        "uid": "u1",
        "title": "Standup",
        "start": "2026-11-02T09:00:00",
        "duration": "PT30M",
        "timeZone": "Europe/Prague",
        "recurrenceRules": ["FREQ=WEEKLY"],
        "recurrenceOverrides": exceptions,
    });
    merge::apply_patch(EntityKind::Event, None, &patch(doc)).expect("event")
}

/// `doc` after `edit` with its exceptions along.
fn after(kind: EntityKind, doc: &CanonicalJson, edit: Value) -> Result<Value, MutationError> {
    let edit = follow(kind, doc, &patch(edit))?;
    let new = merge::apply_patch(kind, Some(doc), &edit)?;
    Ok(serde_json::from_str(new.get()).expect("json"))
}

fn refused(kind: EntityKind, doc: &CanonicalJson, edit: Value) -> Vec<String> {
    match after(kind, doc, edit) {
        Err(MutationError::UnsupportedField { fields }) => fields,
        other => panic!("{other:?}"),
    }
}

const E: EntityKind = EntityKind::Event;

#[test]
fn exceptions_keep_their_content_when_the_series_moves() {
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "start": "2026-11-09T14:00:00" },
        "2026-11-16T09:00:00": { "excluded": true },
        "2026-11-23T09:00:00": { "title": "Demo" },
        "2026-11-26T15:00:00": {},
    }));
    let new = after(E, &doc, json!({ "start": "2026-11-02T10:00:00" })).expect("moves");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({
            "2026-11-09T10:00:00": { "start": "2026-11-09T14:00:00" },
            "2026-11-16T10:00:00": { "excluded": true },
            "2026-11-23T10:00:00": { "title": "Demo" },
            "2026-11-26T16:00:00": {},
        })
    );
}

/// A week on, every key is the one another exception had.
#[test]
fn a_move_by_a_whole_period_keeps_every_exception() {
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "title": "A" },
        "2026-11-16T09:00:00": { "title": "B" },
    }));
    let new = after(E, &doc, json!({ "start": "2026-11-09T09:00:00" })).expect("moves");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({
            "2026-11-16T09:00:00": { "title": "A" },
            "2026-11-23T09:00:00": { "title": "B" },
        })
    );
}

/// A moved occurrence stays at its moment in another zone; one moved exactly
/// where the series now is has no time of its own any more.
#[test]
fn an_own_time_is_a_moment() {
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "start": "2026-11-09T14:00:00" },
        "2026-11-16T09:00:00": { "start": "2026-11-16T10:00:00", "title": "Late" },
    }));
    let new = after(E, &doc, json!({ "timeZone": "Europe/London" })).expect("moves");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({
            "2026-11-09T09:00:00": { "start": "2026-11-09T13:00:00" },
            "2026-11-16T09:00:00": { "title": "Late" },
        })
    );
}

/// What is no occurrence any more: a cancelled one goes, a changed one
/// refuses the edit.
#[test]
fn an_exception_without_an_occurrence() {
    let rule = json!({ "recurrenceRules": ["FREQ=WEEKLY;COUNT=2"] });
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "title": "A" },
        "2026-11-16T09:00:00": { "excluded": true },
    }));
    let new = after(E, &doc, rule.clone()).expect("drops the cancelled one");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({ "2026-11-09T09:00:00": { "title": "A" } })
    );

    let doc = standup(json!({ "2026-11-16T09:00:00": { "title": "B" } }));
    assert_eq!(
        refused(E, &doc, rule.clone()),
        ["recurrenceOverrides/2026-11-16T09:00:00"]
    );
    // The client says itself that the change goes.
    let mut named = rule;
    named["recurrenceOverrides/2026-11-16T09:00:00"] = Value::Null;
    let new = after(E, &doc, named).expect("named");
    assert!(
        new.get("recurrenceOverrides")
            .is_none_or(|o| o == &json!({})),
        "{new}"
    );
}

#[test]
fn an_all_day_series_takes_its_exceptions_but_no_time_of_day() {
    let all_day = json!({
        "start": "2026-11-02T00:00:00", "duration": "P1D", "showWithoutTime": true,
        "timeZone": null,
    });
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "title": "A" },
        "2026-11-16T09:00:00": { "excluded": true },
    }));
    let new = after(E, &doc, all_day.clone()).expect("moves");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({
            "2026-11-09T00:00:00": { "title": "A" },
            "2026-11-16T00:00:00": { "excluded": true },
        })
    );
    let doc = standup(json!({ "2026-11-09T09:00:00": { "start": "2026-11-09T14:00:00" } }));
    assert_eq!(
        refused(E, &doc, all_day),
        ["recurrenceOverrides/2026-11-09T09:00:00/start"]
    );
}

/// A change of one member of an exception joins the move of its series.
#[test]
fn an_exception_edited_with_its_series_moves_too() {
    let doc = standup(json!({ "2026-11-09T09:00:00": { "title": "A" } }));
    let new = after(
        E,
        &doc,
        json!({
            "start": "2026-11-02T10:00:00",
            "recurrenceOverrides/2026-11-09T09:00:00/title": "B",
        }),
    );
    assert_eq!(
        new.expect("moves")["recurrenceOverrides"],
        json!({ "2026-11-09T10:00:00": { "title": "B" } })
    );
}

/// An exception of a task has the due of its occurrence, or its own.
#[test]
fn the_due_of_a_tasks_exception() {
    let doc = json!({
        "uid": "t1", "title": "Report",
        "start": "2026-11-02T09:00:00", "due": "2026-11-02T17:00:00",
        "timeZone": "Europe/Prague",
        "recurrenceRules": ["FREQ=WEEKLY"],
        "recurrenceOverrides": {
            "2026-11-09T09:00:00": { "title": "A", "due": "2026-11-09T17:00:00" },
            "2026-11-16T09:00:00": { "due": "2026-11-18T12:00:00" },
        },
    });
    let doc = merge::apply_patch(EntityKind::Task, None, &patch(doc)).expect("task");
    let edit = json!({ "start": "2026-11-02T10:00:00", "due": "2026-11-02T18:00:00" });
    let new = after(EntityKind::Task, &doc, edit).expect("moves");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({
            "2026-11-09T10:00:00": { "title": "A", "due": "2026-11-09T18:00:00" },
            "2026-11-16T10:00:00": { "due": "2026-11-18T12:00:00" },
        })
    );
}

#[test]
fn an_edit_that_moves_nothing_is_the_clients() {
    let doc = standup(json!({ "2026-11-09T09:00:00": { "title": "A" } }));
    for edit in [
        json!({ "title": "Daily" }),
        json!({ "start": "2026-11-02T09:00:00" }),
        json!({ "start": "2026-11-02T10:00:00", "recurrenceOverrides": {} }),
    ] {
        let edit = patch(edit);
        assert_eq!(follow(E, &doc, &edit).expect("as is"), edit);
    }
}
