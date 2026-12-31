//! A series that moves as a whole: where the occurrences its
//! `recurrenceOverrides` are keyed by end up. The engine pairs the
//! occurrences of the rule before and after an edit and rekeys the overrides
//! by it; the iCalendar codec, which has no expansion, finds the same pairs
//! among the keys alone, so both name the same occurrence.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Span, ToSpan, Unit};
use serde_json::Value;

use crate::patch::Map;

/// The member the occurrences of `item` are keyed by: `start`, for a task
/// without one its `due`; `None` for an item without times.
pub fn anchor(item: &Map) -> Option<DateTime> {
    ["start", "due"]
        .iter()
        .find_map(|k| item.get(*k).and_then(Value::as_str))?
        .parse()
        .ok()
}

/// The members with the rules of a series.
pub const RULES: [&str; 2] = ["recurrenceRules", "excludedRecurrenceRules"];

/// How the occurrences of an item are given. The engine and the codecs ask
/// this one question wherever an item is told from a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occurrences {
    /// One occurrence: no rules and no `recurrenceOverrides`.
    One,
    /// A series: its occurrences follow from its `start` by its rules, and
    /// `recurrenceOverrides` is keyed by them. A move of `start` moves them.
    Series,
    /// Some occurrences of a series whose rules are not there (an invitation
    /// to some of them): the item is the one of its `recurrenceId`, and
    /// `recurrenceOverrides` holds the others under their own ids. Nothing
    /// follows from its `start`.
    Some,
}

/// How the occurrences of `item` are given. One occurrence of a series alone
/// (a `recurrenceId`, no rules, no overrides) is [`Occurrences::One`].
pub fn occurrences(item: &Map) -> Occurrences {
    let full = |k: &str| match item.get(k) {
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => false,
    };
    let own = item.get("recurrenceId").is_some_and(|v| !v.is_null());
    occurrences_of(
        own,
        RULES.iter().any(|k| full(k)),
        full("recurrenceOverrides"),
    )
}

/// [`occurrences`] of an item that has a `recurrenceId` (`own`), rules and
/// overrides, for one that is not a document.
pub fn occurrences_of(own: bool, rules: bool, overrides: bool) -> Occurrences {
    match (own, rules, overrides) {
        (_, false, false) => Occurrences::One,
        (true, false, true) => Occurrences::Some,
        _ => Occurrences::Series,
    }
}

/// The iCalendar date `value` (of a `RECURRENCE-ID`, `EXDATE` or `RDATE`) may
/// be one of the occurrences `at`, which are in the zone of their series: two
/// zones are less than two days apart. What is no date may be any.
pub fn near(value: &str, at: &BTreeSet<DateTime>) -> bool {
    if at.is_empty() {
        return false;
    }
    let day = value.trim_ascii_start().get(..8);
    let Some(day) = day.and_then(|d| Date::strptime("%Y%m%d", d).ok()) else {
        return true;
    };
    let from = day.saturating_sub(2.days()).to_datetime(Time::MIN);
    let to = day.saturating_add(2.days()).to_datetime(Time::MAX);
    at.range(from..=to).next().is_some()
}

