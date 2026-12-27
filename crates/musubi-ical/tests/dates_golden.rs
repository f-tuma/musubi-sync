//! What an ordinary edit of a series does to its date lines and exceptions:
//! the cases the law of the forms' edits (`musubi-syncd`,
//! `ordinary_edits`) found refused or written too widely.

use musubi_ical::IcalCodec;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch};
use musubi_model::{Event, Raw, Task};
use serde_json::{Value, json};

fn body(component: &str, lines: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//x//EN\nBEGIN:{component}\nUID:e1\n\
         DTSTAMP:20261101T000000Z\n{lines}\nEND:{component}\nEND:VCALENDAR\n"
    )
    .replace('\n', "\r\n")
}

/// The body after `patch`, each line on its own.
fn patched(base: &str, patch: Value) -> String {
    let raw = Raw {
        media_type: MediaType::Calendar,
        body: base.as_bytes().to_vec(),
    };
    let patch = EventPatch(patch.as_object().cloned().expect("a patch"));
    let out = <IcalCodec as CodecWrite<Event>>::encode(Some(&raw), &patch).expect("written");
    String::from_utf8(out.body)
        .expect("utf-8")
        .replace("\r\n ", "")
}

fn at(day: u32) -> String {
    format!("recurrenceOverrides/2026-11-{day}T10:00:00")
}

/// `a` and `b` differ in the lines `gone` and `new` only.
fn differs(a: &str, b: &str, gone: &[&str], new: &[&str]) {
    let only = |a: &str, b: &str| -> Vec<String> {
        let mut rest: Vec<&str> = b.lines().collect();
        a.lines()
            .filter(|l| match rest.iter().position(|r| r == l) {
                Some(i) => {
                    rest.remove(i);
                    false
                }
                None => true,
            })
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(only(a, b), gone, "gone\n{b}");
    assert_eq!(only(b, a), new, "new\n{b}");
}

const DAILY: &str =
    "DTSTART:20261112T100000Z\nDTEND:20261112T110000Z\nSUMMARY:Call\nRRULE:FREQ=DAILY;COUNT=9";

#[test]
fn two_dates_of_one_line_are_restored_in_one_edit() {
    let line = "EXDATE;X-A=1:20261113T100000Z,20261114T100000Z,20261115T100000Z";
    let base = body("VEVENT", &format!("{DAILY}\n{line}"));
    let out = patched(&base, json!({(at(13)): null, (at(15)): null}));
    differs(&base, &out, &[line], &["EXDATE;X-A=1:20261114T100000Z"]);
    let all = patched(&base, json!({"recurrenceOverrides": null}));
    differs(&base, &all, &[line], &[]);
}

/// A client may both exclude an occurrence and leave its component.
#[test]
fn a_restored_occurrence_loses_its_excluded_date_too() {
    let base = body(
        "VEVENT",
        &format!(
            "{DAILY}\nEXDATE:20261113T100000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:e1\n\
             DTSTAMP:20261101T000000Z\nRECURRENCE-ID:20261113T100000Z\n\
             DTSTART:20261113T100000Z\nDTEND:20261113T110000Z\nSUMMARY:Call\nSTATUS:CANCELLED"
        ),
    );
    let out = patched(&base, json!({(at(13)): null}));
    assert!(
        !out.contains("EXDATE") && !out.contains("RECURRENCE-ID"),
        "{out}"
    );
}

const PLAIN: &str = "RDATE;X-A=1:20261130T100000Z";
const PERIODS: &str = "RDATE;VALUE=PERIOD:20261128T100000Z/PT3H,20261129T100000Z/PT2H";

fn added() -> String {
    body("VEVENT", &format!("{DAILY}\n{PLAIN}\n{PERIODS}"))
}

#[test]
fn an_added_date_with_its_own_length_is_edited() {
    let base = added();
    let left = "RDATE;VALUE=PERIOD:20261129T100000Z/PT2H";
    // Removed and cancelled, it leaves the line it shares.
    for gone in [Value::Null, json!({"excluded": true})] {
        let out = patched(&base, json!({(at(28)): gone}));
        assert!(out.contains(&format!("{left}\r\n")), "{out}");
        assert!(out.contains(PLAIN) && !out.contains("28T100000Z/"), "{out}");
    }
    // Renamed, it stays added and gets a component that has its length.
    let out = patched(&base, json!({(format!("{}/title", at(28))): "Long call"}));
    assert!(out.contains(PLAIN) && out.contains(PERIODS), "{out}");
    assert!(
        out.contains("SUMMARY:Long call\r\n") && out.contains("RECURRENCE-ID:20261128T100000Z\r\n"),
        "{out}"
    );
}

/// The added dates with a length of their own are written against the
/// length of the series; a plain date follows it as it stands.
#[test]
fn another_length_of_the_series_leaves_plain_added_dates_alone() {
    let out = patched(&added(), json!({"duration": "PT3H"}));
    assert!(out.contains(&format!("{PLAIN}\r\n")), "{out}");
    let back = patched(&out, json!({"duration": "PT1H"}));
    assert!(back.contains(&format!("{PLAIN}\r\n")), "{back}");
}

#[test]
fn cancelling_the_series_leaves_the_added_dates() {
    let base = added();
    let out = patched(&base, json!({"status": "cancelled"}));
    differs(&base, &out, &[], &["STATUS:CANCELLED"]);
}

/// A zone whose definition holds no rule can be left for another.
#[test]
fn a_zone_without_a_rule_is_left() {
    let base = include_str!("fixtures/events/zone_unconvertible.ics");
    let out = patched(base, json!({"timeZone": "Europe/Prague"}));
    assert!(out.contains("DTSTART;TZID=Europe/Prague:"), "{out}");
}

/// A completed occurrence without times takes the days and the zone of the
/// series: it changed neither.
#[test]
fn an_exception_without_times_has_the_form_of_the_series() {
    for start in [
        "DTSTART;VALUE=DATE:20261112",
        "DTSTART;TZID=Europe/Prague:20261112T090000",
    ] {
        let id = start
            .replace("DTSTART", "RECURRENCE-ID")
            .replace("1112", "1113");
        let base = body(
            "VTODO",
            &format!(
                "{start}\nSUMMARY:Water\nRRULE:FREQ=DAILY;COUNT=5\nEND:VTODO\nBEGIN:VTODO\n\
                 UID:e1\nDTSTAMP:20261101T000000Z\n{id}\nSUMMARY:Water\nSTATUS:COMPLETED"
            ),
        );
        let raw = Raw {
            media_type: MediaType::Calendar,
            body: base.into_bytes(),
        };
        let Decoded::Canonical(canonical) = <IcalCodec as Codec<Task>>::decode(&raw) else {
            panic!("not read in full");
        };
        let o = json!(canonical.recurrence_overrides);
        let o = o.as_object().and_then(|o| o.values().next()).expect("one");
        assert!(
            o.get("timeZone").is_none() && o.get("showWithoutTime").is_none(),
            "{o}"
        );
    }
}
