//! Laws of [`follow`] over random rules, ends, exceptions and moves. The
//! occurrences before and after come from the rules alone, so nothing here
//! asks the code under test which occurrence is which.

use jiff::civil::{Date, Time};
use jiff::{SignedDuration, Timestamp, ToSpan, Unit};
use musubi_recurrence::{Series, expand};
use proptest::prelude::*;
use proptest::sample::{select, subsequence};
use serde_json::json;

use super::*;

const DAYS: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
/// No time a clock change skips or repeats.
const HOURS: [(i8, i8); 4] = [(0, 30), (9, 0), (14, 0), (23, 30)];

#[derive(Debug, Clone, Copy)]
enum Zone {
    Named,
    Floating,
    AllDay,
}

#[derive(Debug, Clone)]
struct Case {
    /// The rule without its end, and with its days moved by the days.
    rule: String,
    rotated: Option<String>,
    start: DateTime,
    to: DateTime,
    zone: Zone,
    /// The end: `None`, a `COUNT`, or an `UNTIL` so long after the last one.
    end: Option<(usize, Option<i64>)>,
    /// The places of the renamed and of the cancelled occurrences.
    renamed: BTreeSet<usize>,
    cancelled: BTreeSet<usize>,
}

fn rule() -> impl Strategy<Value = (String, Vec<usize>)> {
    let days = || subsequence((0..7).collect::<Vec<usize>>(), 1..5);
    let with = |r: String| (r, Vec::new());
    prop_oneof![
        3 => (1..3u8, days()).prop_map(|(n, d)| (format!("FREQ=WEEKLY;INTERVAL={n}"), d)),
        1 => (1..4u8).prop_map(move |n| with(format!("FREQ=DAILY;INTERVAL={n}"))),
        1 => (1..3u8).prop_map(move |n| with(format!("FREQ=WEEKLY;INTERVAL={n}"))),
        1 => (1..29u8).prop_map(move |d| with(format!("FREQ=MONTHLY;BYMONTHDAY={d}"))),
        1 => (select(vec![1, 2, 3, -1]), 0..7usize)
            .prop_map(move |(n, d)| with(format!("FREQ=MONTHLY;BYDAY={n}{}", DAYS[d]))),
    ]
}

fn by_day(rule: &str, days: &[usize], by: i64) -> String {
    if days.is_empty() {
        return rule.to_owned();
    }
    let names = days.iter().map(|d| {
        let at = i64::try_from(*d).expect("a weekday") + by;
        DAYS[usize::try_from(at.rem_euclid(7)).expect("a weekday")]
    });
    format!("{rule};BYDAY={}", names.collect::<Vec<_>>().join(","))
}

fn case() -> impl Strategy<Value = Case> {
    let zone = select(vec![Zone::Named, Zone::Named, Zone::Floating, Zone::AllDay]);
    let end = prop_oneof![
        Just(None),
        (2..14usize).prop_map(|n| Some((n, None))),
        (2..14usize, 0..20i64).prop_map(|(n, h)| Some((n, Some(h)))),
    ];
    let places = || proptest::collection::btree_set(0..12usize, 0..4);
    let times = (select(HOURS.to_vec()), select(HOURS.to_vec()));
    (
        rule(),
        (0..70i64, -10..11i64),
        times,
        zone,
        end,
        places(),
        places(),
    )
        .prop_map(
            |((rule, days), (first, by), (from, to), zone, end, renamed, cancelled)| {
                let at = |days: i64, (h, m): (i8, i8)| {
                    let date = jiff::civil::date(2026, 9, 1) + days.days();
                    let all_day = matches!(zone, Zone::AllDay);
                    date.to_datetime(if all_day {
                        Time::midnight()
                    } else {
                        Time::constant(h, m, 0, 0)
                    })
                };
                Case {
                    rotated: (!days.is_empty() && by % 7 != 0).then(|| by_day(&rule, &days, by)),
                    rule: by_day(&rule, &days, 0),
                    start: at(first, from),
                    to: at(first + by, to),
                    zone,
                    end,
                    cancelled: cancelled.difference(&renamed).copied().collect(),
                    renamed,
                }
            },
        )
}

/// `item` with its rules going on for ever.
fn endless(item: &Map) -> Map {
    let mut item = item.clone();
    for rule in item["recurrenceRules"].as_array_mut().expect("rules") {
        let parts = rule.as_str().expect("a rule").split(';');
        let open = parts.filter(|p| !p.starts_with("UNTIL=") && !p.starts_with("COUNT="));
        *rule = json!(open.collect::<Vec<_>>().join(";"));
    }
    item
}

