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

/// An item of some occurrences has no rules for them to follow: an edit of
/// its start is its own, and no cancelled occurrence goes.
#[test]
fn some_occurrences_follow_nothing() {
    let doc = json!({
        "uid": "u1",
        "title": "Sync",
        "start": "2026-12-03T15:00:00",
        "duration": "PT30M",
        "timeZone": "Etc/UTC",
        "recurrenceId": "2026-12-03T15:00:00",
        "recurrenceIdTimeZone": "Etc/UTC",
        "recurrenceOverrides": { "2026-12-10T15:00:00": { "excluded": true } },
    });
    let doc = merge::apply_patch(E, None, &patch(doc)).expect("event");
    for start in ["2026-12-03T17:00:00", "2026-12-10T17:00:00"] {
        let edit = patch(json!({ "start": start }));
        assert_eq!(follow(E, &doc, &edit), Ok(edit));
    }
}

/// The exceptions of the series `rule` from Monday 5 October 2026 at 9:00
/// after `edit`.
fn placed(rule: &str, exceptions: Value, edit: Value) -> Result<Value, MutationError> {
    let doc = json!({
        "uid": "u1", "title": "Standup", "start": "2026-10-05T09:00:00",
        "duration": "PT30M", "timeZone": "Europe/Prague",
        "recurrenceRules": [rule], "recurrenceOverrides": exceptions,
    });
    let doc = merge::apply_patch(EntityKind::Event, None, &patch(doc)).expect("event");
    let new = after(E, &doc, edit)?;
    Ok(new.get("recurrenceOverrides").cloned().unwrap_or(json!({})))
}

/// An occurrence the edited series still has keeps its exception, wherever
/// the series now starts.
#[test]
fn an_exception_stays_on_the_day_the_series_still_has() {
    let cancelled = |day: &str| json!({ format!("2026-{day}T09:00:00"): { "excluded": true } });
    let renamed = |day: &str| json!({ format!("2026-{day}T09:00:00"): { "title": "Demo" } });
    let week = "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR";
    for (rule, start, exception) in [
        ("FREQ=WEEKLY;BYDAY=MO", "10-06", cancelled("11-02")),
        (week, "10-06", cancelled("10-28")),
        (week, "10-06", cancelled("10-30")),
        (week, "10-06", renamed("10-28")),
        ("FREQ=WEEKLY;BYDAY=MO", "10-12", cancelled("11-02")),
        ("FREQ=WEEKLY;BYDAY=MO", "10-12", renamed("11-09")),
        ("FREQ=WEEKLY", "10-12", renamed("11-09")),
        ("FREQ=DAILY", "10-06", cancelled("10-28")),
        (
            "FREQ=WEEKLY;BYDAY=MO;UNTIL=20261130T080000Z",
            "10-06",
            renamed("11-02"),
        ),
    ] {
        let edit = json!({ "start": format!("2026-{start}T09:00:00") });
        let now = placed(rule, exception.clone(), edit).expect("moves");
        assert_eq!(now, exception, "{rule} from {start}");
    }
    // The day is the same, the time is the new one.
    let edit = json!({ "start": "2026-10-06T10:00:00" });
    assert_eq!(
        placed(week, renamed("10-28"), edit).expect("moves"),
        json!({ "2026-10-28T10:00:00": { "title": "Demo" } })
    );
}