/// Those of the comma-separated `values` of an `EXDATE` or `RDATE` that are
/// [`near`] one of `at`; `None` if none is.
pub fn dates_near(values: &str, at: &BTreeSet<DateTime>) -> Option<String> {
    let kept: Vec<&str> = values.split(',').filter(|v| near(v, at)).collect();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// `rule` without the parts that say where it ends (`UNTIL`, `COUNT`).
pub fn endless(rule: &str) -> String {
    let ends = |p: &str| {
        let name = p.split('=').next().unwrap_or_default();
        ["UNTIL", "COUNT"]
            .iter()
            .any(|e| name.eq_ignore_ascii_case(e))
    };
    let parts = rule.split(';').filter(|p| !ends(p));
    parts.collect::<Vec<_>>().join(";")
}

/// The rules of `old` and `new` differ in more than where they end.
pub fn other_days(old: &Map, new: &Map) -> bool {
    let days = |item: &Map| {
        RULES.map(|k| {
            let rules = item.get(k).and_then(Value::as_array).into_iter().flatten();
            let texts = rules.filter_map(Value::as_str);
            texts.map(endless).collect::<Vec<_>>()
        })
    };
    days(old) != days(new)
}

/// How the occurrences of a series move between two states of it.
#[derive(Debug, Clone, Copy)]
pub struct SeriesMove {
    by: Span,
    /// The change of the time of day alone.
    time: Span,
    date: bool,
}

type Pairs = Vec<(usize, usize)>;

impl SeriesMove {
    /// The move from `old` to `new`; `None` when either has no time to
    /// repeat from.
    pub fn between(old: &Map, new: &Map) -> Option<Self> {
        let (from, to) = (anchor(old)?, anchor(new)?);
        let far = to.duration_since(from).abs() >= SignedDuration::from_hours(12);
        // Two hours over midnight is a move of the time, not of the day.
        let time = match far && from.date() != to.date() {
            true => from.until((Unit::Day, from.date().to_datetime(to.time()))),
            false => from.until((Unit::Day, to)),
        };
        Some(Self {
            by: from.until((Unit::Day, to)).ok()?,
            time: time.ok()?,
            date: new.get("showWithoutTime") == Some(&Value::Bool(true)),
        })
    }

    /// The occurrence at `at` after the move: as far from it on the calendar
    /// and the wall clock as the first occurrence moved, its day alone in an
    /// all-day series. `None` when out of range.
    pub fn key(&self, at: DateTime) -> Option<DateTime> {
        self.on(at, self.by)
    }

    /// The occurrence at `at` on its own day, at the new time of day.
    pub fn same_day(&self, at: DateTime) -> Option<DateTime> {
        self.on(at, self.time)
    }

    fn on(&self, at: DateTime, by: Span) -> Option<DateTime> {
        let to = at.checked_add(by).ok()?;
        Some(match self.date {
            true => to.date().to_datetime(Time::midnight()),
            false => to,
        })
    }

    /// The occurrence of `new` each occurrence of `old` is after the move.
    ///
    /// An occurrence the edited series still has stays itself, first at its
    /// very time, then on its day at the new time of day. The others, between
    /// those that stay, go as far as the series moved, or else to the nearest
    /// one there where the two rules run side by side: the occurrences next
    /// to a pair, where both sides have one, are a pair too. No two pairs
    /// cross. An occurrence without such a partner is not in the result.
    pub fn pairs(
        &self,
        old: &BTreeSet<DateTime>,
        new: &BTreeSet<DateTime>,
    ) -> BTreeMap<DateTime, DateTime> {
        let old: Vec<DateTime> = old.iter().copied().collect();
        let new: Vec<DateTime> = new.iter().copied().collect();
        let mut out = BTreeMap::new();
        self.pair(&old, &new, 0, &mut out);
        out
    }

    /// Each occurrence of `old` with the one as far from it as the series
    /// moved, if those are all of `new`; both are known up to some moment.
    /// `civil` is a time as the clock of `new` shows it.
    pub fn whole(
        &self,
        old: &BTreeSet<DateTime>,
        new: &BTreeSet<DateTime>,
        civil: impl Fn(DateTime) -> DateTime,
    ) -> Option<BTreeMap<DateTime, DateTime>> {
        let there = |k: &DateTime| Some((*k, civil(self.key(*k)?)));
        let pairs: BTreeMap<_, _> = old.iter().map(there).collect::<Option<_>>()?;
        // Past the last of either is unknown.
        let last = *new.last()?.min(pairs.values().max()?);
        let all: BTreeSet<_> = pairs.values().filter(|t| **t <= last).collect();
        let on: BTreeSet<_> = new.iter().filter(|t| **t <= last).collect();
        (all == on).then_some(pairs)
    }

    /// The pairs of `step` and, between them, those of the next steps.
    fn pair(
        &self,
        old: &[DateTime],
        new: &[DateTime],
        step: u8,
        out: &mut BTreeMap<DateTime, DateTime>,
    ) {
        if old.is_empty() || new.is_empty() {
            return;
        }
        let pairs = match step {
            0 => exact(old, new, Some),
            1 => exact(old, new, |t| self.same_day(t)),
            2 => exact(old, new, |t| self.key(t)),
            3 => self.side_by_side(old, new),
            _ => return,
        };
        let (mut i, mut j) = (0, 0);
        for (a, b) in pairs {
            self.pair(&old[i..a], &new[j..b], step + 1, out);
            out.insert(old[a], new[b]);
            (i, j) = (a + 1, b + 1);
        }
        self.pair(&old[i..], &new[j..], step + 1, out);
    }

    /// The pairs that are nearest to each other after the move and have
    /// pairs, or nothing on one side, next to them.
    fn side_by_side(&self, old: &[DateTime], new: &[DateTime]) -> Pairs {
        let at: Vec<DateTime> = old.iter().map_while(|t| self.key(*t)).collect();
        let to = |i: usize| nearest(new, at[i]);
        let mutual = |i: usize| Some(to(i)).filter(|j| nearest(&at, new[*j]) == i);
        let all = (0..at.len()).filter_map(|i| Some((i, mutual(i)?)));
        let beside = |&(i, j): &(usize, usize)| {
            let before = i == 0 || j == 0 || mutual(i - 1) == Some(j - 1);
            let last = i + 1 == at.len() || j + 1 == new.len();
            before && (last || mutual(i + 1) == Some(j + 1))
        };
        all.filter(beside).collect()
    }

    /// For each of the `new` keys of the exceptions of a series the one of
    /// `old` it was, where the rest of the series is not at hand: the pairs
    /// [`SeriesMove::pairs`] makes of whole series are among the nearest.
    /// `partner` is the one a pair of the rules says, where they are known.
    /// `same` says whether the exception at the first time has the content
    /// of the one at the second: one step that leads every exception to such
    /// a one, or to all there are, tells them all; else such a pair goes
    /// first, and where only the distance tells there is no other.
    pub fn of_exceptions(
        &self,
        old: &BTreeSet<DateTime>,
        new: &BTreeSet<DateTime>,
        partner: impl Fn(DateTime) -> Option<DateTime>,
        same: impl Fn(DateTime, DateTime) -> bool,
    ) -> BTreeMap<DateTime, DateTime> {
        let mut out: BTreeMap<DateTime, DateTime> = BTreeMap::new();
        let mut free = new.clone();
        let steps: [&dyn Fn(DateTime) -> Option<DateTime>; 4] =
            [&partner, &Some, &|t| self.same_day(t), &|t| self.key(t)];
        for alike in [true, false] {
            for to in steps {
                let there = |k: &DateTime| {
                    to(*k).filter(|at| new.contains(at) && (!alike || same(*k, *at)))
                };
                let all = old.iter().map(|k| Some((*k, there(k)?)));
                if let Some(all) = all.collect::<Option<BTreeMap<_, _>>>()
                    && (alike || all.values().copied().collect::<BTreeSet<_>>() == *new)
                {
                    return all;
                }
            }
        }
        for (alike, to) in [true, false].iter().flat_map(|a| steps.map(|s| (*a, s))) {
            for k in old.iter() {
                if !out.contains_key(k)
                    && let Some(at) = to(*k).filter(|at| !alike || same(*k, *at))
                    && free.remove(&at)
                {
                    out.insert(*k, at);
                }
            }
        }
        while let Some((k, at)) = old
            .iter()
            .filter(|k| !out.contains_key(k))
            .filter_map(|k| Some((*k, self.key(*k)?)))
            .flat_map(|(k, to)| free.iter().map(move |at| (k, to, *at)))
            .filter(|(k, _, at)| same(*k, *at))
            .min_by_key(|(_, to, at)| at.duration_since(*to).abs())
            .map(|(k, _, at)| (k, at))
        {
            free.remove(&at);
            out.insert(k, at);
        }
        out
    }
}

/// The places in `old` and in `new` of the times `to` leads from one to the
/// other; both sorted, and so are the pairs, on both sides.
fn exact(old: &[DateTime], new: &[DateTime], to: impl Fn(DateTime) -> Option<DateTime>) -> Pairs {
    let mut out = Pairs::new();
    for (i, t) in old.iter().enumerate() {
        if let Some(j) = to(*t).and_then(|t| new.binary_search(&t).ok())
            && out.last().is_none_or(|l| l.1 < j)
        {
            out.push((i, j));
        }
    }
    out
}

/// The place of the time in `sorted`, which is not empty, nearest to `at`.
fn nearest(sorted: &[DateTime], at: DateTime) -> usize {
    let after = sorted.partition_point(|t| *t < at);
    let far = |i: usize| sorted[i].duration_since(at).abs();
    match after {
        0 => 0,
        i if i == sorted.len() || far(i - 1) <= far(i) => i - 1,
        i => i,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Rules make a series; a recurrence id without them some occurrences,
    /// once there are others; empty rules and overrides are none.
    #[test]
    fn the_occurrences_of_an_item_are_told_by_one_rule() {
        let of = |v: Value| occurrences(v.as_object().expect("object"));
        let rid = "2026-12-03T15:00:00";
        let one = json!({"2026-12-10T15:00:00": {"excluded": true}});
        assert_eq!(of(json!({})), Occurrences::One);
        assert_eq!(of(json!({"recurrenceId": rid})), Occurrences::One);
        let empty = json!({"recurrenceRules": [], "recurrenceOverrides": {}});
        assert_eq!(of(empty), Occurrences::One);
        let some = json!({"recurrenceId": rid, "recurrenceOverrides": one});
        assert_eq!(of(some), Occurrences::Some);
        let ruled = json!({"recurrenceId": rid, "recurrenceRules": ["FREQ=DAILY"]});
        assert_eq!(of(ruled), Occurrences::Series);
        let exrule = json!({"excludedRecurrenceRules": ["FREQ=DAILY"]});
        assert_eq!(of(exrule), Occurrences::Series);
        assert_eq!(of(json!({"recurrenceOverrides": one})), Occurrences::Series);
    }

    fn moved(old: Value, new: Value, at: &str) -> String {
        let map = |v: Value| v.as_object().cloned().expect("object");
        SeriesMove::between(&map(old), &map(new))
            .and_then(|m| m.key(at.parse().expect("time")))
            .expect("in range")
            .to_string()
    }

    #[test]
    fn occurrences_move_by_wall_time() {
        let at = |s: &str| json!({ "start": s });
        // Across the DST change of 25 Oct 2026 an hour stays an hour on the clock.
        assert_eq!(
            moved(
                at("2026-10-19T09:00:00"),
                at("2026-10-20T10:30:00"),
                "2026-10-26T09:00:00"
            ),
            "2026-10-27T10:30:00"
        );
        assert_eq!(
            moved(
                json!({ "due": "2026-11-02T18:00:00" }),
                json!({ "due": "2026-11-01T17:00:00" }),
                "2026-11-09T18:00:00"
            ),
            "2026-11-08T17:00:00"
        );
        // An extra date at another hour is its day in an all-day series.
        assert_eq!(
            moved(
                at("2026-11-02T09:00:00"),
                json!({ "start": "2026-11-02T00:00:00", "showWithoutTime": true }),
                "2026-11-05T15:00:00"
            ),
            "2026-11-05T00:00:00"
        );
    }

    fn times(days: &[&str]) -> BTreeSet<DateTime> {
        let at = days.iter().map(|d| format!("2026-{d}:00:00"));
        at.map(|t| t.parse().expect("time")).collect()
    }

    fn pairs(from: &str, to: &str, old: &[&str], new: &[&str]) -> Vec<(String, String)> {
        let start = |s: &str| {
            let at = json!({ "start": format!("2026-{s}:00:00") });
            at.as_object().cloned().expect("object")
        };
        let by = SeriesMove::between(&start(from), &start(to)).expect("times");
        let hour = |t: DateTime| t.strftime("%m-%dT%H").to_string();
        let all = by.pairs(&times(old), &times(new));
        all.into_iter().map(|(k, v)| (hour(k), hour(v))).collect()
    }

    fn told(p: &[(&str, &str)]) -> Vec<(String, String)> {
        let own = |(a, b): &(&str, &str)| ((*a).to_owned(), (*b).to_owned());
        p.iter().map(own).collect()
    }

    #[test]
    fn an_occurrence_that_is_still_there_stays() {
        // Weekdays from a Thursday, from the Friday on.
        assert_eq!(
            pairs(
                "10-01T09",
                "10-02T09",
                &["10-01T09", "10-02T09", "10-05T09"],
                &["10-02T09", "10-05T09", "10-06T09"],
            ),
            told(&[("10-02T09", "10-02T09"), ("10-05T09", "10-05T09")])
        );
        // The first of the edited series takes the place of the first.
        assert_eq!(
            pairs(
                "10-05T09",
                "10-06T10",
                &["10-05T09", "10-12T09"],
                &["10-06T10", "10-12T10"],
            ),
            told(&[("10-05T09", "10-06T10"), ("10-12T09", "10-12T10")])
        );
    }

    #[test]
    fn a_short_move_over_midnight_is_no_move_of_the_day() {
        let old = ["10-05T23", "10-06T23", "10-07T23"];
        let new = ["10-06T01", "10-07T01", "10-08T01"];
        let all: Vec<_> = old.into_iter().zip(new).collect();
        assert_eq!(pairs("10-05T23", "10-06T01", &old, &new), told(&all));
    }

    #[test]
    fn the_nearest_is_a_partner_only_side_by_side() {
        // The first Monday of a month and the first Tuesday.
        let old = ["10-05T09", "11-02T09", "12-07T09"];
        let new = ["10-06T09", "11-03T09", "12-01T09"];
        let all: Vec<_> = old.into_iter().zip(new).collect();
        assert_eq!(pairs("10-05T09", "10-06T09", &old, &new), told(&all));
        // Every Monday and the 15th of each month.
        assert_eq!(
            pairs(
                "10-05T09",
                "10-05T09",
                &["10-05T09", "10-12T09", "10-19T09", "10-26T09"],
                &["10-05T09", "10-15T09", "11-15T09"],
            ),
            told(&[("10-05T09", "10-05T09")])
        );
    }
}
