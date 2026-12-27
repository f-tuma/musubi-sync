//! What a user did to single occurrences stays with them, whatever they do
//! to the series: checked on the written body by expanding the series before
//! and after the edit, without asking the engine which occurrence is which.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use musubi_model::EntityKind;
use musubi_model::patch::Map;
use musubi_model::series::anchor;
use serde_json::{Value, json};

use crate::ends::{occurrences, zone};
use crate::shapes::{self, Shape};
use crate::world::World;

/// The edits of when a series is.
const EDITS: &[&str] = &[
    "a day later",
    "a day later by its weekday",
    "an hour later",
    "end the series",
    "another rule",
    "another day of start",
    "another time of start",
    "another day of due",
    "another time of due",
];

/// The occurrences of `doc` in the three years from its start.
fn early(doc: &Map) -> Vec<Timestamp> {
    let start = anchor(doc).expect("a time").date();
    let end = start.saturating_add(jiff::Span::new().years(3));
    let end = end.to_zoned(TimeZone::UTC).expect("a time").timestamp();
    occurrences(doc, end)
}

/// The days on which the rules of `doc` give an occurrence.
fn days(doc: &Map) -> Vec<Date> {
    let zone = zone(doc).flatten().unwrap_or(TimeZone::UTC);
    let day = |t: Timestamp| t.to_zoned(zone.clone()).date();
    early(doc).into_iter().map(day).collect()
}

/// The exceptions of `doc` by the day of their occurrence, without times.
fn exceptions(doc: &Map) -> BTreeMap<Date, Value> {
    let all = doc.get("recurrenceOverrides").and_then(Value::as_object);
    let one = |(k, o): (&String, &Value)| {
        let mut o = o.clone();
        let own = o.as_object_mut().expect("an override");
        own.retain(|m, _| !["start", "due", "duration"].contains(&m.as_str()));
        (k.parse::<DateTime>().expect("a time").date(), o)
    };
    all.into_iter().flatten().map(one).collect()
}

/// `s` with its 3rd occurrence cancelled and its 5th renamed, where it has
/// so many and no exception there.
fn excepted(s: &Shape) -> Option<Shape> {
    let zone = zone(&s.doc)?.unwrap_or(TimeZone::UTC);
    let on = early(&s.doc);
    let key = |n: usize| Some(on.get(n)?.to_zoned(zone.clone()).datetime());
    let (third, fifth) = (key(2)?, key(4)?);
    let mut all = s.doc.get("recurrenceOverrides").cloned();
    let own = all.get_or_insert_with(|| json!({})).as_object_mut()?;
    own.insert(third.to_string(), json!({ "excluded": true }));
    let mut renamed = json!({ "title": "Renamed" });
    // The due of a task is not the series' plus the days between: one of its
    // own says it, as every read one does.
    let time = |k: &str| s.doc.get(k)?.as_str()?.parse::<DateTime>().ok();
    if let (Some(start), Some(due)) = (time("start"), time("due")) {
        let due = fifth.saturating_add(start.duration_until(due));
        renamed["due"] = json!(due.to_string());
    }
    own.insert(fifth.to_string(), renamed);
    s.after(Map::from_iter([("recurrenceOverrides".into(), all?)]))
        .ok()
}

/// What is wrong with the exceptions of `s` when the series is edited, and
/// the edits it took.
fn edited(s: &Shape) -> (Vec<String>, Vec<String>) {
    let (mut wrong, mut seen) = (Vec::new(), Vec::new());
    let mut w = World::new(s);
    let (was, on) = (exceptions(&s.doc), days(&s.doc));
    for (name, edit) in s.edits() {
        if !EDITS.contains(&&*name) {
            continue;
        }
        let told = format!("{} | {name} | {}", s.provider, s.name);
        let moved = match w.edit(s, &edit) {
            Ok(Ok(written)) => written.shape,
            // The first law lists what is refused.
            Ok(Err(_)) => continue,
            Err(e) => {
                wrong.push(format!("{told}: {e}"));
                continue;
            }
        };
        let (now, still) = (exceptions(&moved.doc), days(&moved.doc));
        for (day, o) in was.iter().filter(|(d, _)| on.contains(d)) {
            if still.contains(day) && now.get(day) != Some(o) {
                wrong.push(format!("{told}: {day} {o} is now {:?}", now.get(day)));
            }
        }
        // No occurrence gets a change nobody made.
        for (day, o) in now.iter().filter(|(d, _)| still.contains(d)) {
            if !was.values().any(|w| w == o) {
                wrong.push(format!("{told}: {day} has {o}"));
            }
        }
        seen.push(name);
    }
    (wrong, seen)
}

#[test]
fn an_exception_stays_on_a_day_the_series_still_has() {
    let series = shapes::all().into_iter().filter(|s| {
        // At Google each exception is an object of its own.
        matches!(s.kind, EntityKind::Event | EntityKind::Task)
            && s.provider.starts_with("iCalendar")
            && s.doc.contains_key("recurrenceRules")
            && zone(&s.doc).is_some()
            && anchor(&s.doc).is_some()
    });
    let series: Vec<Shape> = series.filter_map(|s| excepted(&s)).collect();
    let (mut wrong, mut seen) = (Vec::new(), Vec::new());
    for (_, (bad, edits)) in crate::each(&series, edited) {
        wrong.extend(bad);
        seen.extend(edits);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for name in EDITS {
        let edited = seen.iter().any(|n| n == name);
        assert!(edited, "no series got the edit \"{name}\"");
    }
}
