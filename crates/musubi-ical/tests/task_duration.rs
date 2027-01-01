//! The expected effort of a task, `DURATION` of a VTODO, which RFC 5545
//! 3.6.2 does not allow beside `DUE`: a patch that makes or changes that
//! pair is refused naming both fields; a pair another client wrote stays as
//! it is, and every result without one is written, removals included.

use musubi_ical::IcalCodec;
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, TaskPatch, Unsupported};
use musubi_model::{Codec, Decoded, Raw, Task};
use serde_json::{Map, Value, json};

/// A VTODO with the given time lines.
fn task(lines: &str) -> Raw {
    let body = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//duration//EN\r\nBEGIN:VTODO\r\n\
         UID:effort@example.com\r\nDTSTAMP:20261101T000000Z\r\n{lines}SUMMARY:Plan\r\n\
         END:VTODO\r\nEND:VCALENDAR\r\n"
    );
    Raw {
        media_type: MediaType::Calendar,
        body: body.into_bytes(),
    }
}

const START: &str = "DTSTART:20261102T090000Z\r\n";
const DUE: &str = "DUE:20261105T170000Z\r\n";
const EFFORT: &str = "DURATION:PT1H\r\n";

fn patch(v: Value) -> Map<String, Value> {
    v.as_object().expect("a patch").clone()
}

fn encode(base: &Raw, p: &Map<String, Value>) -> Result<Raw, Unsupported> {
    <IcalCodec as CodecWrite<Task>>::encode(Some(base), &TaskPatch(p.clone()))
}

fn decoded(raw: &Raw) -> Map<String, Value> {
    let Decoded::Canonical(t) = <IcalCodec as Codec<Task>>::decode(raw) else {
        panic!("no task in {raw:?}");
    };
    let v = serde_json::to_value(&t).expect("json");
    v.as_object().expect("object").clone()
}

/// `p` over `base` is written, and the written body reads back as the item
/// read from `base` with `p` applied.
fn written(base: &Raw, p: Value) -> String {
    let p = patch(p);
    let out = encode(base, &p).unwrap_or_else(|e| panic!("{p:?}: {e:?}"));
    let mut want = Value::Object(decoded(base));
    musubi_model::patch::apply(&mut want, &p).expect("applies");
    assert_eq!(Value::Object(decoded(&out)), want, "{p:?}");
    String::from_utf8(out.body).expect("utf-8")
}

#[test]
fn a_patch_that_makes_or_changes_due_beside_a_duration_is_refused_naming_both() {
    let both = vec!["due".to_owned(), "estimatedDuration".to_owned()];
    for (lines, p) in [
        // Setting only the due day of a task with a start and an effort.
        (
            format!("{START}{EFFORT}"),
            json!({ "due": "2026-11-05T17:00:00" }),
        ),
        // Setting an effort on a task with a due day.
        (DUE.to_owned(), json!({ "estimatedDuration": "PT2H" })),
        (
            format!("{START}{DUE}"),
            json!({ "estimatedDuration": "PT2H" }),
        ),
        // Changing either of a pair another client wrote.
        (
            format!("{DUE}{EFFORT}"),
            json!({ "due": "2026-11-06T17:00:00" }),
        ),
        (
            format!("{DUE}{EFFORT}"),
            json!({ "estimatedDuration": "PT3H" }),
        ),
    ] {
        let e = encode(&task(&lines), &patch(p.clone())).expect_err(&format!("{lines}{p}"));
        assert_eq!(e.fields, both, "{lines}{p}");
    }
}

#[test]
fn every_result_without_the_pair_is_written() {
    // The effort removed from a pair another client wrote.
    let out = written(
        &task(&format!("{DUE}{EFFORT}")),
        json!({ "estimatedDuration": null }),
    );
    assert!(out.contains(DUE) && !out.contains("DURATION"), "{out}");
    // The due day traded for an effort, and a start with an effort.
    let out = written(
        &task(&format!("{START}{DUE}{EFFORT}")),
        json!({ "due": null, "estimatedDuration": "PT3H" }),
    );
    assert!(
        out.contains("DURATION:PT3H\r\n") && !out.contains("DUE"),
        "{out}"
    );
    let out = written(
        &task(EFFORT),
        json!({ "start": "2026-11-02T09:00:00", "timeZone": "Etc/UTC", "estimatedDuration": "PT3H" }),
    );
    assert!(out.contains("DURATION:PT3H\r\n"), "{out}");
    // The start cleared: the effort is the item's, and stays.
    let out = written(
        &task(&format!("{START}{EFFORT}")),
        json!({ "start": null, "timeZone": null }),
    );
    assert!(out.contains(EFFORT), "{out}");
    // An effort on a task without times.
    let out = written(&task(""), json!({ "estimatedDuration": "PT2H" }));
    assert!(out.contains("DURATION:PT2H\r\n"), "{out}");
}

#[test]
fn a_pair_another_client_wrote_stays_through_other_edits() {
    let base = task(&format!("{START}{DUE}{EFFORT}"));
    let out = written(&base, json!({ "title": "Plan more" }));
    assert!(out.contains(DUE) && out.contains(EFFORT), "{out}");
    let out = written(&base, json!({ "start": "2026-11-03T09:00:00" }));
    assert!(out.contains(DUE) && out.contains(EFFORT), "{out}");
}

/// A daily series from 2 November.
const DAILY: &str = "RRULE:FREQ=DAILY;COUNT=5\r\n";
/// Its occurrence on 3 November.
const THIRD: &str = "2026-11-03T09:00:00";

#[test]
fn an_occurrence_given_due_beside_a_duration_is_refused_naming_both() {
    let at = |k: &str| format!("recurrenceOverrides/{THIRD}/{k}");
    let both = vec![at("due"), at("estimatedDuration")];
    for (lines, p) in [
        // A due day on one occurrence of a series with an effort: the pair
        // comes of the series' effort and the override's due day.
        (
            format!("{START}{EFFORT}{DAILY}"),
            json!({ "recurrenceOverrides": { THIRD: { "due": "2026-11-03T17:00:00" } } }),
        ),
        // An effort on one occurrence of a series with a due day.
        (
            format!("{START}{DUE}{DAILY}"),
            json!({ "recurrenceOverrides": { THIRD: { "estimatedDuration": "PT2H" } } }),
        ),
    ] {
        let e = encode(&task(&lines), &patch(p.clone())).expect_err(&format!("{lines}{p}"));
        assert_eq!(e.fields, both, "{lines}{p}");
    }
    // The occurrence without the series' effort may take a due day.
    let base = task(&format!("{START}{EFFORT}{DAILY}"));
    let p = json!({ "recurrenceOverrides": { THIRD: {
        "due": "2026-11-03T17:00:00", "estimatedDuration": null } } });
    let out = encode(&base, &patch(p.clone())).unwrap_or_else(|e| panic!("{p}: {e:?}"));
    let out = String::from_utf8(out.body).expect("utf-8");
    let exception = &out[out.find("RECURRENCE-ID").expect(&out)..];
    assert!(
        exception.contains("DUE") && !exception.contains("DURATION"),
        "{out}"
    );
}
