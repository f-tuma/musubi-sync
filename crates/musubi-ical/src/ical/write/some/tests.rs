//! [`super::same`] against bodies with one line changed: each is not the
//! item, only the choice of the base may differ.

use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::{CalendarEvent, Event, Raw};

use super::same;
use crate::IcalCodec;
use crate::ical::write::Writable;
use crate::patch::{Map, obj};

const FIXTURE: &str = include_str!("../../../../tests/fixtures/events/exceptions_only.ics");
/// The end of the second occurrence's component, first in the file, and
/// of the first's.
const SECOND_END: &str = "ORGANIZER:mailto:alex@example.com\nEND:VEVENT\nBEGIN:VEVENT\n";
const FIRST_END: &str = "ORGANIZER:mailto:alex@example.com\nEND:VEVENT\nEND:VCALENDAR\n";

fn cancelled(body: &str, end: &str) -> String {
    let (org, rest) = end.split_once('\n').expect("two lines");
    body.replacen(end, &format!("{org}\nSTATUS:CANCELLED\n{rest}"), 1)
}

/// The item `body` decodes to, as the write compares it; `None` for a body
/// the write refuses before it compares.
fn decodes(body: &str) -> Option<Map> {
    let raw = Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    };
    match <IcalCodec as Codec<Event>>::decode(&raw) {
        Decoded::Canonical(e) => Some(obj(&Writable::project(&e).0).expect("an object")),
        _ => None,
    }
}

fn item(body: &str) -> Map {
    decodes(body).unwrap_or_else(|| panic!("{body} decodes"))
}

fn holds(body: &str, new: &Map) -> bool {
    decodes(body).is_some_and(|got| same::<CalendarEvent>(body, &got, new).expect("compared"))
}

/// The component of the occurrence at `rid` (`YYYYMMDDTHHMMSSZ`) in `body`,
/// and its other component: their byte ranges.
fn split(body: &str, rid: &str) -> ((usize, usize), (usize, usize)) {
    let ranges: Vec<(usize, usize)> = body
        .match_indices("BEGIN:VEVENT\n")
        .map(|(start, _)| {
            let end = start + body[start..].find("END:VEVENT\n").expect("an end");
            (start, end + "END:VEVENT\n".len())
        })
        .collect();
    let [a, b] = ranges[..] else {
        panic!("two components")
    };
    let line = format!("RECURRENCE-ID:{rid}\n");
    match body[a.0..a.1].contains(&line) {
        true => (a, b),
        false => (b, a),
    }
}

/// `body` with the first line of `range` that starts with `prefix`
/// replaced by `line`.
fn changed(body: &str, range: (usize, usize), prefix: &str, line: &str) -> String {
    let at = range.0 + body[range.0..range.1].find(prefix).expect("the line");
    let end = at + body[at..].find('\n').expect("its end") + 1;
    format!("{}{line}{}", &body[..at], &body[end..])
}

#[test]
fn one_changed_line_is_not_the_item() {
    let neither = cancelled(&cancelled(FIXTURE, SECOND_END), FIRST_END);
    let no_first = cancelled(FIXTURE, FIRST_END);
    for body in [FIXTURE.to_owned(), no_first.clone(), neither.clone()] {
        let new = item(&body);
        assert!(holds(&body, &new), "{body}");
        let rid = new["recurrenceId"].as_str().expect("a recurrence id");
        let rid = format!("{}Z", rid.replace(['-', ':'], ""));
        let (base, other) = split(&body, &rid);
        let summary = &body[base.0..base.1]
            .lines()
            .find(|l| l.starts_with("SUMMARY:"))
            .map(|l| format!("{l}\n"))
            .expect("a title");
        for (prefix, line) in [
            ("SUMMARY:", "SUMMARY:Other\n".to_owned()),
            ("DTSTART:", "DTSTART:20261203T170000Z\n".to_owned()),
            ("DURATION:", "DURATION:PT45M\n".to_owned()),
            ("SUMMARY:", format!("{summary}SEQUENCE:9\n")),
            ("SUMMARY:", format!("{summary}CLASS:PRIVATE\n")),
            ("UID:", "UID:other@example.com\n".to_owned()),
        ] {
            let wrong = changed(&body, base, prefix, &line);
            assert!(!holds(&wrong, &new), "{prefix} -> {line:?} in\n{wrong}");
        }
        // The other component: gone, live again, or with another title.
        let gone = format!("{}{}", &body[..other.0], &body[other.1..]);
        assert!(!holds(&gone, &new), "without the other:\n{gone}");
        let wrong = match body[other.0..other.1].contains("STATUS:CANCELLED") {
            true => changed(&body, other, "STATUS:", ""),
            false => changed(&body, other, "SUMMARY:", "SUMMARY:Other\n"),
        };
        assert!(!holds(&wrong, &new), "the other changed:\n{wrong}");
    }
    // The base may differ: the second cancelled beside the first, with its
    // members, is the body every occurrence of which is cancelled.
    let mut second_base = item(&no_first);
    assert_eq!(second_base["recurrenceId"], "2026-12-10T15:00:00");
    second_base.insert("status".into(), "cancelled".into());
    assert!(holds(&neither, &second_base));
}

/// An item whose recurrence ids are in another zone than its start is not
/// one of some occurrences: the write does not compare it by them.
#[test]
fn recurrence_ids_in_another_zone_are_not_compared() {
    let body = FIXTURE
        .replace(
            "RECURRENCE-ID:20261203T150000Z",
            "RECURRENCE-ID;VALUE=DATE-TIME:20261203T150000",
        )
        .replace(
            "RECURRENCE-ID:20261210T150000Z",
            "RECURRENCE-ID;VALUE=DATE-TIME:20261210T150000",
        );
    let got = item(&body);
    assert_ne!(
        got.get("recurrenceIdTimeZone"),
        got.get("timeZone"),
        "{got:?}"
    );
    assert!(!holds(&body, &got));
}
