use musubi_model::EntityKind;
use serde_json::json;

use super::*;
use crate::{merge, series};

/// The rule of the series `item` after `edit`.
fn rule_after(kind: EntityKind, item: Value, edit: Value) -> String {
    let patch = |v: Value| v.as_object().expect("object").clone();
    let doc = merge::apply_patch(kind, None, &patch(item)).expect("a series");
    let new = series::moved(kind, &doc, &patch(edit)).expect("moves");
    let new = series::object(&new).expect("object");
    new["recurrenceRules"][0]
        .as_str()
        .expect("a rule")
        .to_owned()
}

fn event(start: &str, zone: Value, rule: &str) -> Value {
    json!({ "uid": "u1", "title": "Standup", "start": start, "timeZone": zone,
            "duration": "PT30M", "recurrenceRules": [rule] })
}

/// Every day from Monday 19 October 2026 in Prague; the clocks go back on
/// the 25th.
fn daily(at: &str, until: &str) -> Value {
    let rule = format!("FREQ=DAILY;UNTIL={until}");
    event(&format!("2026-10-19T{at}"), json!("Europe/Prague"), &rule)
}

fn moved(item: Value, edit: Value) -> String {
    let rule = rule_after(EntityKind::Event, item, edit);
    rule.strip_prefix("FREQ=DAILY;UNTIL=")
        .expect("daily")
        .to_owned()
}

/// The last 9:00 is in winter time (8:00 UTC), the first in summer time.
#[test]
fn the_last_moment_moves_on_the_clock() {
    let last = "20261030T080000Z";
    let to = |edit| moved(daily("09:00:00", last), edit);
    assert_eq!(
        to(json!({ "start": "2026-10-19T10:00:00" })),
        "20261030T090000Z"
    );
    assert_eq!(
        to(json!({ "start": "2026-10-22T10:00:00" })),
        "20261030T090000Z"
    );
    // From 9:00 to 1:00 the next day: this end lets the same date in.
    assert_eq!(to(json!({ "start": "2026-10-20T01:00:00" })), last);
    // The same wall time; New York changes its clocks a week later.
    assert_eq!(
        to(json!({ "timeZone": "America/New_York" })),
        "20261030T130000Z"
    );
    assert_eq!(to(json!({ "timeZone": null })), "20261030T090000");
}

#[test]
fn a_date_moves_with_a_time_over_midnight() {
    let to = |at, edit| moved(daily(at, "20261030"), edit);
    assert_eq!(
        to("09:00:00", json!({ "start": "2026-10-19T10:00:00" })),
        "20261030"
    );
    assert_eq!(
        to("23:30:00", json!({ "start": "2026-10-20T00:30:00" })),
        "20261031"
    );
    assert_eq!(
        to("00:30:00", json!({ "start": "2026-10-18T23:30:00" })),
        "20261029"
    );
}

/// An end later than the last occurrence stays as the user set it while it
/// ends the same series.
#[test]
fn an_end_that_still_holds_stays() {
    let end_of_day = "20261030T225959Z";
    let to = |edit| moved(daily("09:00:00", end_of_day), edit);
    assert_eq!(to(json!({ "start": "2026-10-19T10:00:00" })), end_of_day);
    assert_eq!(to(json!({ "start": "2026-10-20T09:00:00" })), end_of_day);
}

#[test]
fn the_end_has_the_form_of_the_series() {
    let all_day = |until: &str| {
        let mut e = event("2026-10-19T00:00:00", Value::Null, "");
        e["showWithoutTime"] = json!(true);
        e["duration"] = json!("P1D");
        e["recurrenceRules"] = json!([format!("FREQ=DAILY;UNTIL={until}")]);
        e
    };
    let day_later = json!({ "start": "2026-10-20T00:00:00" });
    assert_eq!(moved(all_day("20261030"), day_later), "20261030");
    let timed = json!({ "showWithoutTime": false, "start": "2026-10-19T09:00:00",
                        "timeZone": "Europe/Prague", "duration": "PT1H" });
    assert_eq!(moved(all_day("20261030"), timed), "20261030T080000Z");
    let to_day = json!({ "showWithoutTime": true, "start": "2026-10-19T00:00:00",
                         "timeZone": null, "duration": "P1D" });
    let last = daily("09:00:00", "20261030T080000Z");
    assert_eq!(moved(last, to_day), "20261030");
    let floating = event(
        "2026-10-19T09:00:00",
        Value::Null,
        "FREQ=DAILY;UNTIL=20261030T090000",
    );
    let hour = json!({ "start": "2026-10-19T10:00:00" });
    assert_eq!(moved(floating, hour), "20261030T100000");
}

