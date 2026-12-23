//! A series that ends keeps its number of occurrences when it moves: every
//! real series, ended at one of its occurrences by a count, by the moment of
//! the last one and by its day, under every edit of its times.

use std::collections::BTreeMap;

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use musubi_model::EntityKind;
use musubi_model::patch::Map;
use musubi_model::series::anchor;
use musubi_recurrence::{Series, expand, resolve_tzid};
use serde_json::{Value, json};

use crate::shapes::{self, Shape};

/// The edits that say when a series is, but not how it repeats.
const MOVES: &[&str] = &[
    "a day later",
    "an hour later",
    "all day",
    "at a time",
    "in another zone",
    "in UTC",
    "floating",
    "another day of start",
    "another time of start",
    "another day of due",
    "another time of due",
];

/// `None` in a zone of the item's own.
pub fn zone(doc: &Map) -> Option<Option<TimeZone>> {
    match doc.get("timeZone").and_then(Value::as_str) {
        None => Some(None),
        Some(z) => resolve_tzid(z).ok().map(Some),
    }
}

/// The occurrences the rules of `doc` give before `end`.
pub fn occurrences(doc: &Map, end: Timestamp) -> Vec<Timestamp> {
    let rules = doc["recurrenceRules"].as_array().expect("rules").iter();
    let series = Series {
        start: anchor(doc).expect("a time"),
        zone: zone(doc).expect("a known zone"),
        duration: Span::new(),
        rules: rules.map(|r| r.as_str().expect("a rule").into()).collect(),
        exrules: Vec::new(),
        rdates: Vec::new(),
        exdates: Vec::new(),
        overrides: Vec::new(),
    };
    let all = expand(&series, Timestamp::MIN..end, 10_000).expect("a series");
    all.into_iter().map(|i| i.recurrence_id).collect()
}

/// `s` ended at its `n`th occurrence: how the end is written, and the shape.
fn ended(s: &Shape, n: usize) -> Vec<(&'static str, Shape)> {
    let Some(Value::Array(rules)) = s.doc.get("recurrenceRules") else {
        return Vec::new();
    };
    // A second rule and a zone of the file's own are for the first law.
    let ([Value::String(rule)], Some(zone)) = (&rules[..], zone(&s.doc)) else {
        return Vec::new();
    };
    let open = rule
        .split(';')
        .filter(|p| !p.starts_with("COUNT=") && !p.starts_with("UNTIL="));
    let open: String = open.map(|p| format!("{p};")).collect();
    let with = |end: String| json!({ "recurrenceRules": [format!("{open}{end}")] });
    let mut doc = s.doc.clone();
    let count = with(format!("COUNT={n}"));
    doc.extend(count.as_object().expect("a patch").clone());
    let last = *occurrences(&doc, Timestamp::MAX)
        .last()
        .expect("an occurrence");
    let civil: DateTime = last
        .to_zoned(zone.clone().unwrap_or(TimeZone::UTC))
        .datetime();
    let day = civil.strftime("%Y%m%d").to_string();
    let mut ends = vec![("count", count), ("day", with(format!("UNTIL={day}")))];
    if s.doc.get("showWithoutTime") != Some(&json!(true)) {
        let moment = match zone {
            Some(_) => last.strftime("%Y%m%dT%H%M%SZ").to_string(),
            None => civil.strftime("%Y%m%dT%H%M%S").to_string(),
        };
        ends.push(("moment", with(format!("UNTIL={moment}"))));
    }
    let shape = |(name, patch): (_, Value)| {
        let patch = patch.as_object().expect("a patch").clone();
        (name, s.after(patch).expect("the rule is written"))
    };
    ends.into_iter().map(shape).collect()
}

#[test]
fn a_series_that_ends_keeps_its_number_of_occurrences_when_it_moves() {
    let mut wrong = Vec::new();
    let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let series = shapes::all()
        .into_iter()
        .filter(|s| matches!(s.kind, EntityKind::Event | EntityKind::Task));
    for s in series {
        for (end, s) in ended(&s, 40) {
            let before = occurrences(&s.doc, Timestamp::MAX).len();
            for (name, edit) in s.edits() {
                if !MOVES.contains(&&*name) || anchor(&s.doc).is_none() {
                    continue;
                }
                let told = format!("{} | {name} | {} ended by {end}", s.provider, s.name);
                // The first law lists what is refused; an end is no reason.
                let patch = match crate::accepted(&s, &edit) {
                    Ok(Ok(patch)) => patch,
                    Ok(Err(f)) if f.iter().all(|f| !f.contains("Rules")) => continue,
                    other => {
                        wrong.push(format!("{told}: {other:?}"));
                        continue;
                    }
                };
                let Ok(moved) = s.after(patch) else { continue };
                let after = occurrences(&moved.doc, Timestamp::MAX).len();
                if after != before {
                    let rules = (&s.doc["recurrenceRules"], &moved.doc["recurrenceRules"]);
                    wrong.push(format!("{told}: {before} became {after}, {rules:?}"));
                }
                *seen.entry((s.provider, end)).or_default() += 1;
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for provider in ["Google Calendar", "iCalendar event", "iCalendar task"] {
        for end in ["count", "day", "moment"] {
            let n = seen.get(&(provider, end)).copied().unwrap_or(0);
            assert!(n > 0, "no {provider} series ended by {end} moved");
        }
    }
}