/// Where no day stays, each exception goes to the next in order.
#[test]
fn an_exception_goes_with_its_occurrence_to_another_day() {
    let on = |a: &str, b: &str| {
        json!({
            format!("2026-{a}"): { "title": "Demo" }, format!("2026-{b}"): { "excluded": true },
        })
    };
    for (rule, was, edit, now) in [
        (
            "FREQ=WEEKLY",
            on("10-12T09:00:00", "10-19T09:00:00"),
            json!({ "start": "2026-10-06T09:00:00" }),
            on("10-13T09:00:00", "10-20T09:00:00"),
        ),
        (
            "FREQ=WEEKLY;BYDAY=MO",
            on("10-05T09:00:00", "10-19T09:00:00"),
            json!({ "start": "2026-10-06T09:00:00", "recurrenceRules": ["FREQ=WEEKLY;BYDAY=TU"] }),
            on("10-06T09:00:00", "10-20T09:00:00"),
        ),
        // The client moves the days of the rule along: Tuesdays stay in the
        // series and yet each occurrence is a day later.
        (
            "FREQ=WEEKLY;BYDAY=MO,TU",
            on("10-12T09:00:00", "10-13T09:00:00"),
            json!({ "start": "2026-10-06T09:00:00", "recurrenceRules": ["FREQ=WEEKLY;BYDAY=TU,WE"] }),
            on("10-13T09:00:00", "10-14T09:00:00"),
        ),
        // December starts on a Tuesday.
        (
            "FREQ=MONTHLY;BYDAY=1MO",
            on("11-02T09:00:00", "12-07T09:00:00"),
            json!({ "start": "2026-10-06T09:00:00", "recurrenceRules": ["FREQ=MONTHLY;BYDAY=1TU"] }),
            on("11-03T09:00:00", "12-01T09:00:00"),
        ),
    ] {
        assert_eq!(placed(rule, was, edit).expect("moves"), now, "{rule}");
    }
}

/// Of a series that starts later, the first occurrences are gone: only a
/// cancelled one goes with them.
#[test]
fn an_exception_before_the_new_start() {
    let later = json!({ "start": "2026-10-12T09:00:00" });
    let first = |o: Value| json!({ "2026-10-05T09:00:00": o });
    let rule = "FREQ=WEEKLY;BYDAY=MO";
    let gone = placed(rule, first(json!({ "excluded": true })), later.clone());
    assert_eq!(gone.expect("moves"), json!({}));
    match placed(rule, first(json!({ "title": "Demo" })), later) {
        Err(MutationError::UnsupportedField { fields }) => {
            assert_eq!(fields, ["recurrenceOverrides/2026-10-05T09:00:00"]);
        }
        other => panic!("{other:?}"),
    }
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

/// Every exception after the end the client gives the series goes with it;
/// an extra date that was after the old end too is no part of that.
#[test]
fn exceptions_after_a_new_end_go() {
    let all = json!({
        "2026-11-09T09:00:00": { "title": "A" },
        "2026-11-16T09:00:00": { "excluded": true },
        "2026-11-18T09:00:00": {},
        "2026-11-23T09:00:00": { "title": "B" },
    });
    let first = json!({ "2026-11-09T09:00:00": { "title": "A" } });
    for end in ["COUNT=2", "UNTIL=20261109", "UNTIL=20261115T000000Z"] {
        let rule = json!({ "recurrenceRules": [format!("FREQ=WEEKLY;{end}")] });
        let new = after(E, &standup(all.clone()), rule).expect("ends");
        assert_eq!(new["recurrenceOverrides"], first, "{end}");
    }
    let extra = json!({ "2026-12-24T09:00:00": {} });
    let ended = after(
        E,
        &standup(extra.clone()),
        json!({ "recurrenceRules": ["FREQ=WEEKLY;COUNT=5"],
                "recurrenceOverrides/2026-12-24T09:00:00": {} }),
    );
    let ended = merge::apply_patch(E, None, &patch(ended.expect("named"))).expect("event");
    let shorter = json!({ "recurrenceRules": ["FREQ=WEEKLY;COUNT=2"] });
    let new = after(E, &ended, shorter).expect("ends");
    assert_eq!(new["recurrenceOverrides"], extra);
}

/// What is no occurrence of the new rule, though the series goes on: a
/// cancelled one goes, a changed one refuses the edit.
#[test]
fn an_exception_without_an_occurrence() {
    let rule = json!({ "recurrenceRules": ["FREQ=WEEKLY;INTERVAL=2"] });
    let doc = standup(json!({
        "2026-11-09T09:00:00": { "excluded": true },
        "2026-11-16T09:00:00": { "title": "A" },
    }));
    let new = after(E, &doc, rule.clone()).expect("drops the cancelled one");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({ "2026-11-16T09:00:00": { "title": "A" } })
    );

    let doc = standup(json!({ "2026-11-09T09:00:00": { "title": "B" } }));
    assert_eq!(
        refused(E, &doc, rule.clone()),
        ["recurrenceOverrides/2026-11-09T09:00:00"]
    );
    // The client says itself that the change goes.
    let mut named = rule;
    named["recurrenceOverrides/2026-11-09T09:00:00"] = Value::Null;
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