/// The rule after another start in Prague, from Monday 19 October 2026 at
/// 9:00 on.
fn from(start: &str, rule: &str) -> String {
    let item = event("2026-10-19T09:00:00", json!("Europe/Prague"), rule);
    rule_after(EntityKind::Event, item, json!({ "start": start }))
}

/// Mondays until 9 November from a week later on: 16 November is no part of
/// them. So with weekdays until Friday 30 October from a day later on, and
/// Monday 2 November.
#[test]
fn where_the_dates_stay_the_end_stays() {
    for (rule, start) in [
        ("FREQ=WEEKLY;UNTIL=20261109T080000Z;BYDAY=MO", "10-26T09"),
        ("FREQ=WEEKLY;UNTIL=20261109T080000Z", "10-26T09"),
        ("FREQ=WEEKLY;UNTIL=20261109", "10-26T10"),
        ("FREQ=WEEKLY;UNTIL=20261109T080000Z;BYDAY=MO", "10-20T09"),
        ("FREQ=WEEKLY;UNTIL=20261109T080000Z;BYDAY=MO", "10-12T09"),
        (
            "FREQ=WEEKLY;UNTIL=20261030T080000Z;BYDAY=MO,TU,WE,TH,FR",
            "10-20T09",
        ),
        ("FREQ=DAILY;UNTIL=20261030T080000Z", "10-22T09"),
        (
            "FREQ=MONTHLY;UNTIL=20270315T080000Z;BYMONTHDAY=15",
            "11-02T09",
        ),
        ("FREQ=DAILY;UNTIL=20261030T140000Z;BYHOUR=9,15", "10-20T09"),
        ("FREQ=HOURLY;UNTIL=20261030T140000Z", "10-19T12"),
    ] {
        assert_eq!(from(&format!("2026-{start}:00:00"), rule), rule, "{start}");
    }
    let rule = "FREQ=WEEKLY;UNTIL=20261109T080000Z;BYDAY=MO";
    assert_eq!(
        from("2026-10-26T10:00:00", rule),
        "FREQ=WEEKLY;UNTIL=20261109T090000Z;BYDAY=MO"
    );
}

#[test]
fn where_the_dates_move_the_end_moves() {
    for (start, was, now) in [
        // Mondays become Tuesdays.
        (
            "10-20T09",
            "FREQ=WEEKLY;UNTIL=20261109T080000Z",
            "FREQ=WEEKLY;UNTIL=20261110T080000Z",
        ),
        (
            "10-20T09",
            "FREQ=WEEKLY;UNTIL=20261109",
            "FREQ=WEEKLY;UNTIL=20261110",
        ),
        // The other weeks.
        (
            "10-26T09",
            "FREQ=WEEKLY;INTERVAL=2;UNTIL=20261116T080000Z;BYDAY=MO",
            "FREQ=WEEKLY;INTERVAL=2;UNTIL=20261123T080000Z;BYDAY=MO",
        ),
        (
            "10-19T10",
            "FREQ=HOURLY;INTERVAL=5;UNTIL=20261030T140000Z",
            "FREQ=HOURLY;INTERVAL=5;UNTIL=20261030T150000Z",
        ),
        // The 15th of every other month, five of them.
        (
            "11-19T09",
            "FREQ=MONTHLY;INTERVAL=2;UNTIL=20270615T070000Z;BYMONTHDAY=15",
            "FREQ=MONTHLY;INTERVAL=2;UNTIL=20270715T070000Z;BYMONTHDAY=15",
        ),
    ] {
        assert_eq!(from(&format!("2026-{start}:00:00"), was), now);
    }
}

