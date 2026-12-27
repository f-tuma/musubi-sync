//! Which occurrence of an edited series each occurrence of the old one is,
//! from the rules of both: the pairs the engine rekeys the overrides by
//! ([`SeriesMove::pairs`]).

use std::collections::{BTreeMap, BTreeSet};

use calcard::common::timezone::Tz;
use calcard::icalendar::ICalendar;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use musubi_model::series::{RULES, SeriesMove, anchor, endless, other_days};

use super::{DateTime, ICalendarValue, Map, Value};

/// The most occurrences of one rule that are looked at.
const COUNTED: usize = 20_000;

/// Each occurrence of `old`, at least up to those of `keys`, with the one of
/// `new` it is; one without a partner has `None`. Empty where the rules of
/// either do not say. Where a series ends does not decide which occurrence
/// is which.
pub(super) fn partners(
    keys: &BTreeSet<DateTime>,
    old: &Map,
    new: &Map,
) -> BTreeMap<DateTime, Option<DateTime>> {
    let pairs = || {
        let by = SeriesMove::between(old, new)?;
        let last = keys.iter().flat_map(|k| [Some(*k), by.key(*k)]).flatten();
        let last = last.max()?;
        let (was, now) = (occurrences(old, last)?, occurrences(new, last)?);
        let whole = other_days(old, new)
            .then(|| by.whole(&was, &now, |t| t))
            .flatten();
        let pairs = whole.unwrap_or_else(|| by.pairs(&was, &now));
        Some(was.iter().map(|k| (*k, pairs.get(k).copied())).collect())
    };
    pairs().unwrap_or_default()
}

/// The occurrences the rules of `item` give on its wall clock, up to `last`
/// and the next ones after it. `None` where a rule does not expand.
fn occurrences(item: &Map, last: DateTime) -> Option<BTreeSet<DateTime>> {
    let start = anchor(item)?;
    let rules = |k: &str| -> Vec<String> {
        let v = item.get(k).and_then(Value::as_array);
        let texts = v.into_iter().flatten().filter_map(Value::as_str);
        texts.map(endless).collect()
    };
    let [rules, exrules] = RULES.map(rules);
    if rules.is_empty() {
        return None;
    }
    let yearly = rules.iter().any(|r| r.contains("YEARLY"));
    // A leap day comes back after eight years at most.
    let next = if yearly { 10.years() } else { 400.days() };
    let to = last.max(start).saturating_add(next);
    // The first occurrence is the start, whatever the rule says.
    let mut out = BTreeSet::from([start]);
    for rule in rules {
        out.extend(expanded(&rule, start, to)?);
    }
    for rule in exrules {
        for at in expanded(&rule, start, to)? {
            out.remove(&at);
        }
    }
    Some(out)
}

/// The times `rule`, which has no end, gives from `start` to `to`.
fn expanded(rule: &str, start: DateTime, to: DateTime) -> Option<Vec<DateTime>> {
    let time = |t: DateTime| t.strftime("%Y%m%dT%H%M%S");
    let body = format!(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:{}\r\nRRULE:{rule};UNTIL={}\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
        time(start),
        time(to)
    );
    let cal = ICalendar::parse(&body).ok()?;
    let mut entries = cal.components.iter().flat_map(|c| &c.entries);
    if !entries.any(|e| matches!(e.values[..], [ICalendarValue::RecurrenceRule(_)])) {
        return None;
    }
    let all = cal.expand_dates(Tz::Floating, COUNTED);
    if !all.errors.is_empty() || all.events.len() == COUNTED {
        return None;
    }
    // The clock of a floating time counts as UTC.
    let at = |seconds| Some(TimeZone::UTC.to_datetime(Timestamp::from_second(seconds).ok()?));
    let events = all.events.iter();
    events.map(|e| at(e.start.timestamp())).collect()
}

#[cfg(test)]
mod tests {
    use musubi_model::patch::Map;
    use serde_json::{Value, json};

    use super::*;

    fn item(start: &str, rule: &str) -> Map {
        let v = json!({ "start": start, "recurrenceRules": [rule] });
        v.as_object().cloned().expect("an item")
    }

    fn partner(old: &Map, new: &Map, at: &str) -> Value {
        let at: DateTime = at.parse().expect("a time");
        let all = partners(&BTreeSet::from([at]), old, new);
        json!(all.get(&at))
    }

    #[test]
    fn an_occurrence_has_its_partner_by_the_rules() {
        let old = item("2026-10-05T07:00:00", "FREQ=WEEKLY;COUNT=9;BYDAY=MO,WE");
        let new = item("2026-10-05T07:00:00", "FREQ=WEEKLY;BYDAY=MO,TH");
        for (from, to) in [("26", "26"), ("28", "29")] {
            let (from, to) = [from, to].map(|d| format!("2026-10-{d}T07:00:00")).into();
            assert_eq!(partner(&old, &new, &from), json!(to));
        }
        // No occurrence of the old rule.
        assert_eq!(partner(&old, &new, "2026-10-27T07:00:00"), Value::Null);
        // Nothing is known of a rule that does not expand.
        let bad = item("2026-10-05T07:00:00", "FREQ=OFTEN");
        let at = "2026-10-05T07:00:00".parse().expect("a time");
        assert!(partners(&BTreeSet::from([at]), &old, &bad).is_empty());
    }
}