/// The occurrences `item` has by its rules, in the two years from September
/// 2026 on, as wall times.
fn on(item: &Map) -> Vec<DateTime> {
    let zone = zone(item).expect("a known zone");
    let rules = item["recurrenceRules"].as_array().expect("rules").iter();
    let series = Series {
        start: anchor(item).expect("a start"),
        zone: zone.clone(),
        duration: jiff::Span::new(),
        rules: rules.map(|r| r.as_str().expect("a rule").into()).collect(),
        exrules: Vec::new(),
        rdates: Vec::new(),
        exdates: Vec::new(),
        overrides: Vec::new(),
    };
    let to: Timestamp = "2028-09-01T00:00:00Z".parse().expect("a time");
    let all = expand(&series, Timestamp::MIN..to, usize::MAX).expect("a series");
    let zone = zone.unwrap_or(TimeZone::UTC);
    let wall = |t: Timestamp| t.to_zoned(zone.clone()).datetime();
    all.into_iter().map(|i| wall(i.recurrence_id)).collect()
}

impl Case {
    fn far(&self) -> bool {
        self.to.duration_since(self.start).abs() >= SignedDuration::from_hours(12)
    }

    /// The occurrence `k` on its own day at the new time; a move over
    /// midnight by less than half a day is one of the time.
    fn own_day(&self, k: DateTime) -> DateTime {
        match self.far() {
            true => k.date().to_datetime(self.to.time()),
            false => self.along(k),
        }
    }

    /// The occurrence `k` as far on as the start goes.
    fn along(&self, k: DateTime) -> DateTime {
        k + self.start.until((Unit::Day, self.to)).expect("in range")
    }

    /// The series before the edit, with its occurrences.
    fn series(&self) -> (CanonicalJson, Vec<DateTime>) {
        let mut doc = json!({
            "uid": "u1", "title": "Standup", "start": self.start.to_string(),
            "duration": "PT30M", "recurrenceRules": [self.rule],
        });
        match self.zone {
            Zone::Named => doc["timeZone"] = json!("Europe/Prague"),
            Zone::Floating => {}
            Zone::AllDay => {
                doc["showWithoutTime"] = json!(true);
                doc["duration"] = json!("P1D");
            }
        }
        if let Some((n, until)) = self.end {
            doc["recurrenceRules"] = json!([format!("{};COUNT={n}", self.rule)]);
            let last = *on(doc.as_object().expect("object")).last().expect("a last");
            if let Some(hours) = until {
                let end = last + hours.hours();
                let end = match self.zone {
                    Zone::AllDay => last.strftime("%Y%m%d").to_string(),
                    Zone::Floating => end.strftime("%Y%m%dT%H%M%S").to_string(),
                    Zone::Named => {
                        let zone = TimeZone::get("Europe/Prague").expect("a zone");
                        let end = end.to_zoned(zone).expect("a time").timestamp();
                        end.strftime("%Y%m%dT%H%M%SZ").to_string()
                    }
                };
                doc["recurrenceRules"] = json!([format!("{};UNTIL={end}", self.rule)]);
            }
        }
        let was = on(doc.as_object().expect("object"));
        let mut overrides = Map::new();
        for i in self.renamed.iter().filter(|i| **i < was.len()) {
            overrides.insert(was[*i].to_string(), json!({ "title": was[*i].to_string() }));
        }
        for i in self.cancelled.iter().filter(|i| **i < was.len()) {
            overrides.insert(was[*i].to_string(), json!({ "excluded": true }));
        }
        doc[OVERRIDES] = Value::Object(overrides);
        let doc = doc.as_object().expect("object").clone();
        let doc = merge::apply_patch(EntityKind::Event, None, &doc).expect("event");
        (doc, was)
    }
}

/// The series after `edit`, or the fields it is refused for.
fn edited(doc: &CanonicalJson, edit: Value) -> Result<Map, Vec<String>> {
    let edit = edit.as_object().expect("object").clone();
    match moved(EntityKind::Event, doc, &edit) {
        Ok(new) => Ok(object(&new).expect("object")),
        Err(MutationError::UnsupportedField { fields }) => Err(fields),
        Err(e) => panic!("{e:?}"),
    }
}

/// The renamed occurrences of `doc`, each with the time it had when it was
/// renamed, and the cancelled ones.
fn exceptions(doc: &Map) -> (BTreeMap<DateTime, DateTime>, BTreeSet<DateTime>) {
    let (mut renamed, mut cancelled) = (BTreeMap::new(), BTreeSet::new());
    for (k, o) in overrides(doc).expect("overrides") {
        match o.get("title").and_then(Value::as_str) {
            Some(was) => {
                renamed.insert(was.parse().expect("a time"), k);
            }
            None => {
                cancelled.insert(k);
            }
        }
    }
    (renamed, cancelled)
}