/// An end no calendar reaches stays; one that only is far moves like any
/// other. Neither is counted to: a series this long does not expand.
#[test]
fn a_far_end_does_not_hold_the_series() {
    for freq in ["DAILY", "WEEKLY", "MONTHLY", "HOURLY", "HOURLY;INTERVAL=5"] {
        for end in ["99991231", "99991231T000000Z", "99991231T235959Z"] {
            let rule = format!("FREQ={freq};UNTIL={end}");
            for start in ["2026-10-19T10:00:00", "2026-10-20T09:00:00"] {
                assert_eq!(from(start, &rule), rule, "{start}");
            }
        }
    }
    for (was, now) in [
        (
            "DAILY;UNTIL=99980101T080000Z",
            "DAILY;UNTIL=99980101T090000Z",
        ),
        (
            "DAILY;UNTIL=29991231T080000Z",
            "DAILY;UNTIL=29991231T090000Z",
        ),
        (
            "HOURLY;UNTIL=20991231T080000Z",
            "HOURLY;UNTIL=20991231T080000Z",
        ),
    ] {
        let now = format!("FREQ={now}");
        assert_eq!(from("2026-10-19T10:00:00", &format!("FREQ={was}")), now);
    }
    let all_day = json!({ "start": "2026-10-19T00:00:00", "showWithoutTime": true,
                          "timeZone": null, "duration": "P1D" });
    for end in ["99991231T000000Z", "99991231T235959Z"] {
        assert_eq!(moved(daily("09:00:00", end), all_day.clone()), "99991231");
    }
}

#[test]
fn a_task_ends_by_its_due() {
    let task = json!({ "uid": "t1", "title": "Water", "due": "2026-10-19T18:00:00",
        "timeZone": "Europe/Prague", "recurrenceRules": ["FREQ=DAILY;UNTIL=20261030T170000Z"] });
    let to = rule_after(
        EntityKind::Task,
        task,
        json!({ "due": "2026-10-19T19:00:00" }),
    );
    assert_eq!(to, "FREQ=DAILY;UNTIL=20261030T180000Z");
}

/// A rule the client changed with the move is what it says; one it sent
/// back as it was is no change of the rule.
#[test]
fn the_clients_own_rule_stands() {
    let item = daily("09:00:00", "20261030T080000Z");
    let doc = merge::apply_patch(EntityKind::Event, None, item.as_object().expect("object"));
    let doc = doc.expect("a series");
    let rules = |rule: &str| {
        let edit = json!({ "start": "2026-10-19T10:00:00", "recurrenceRules": [rule] });
        let edit = edit.as_object().expect("object");
        let out = series::follow(EntityKind::Event, &doc, edit).expect("follows");
        out["recurrenceRules"][0]
            .as_str()
            .expect("a rule")
            .to_owned()
    };
    let shorter = "FREQ=DAILY;UNTIL=20261028T080000Z";
    assert_eq!(rules(shorter), shorter);
    let same = "FREQ=DAILY;UNTIL=20261030T080000Z";
    assert_eq!(rules(same), "FREQ=DAILY;UNTIL=20261030T090000Z");
}

/// An exception of the last occurrence is still one after the move.
#[test]
fn the_exception_of_the_last_occurrence_stays() {
    let mut item = daily("09:00:00", "20261030T080000Z");
    item["recurrenceOverrides"] = json!({ "2026-10-30T09:00:00": { "title": "Demo" } });
    let patch = |v: Value| v.as_object().expect("object").clone();
    let doc = merge::apply_patch(EntityKind::Event, None, &patch(item)).expect("a series");
    let edit = patch(json!({ "start": "2026-10-19T10:00:00" }));
    let new = series::moved(EntityKind::Event, &doc, &edit).expect("moves");
    let new = series::object(&new).expect("object");
    assert_eq!(
        new["recurrenceOverrides"],
        json!({ "2026-10-30T10:00:00": { "title": "Demo" } })
    );
}

/// The move is refused where the end is no time, never the series shortened.
#[test]
fn an_end_that_cannot_be_moved_is_refused() {
    let item = daily("09:00:00", "tomorrow");
    let doc = merge::apply_patch(EntityKind::Event, None, item.as_object().expect("object"));
    let edit = json!({ "start": "2026-10-19T10:00:00" });
    let edit = edit.as_object().expect("object");
    match series::follow(EntityKind::Event, &doc.expect("a series"), edit) {
        Err(MutationError::UnsupportedField { fields }) => assert_eq!(fields, ["recurrenceRules"]),
        other => panic!("{other:?}"),
    }
}
