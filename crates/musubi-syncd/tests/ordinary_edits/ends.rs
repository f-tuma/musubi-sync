//! The end of a series follows its dates when it moves: every real series,
//! ended at one of its occurrences by a count, by the moment of the last one
//! and by its day, under every edit of its times.

use std::collections::BTreeMap;

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use musubi_model::EntityKind;
use musubi_model::patch::Map;
use musubi_model::series::anchor;
use musubi_recurrence::{Series, expand, resolve_tzid};
use serde_json::{Value, json};

use crate::shapes::{self, Shape};
use crate::world::World;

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

/// The dates of `doc` after `after`; those of its rule without the end with
/// `endless`, up to well after the end of an [`ended`] series.
fn dates(doc: &Map, after: Date, endless: bool) -> Vec<Date> {
    let mut doc = doc.clone();
    let mut to = Timestamp::MAX;
    if endless {
        let rule = doc["recurrenceRules"][0].as_str().expect("a rule");
        let open = rule.split(';').filter(|p| !p.starts_with("UNTIL="));
        doc["recurrenceRules"] = json!([open.collect::<Vec<_>>().join(";")]);
        let start = anchor(&doc).expect("a time").date();
        let start = start.to_zoned(TimeZone::UTC).expect("a date").timestamp();
        to = start + jiff::SignedDuration::from_hours(24 * 365 * 4);
    }
    let zone = zone(&doc).expect("a known zone").unwrap_or(TimeZone::UTC);
    let on = occurrences(&doc, to).into_iter();
    let on = on.map(|t| t.to_zoned(zone.clone()).date());
    on.filter(|d| *d > after).collect()
}

/// What is wrong with the end of `new`, the series `old` after a move.
/// Where the rule still gives the dates it gave, the last date is the same;
/// else there are as many occurrences, which a `COUNT` always says.
fn wrong_end(old: &Map, new: &Map, end: &str) -> Option<String> {
    let start = |doc: &Map| anchor(doc).expect("a time").date();
    let later = start(old).max(start(new));
    let common = |doc: &Map| -> Vec<Date> {
        let all = dates(doc, later, true);
        all.into_iter().take(60).collect()
    };
    if end != "count" && common(old) == common(new) {
        let (was, now) = (dates(old, later, false), dates(new, later, false));
        return (was != now).then(|| format!("{:?} became {:?}", was.last(), now.last()));
    }
    let count = |doc: &Map| occurrences(doc, Timestamp::MAX).len();
    let (was, now) = (count(old), count(new));
    (was != now).then(|| format!("{was} became {now}"))
}

/// What is wrong with the ends of the series `s` when it moves, and the ends
/// it was moved with.
fn moved(s: &Shape) -> (Vec<String>, Vec<&'static str>) {
    let (mut wrong, mut seen) = (Vec::new(), Vec::new());
    let mut w = World::new(s);
    for (end, s) in ended(s, 40) {
        for (name, edit) in s.edits() {
            if !MOVES.contains(&&*name) || anchor(&s.doc).is_none() {
                continue;
            }
            let told = format!("{} | {name} | {} ended by {end}", s.provider, s.name);
            // The first law lists what is refused; an end is no reason.
            let moved = match w.edit(&s, &edit) {
                Ok(Ok(written)) => written.shape,
                Ok(Err(f)) if f.iter().all(|f| !f.contains("Rules")) => continue,
                Ok(Err(f)) => {
                    wrong.push(format!("{told}: refused for {f:?}"));
                    continue;
                }
                Err(e) => {
                    wrong.push(format!("{told}: {e}"));
                    continue;
                }
            };
            if let Some(what) = wrong_end(&s.doc, &moved.doc, end) {
                let rules = (&s.doc["recurrenceRules"], &moved.doc["recurrenceRules"]);
                wrong.push(format!("{told}: {what}, {rules:?}"));
            }
            seen.push(end);
        }
    }
    (wrong, seen)
}

#[test]
fn the_end_of_a_series_follows_its_dates() {
    let mut wrong = Vec::new();
    let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut series = shapes::all();
    series.retain(|s| matches!(s.kind, EntityKind::Event | EntityKind::Task));
    for (s, (bad, ends)) in crate::each(&series, moved) {
        wrong.extend(bad);
        for end in ends {
            *seen.entry((s.provider, end)).or_default() += 1;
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