proptest! {
    /// Another start: where the rule still gives the dates it gave, an
    /// `UNTIL` takes none of them away and lets none in after the last;
    /// else there are as many occurrences as before. Each exception is on
    /// the day it was where the series still has it.
    #[test]
    fn every_exception_stays_with_its_occurrence(c in case()) {
        let (doc, was) = c.series();
        let held = exceptions(&object(&doc).expect("object"));
        let new = match edited(&doc, json!({ "start": c.to.to_string() })) {
            Ok(new) => new,
            Err(fields) => {
                // One that has content and no occurrence, named.
                let start = json!({ "start": c.to.to_string() });
                let bare = was_without(&doc);
                let now = on(&edited(&bare, start).expect("the series alone moves"));
                let lost = held.0.keys().filter(|k| !now.contains(&c.own_day(**k)));
                let lost: Vec<String> = lost.map(|k| pointer(*k)).collect();
                prop_assert!(fields.len() == 1 && lost.contains(&fields[0]), "{fields:?} of {lost:?}");
                return Ok(());
            }
        };
        let now = on(&new);
        if c.end.is_some() {
            let rules = (&object(&doc).expect("object")["recurrenceRules"], &new["recurrenceRules"]);
            let later = c.start.max(c.to).date();
            let dates = |item: &Map| -> Vec<Date> {
                let on = on(&endless(item)).into_iter().map(|t| t.date());
                // Another time of day is another side of where `on` cuts off.
                on.filter(|d| *d > later && d.year() < 2028).collect()
            };
            let stay = dates(&object(&doc).expect("object")) == dates(&new);
            if stay && matches!(c.end, Some((_, Some(_)))) {
                let last = *was.last().expect("the start");
                let end = last.date().max(c.own_day(last).date()).max(c.to.date());
                prop_assert!(now.iter().all(|t| t.date() <= end), "one too many: {rules:?}");
                let there = on(&endless(&new));
                let lost = was.iter().map(|k| c.own_day(*k)).find(|t| there.contains(t) && !now.contains(t));
                let on_date = was.iter().any(|k| lost.is_some_and(|t| t.date() == k.date()));
                prop_assert!(lost.is_none() || !on_date && !c.far(), "{lost:?} is lost: {rules:?}");
            } else {
                prop_assert_eq!(was.len(), now.len(), "{:?}", rules);
            }
        }
        let (renamed, cancelled) = exceptions(&new);
        prop_assert!(renamed.keys().eq(held.0.keys()), "none is lost");
        prop_assert!(renamed.values().is_sorted_by(|a, b| a < b), "in their order");
        for (k, at) in &renamed {
            prop_assert!(now.contains(at), "{k} is at {at}, no occurrence");
            if now.contains(&c.own_day(*k)) {
                prop_assert_eq!(*at, c.own_day(*k));
            }
        }
        prop_assert!(cancelled.len() <= held.1.len());
        for at in &cancelled {
            prop_assert!(now.contains(at), "cancelled {at}, no occurrence");
        }
        for k in &held.1 {
            let own = c.own_day(*k);
            prop_assert!(!now.contains(&own) || cancelled.contains(&own), "{k} is back");
        }
    }

    /// The start and the days of the rule moved alike: each occurrence goes
    /// as far, also onto a day both rules have.
    #[test]
    fn a_series_moved_with_its_days_moves_whole(
        mut c in case().prop_filter("a rule with days", |c| c.rotated.is_some()),
    ) {
        // The client moves an `UNTIL` as well: here a number says the end.
        c.end = c.end.map(|(n, _)| (n, None));
        let rotated = c.rotated.as_ref().expect("filtered");
        let (doc, was) = c.series();
        let old = object(&doc).expect("object");
        let end = c.end.map(|(n, _)| format!(";COUNT={n}")).unwrap_or_default();
        let edit = json!({
            "start": c.to.to_string(), "recurrenceRules": [format!("{rotated}{end}")],
        });
        let alone = edited(&was_without(&doc), edit.clone()).expect("the series alone moves");
        let now: BTreeSet<DateTime> = on(&alone).into_iter().take(12).collect();
        // A week starts on Monday: every other week may break elsewhere.
        prop_assume!(was.iter().take(12).map(|k| c.along(*k)).eq(now.iter().copied()));
        let new = edited(&doc, edit).expect("moves");
        let (held, there) = (exceptions(&old), exceptions(&new));
        for (k, at) in &there.0 {
            prop_assert_eq!(*at, c.along(*k));
        }
        prop_assert!(held.0.keys().eq(there.0.keys()));
        prop_assert_eq!(held.1.iter().map(|k| c.along(*k)).collect::<BTreeSet<_>>(), there.1);
    }

    /// Another end: the exceptions before it stay as they are, the others go
    /// with their occurrences.
    #[test]
    fn a_new_end_takes_the_exceptions_after_it(c in case(), count in 1..12usize) {
        let (doc, was) = c.series();
        let new = edited(&doc, json!({ "recurrenceRules": [format!("{};COUNT={count}", c.rule)] }));
        let new = new.expect("ends");
        let now = on(&new);
        prop_assert_eq!(now.len(), count);
        let (held, there) = (exceptions(&object(&doc).expect("object")), exceptions(&new));
        let left = |k: &&DateTime| now.contains(k);
        prop_assert!(held.0.keys().filter(left).eq(there.0.keys()));
        prop_assert!(there.0.iter().all(|(k, at)| k == at));
        prop_assert!(held.1.iter().filter(left).eq(there.1.iter()));
        prop_assert!(was.iter().zip(&now).all(|(a, b)| a == b));
    }
}

/// `doc` without its exceptions.
fn was_without(doc: &CanonicalJson) -> CanonicalJson {
    let none = Map::from_iter([(OVERRIDES.to_owned(), Value::Null)]);
    merge::apply_patch(EntityKind::Event, Some(doc), &none).expect("event")
}
