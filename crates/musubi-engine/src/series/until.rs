//! The end of a rule moves with its series: a series has as many
//! occurrences after a move as before it.
//!
//! `COUNT` holds that by itself. An `UNTIL` is a moment: of a daily 9:00
//! until the last 9:00, a move to 10:00 would lose the last occurrence.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, Unit};
use musubi_model::MutationError;
use musubi_model::event::PatchObject;
use musubi_model::patch::Map;
use musubi_model::series::{SeriesMove, anchor};
use musubi_recurrence::{Series, expand};
use serde_json::Value;

use super::{unsupported, zone};

/// The members with rules.
pub(crate) const RULES: [&str; 2] = ["recurrenceRules", "excludedRecurrenceRules"];

/// `item` has a rule that ends at a moment.
pub(crate) fn bounded(item: &Map) -> bool {
    let rules = RULES.iter().filter_map(|k| item.get(*k)?.as_array());
    let mut texts = rules.flatten().filter_map(Value::as_str);
    texts.any(|r| until(r).is_some())
}

/// The members with rules that `new`, the series `old` after an edit of its
/// times, needs changed to keep its number of occurrences. A member the edit
/// itself changed is the client's. Refused with the member where the number
/// cannot be kept or told.
pub(super) fn moved(old: &Map, new: &Map) -> Result<PatchObject, MutationError> {
    let mut out = PatchObject::new();
    let still = |k: &&&str| old.get(**k) == new.get(**k);
    let times = ["start", "due", "timeZone", "showWithoutTime"];
    if times.iter().all(|k| still(&k)) {
        return Ok(out);
    }
    for member in RULES.iter().filter(still) {
        let Some(Value::Array(rules)) = old.get(*member) else {
            continue;
        };
        let mut to = rules.clone();
        for rule in &mut to {
            let Some((text, end)) = rule.as_str().and_then(|r| Some((r, until(r)?))) else {
                continue;
            };
            let end = moved_end(text, end, old, new)
                .ok_or_else(|| unsupported(vec![(*member).to_owned()]))?;
            *rule = Value::String(with_end(text, &format!("UNTIL={end}")));
        }
        if to != *rules {
            out.insert((*member).to_owned(), Value::Array(to));
        }
    }
    Ok(out)
}

/// `rule` does not go on for ever.
pub(super) fn ends(rule: &str) -> bool {
    let mut parts = rule.split(';').filter_map(|p| p.split_once('='));
    until(rule).is_some() || parts.any(|p| p.0.eq_ignore_ascii_case("COUNT"))
}

/// The rules of `old` and `new` differ in more than where they end.
pub(super) fn other_days(old: &Map, new: &Map) -> bool {
    let days = |item: &Map| {
        RULES.map(|k| {
            let rules = item.get(k).and_then(Value::as_array).into_iter().flatten();
            let endless = |r: &str| -> Vec<String> {
                let parts = r.split(';').filter(|p| !ends(p));
                parts.map(str::to_owned).collect()
            };
            let texts = rules.filter_map(Value::as_str);
            texts.map(endless).collect::<Vec<_>>()
        })
    };
    days(old) != days(new)
}

/// The value of the `UNTIL` of `rule`.
fn until(rule: &str) -> Option<&str> {
    let mut parts = rule.split(';').filter_map(|p| p.split_once('='));
    parts
        .find(|p| p.0.eq_ignore_ascii_case("UNTIL"))
        .map(|p| p.1)
}

/// `rule` with `end` in the place of its `UNTIL`.
fn with_end(rule: &str, end: &str) -> String {
    let parts = rule.split(';').map(|p| match until(p) {
        Some(_) => end,
        None => p,
    });
    parts.collect::<Vec<_>>().join(";")
}

/// The `UNTIL` value that gives `rule` as many occurrences in `new` as `end`
/// gives it in `old`: `end` itself where it still does, else `end` moved as
/// far as the series, else the last occurrence there is to be. The last is
/// for a rule whose days do not move with the series (`BYDAY`), and for an
/// end next to a clock change.
fn moved_end(rule: &str, end: &str, old: &Map, new: &Map) -> Option<String> {
    let (from, to) = (Repeats::of(old)?, Repeats::of(new)?);
    let shift = SeriesMove::between(old, new)?;
    let count = from.occurrences(rule)?.len();
    let last = *to
        .occurrences(&with_end(rule, &format!("COUNT={count}")))?
        .last()?;
    let day = Date::strptime("%Y%m%d", end).ok();
    // A date ends a series with times too, at the end of that day.
    let on_day = day.filter(|_| !from.all_day && !to.all_day);
    let same_form = from.all_day == to.all_day && from.zone.is_some() == to.zone.is_some();
    let candidates = [
        same_form.then(|| end.to_owned()),
        on_day.and_then(|d| {
            let days = from.start.date().until((Unit::Day, to.start.date())).ok()?;
            Some(d.checked_add(days).ok()?.strftime("%Y%m%d").to_string())
        }),
        from.moment(end).and_then(|t| to.end(shift.key(t)?)),
        to.end(to.civil(last)),
    ];
    candidates.into_iter().flatten().find(|end| {
        let rule = with_end(rule, &format!("UNTIL={end}"));
        to.occurrences(&rule).is_some_and(|o| o.len() == count)
    })
}

/// What the occurrences of a series are counted from.
struct Repeats {
    start: DateTime,
    zone: Option<TimeZone>,
    all_day: bool,
}

impl Repeats {
    /// `None` without a time, or in a zone that is not known.
    fn of(item: &Map) -> Option<Self> {
        Some(Self {
            start: anchor(item)?,
            zone: zone(item)?,
            all_day: item.get("showWithoutTime") == Some(&Value::Bool(true)),
        })
    }

    /// The occurrences `rule`, which ends, gives; `None` where it does not
    /// expand.
    fn occurrences(&self, rule: &str) -> Option<Vec<Timestamp>> {
        let series = Series {
            start: self.start,
            zone: self.zone.clone(),
            duration: Span::new(),
            rules: vec![rule.to_owned()],
            exrules: Vec::new(),
            rdates: Vec::new(),
            exdates: Vec::new(),
            overrides: Vec::new(),
        };
        match expand(&series, Timestamp::MIN..Timestamp::MAX, usize::MAX) {
            Ok(all) => Some(all.into_iter().map(|i| i.recurrence_id).collect()),
            Err(e) => {
                tracing::warn!(error = %e, "a rule with an end does not expand; the move of its series is refused");
                None
            }
        }
    }

    /// The wall time of an occurrence or a moment.
    fn civil(&self, at: Timestamp) -> DateTime {
        let zone = self.zone.clone().unwrap_or(TimeZone::UTC);
        at.to_zoned(zone).datetime()
    }

    /// The last wall time the `UNTIL` value `end` lets in.
    fn moment(&self, end: &str) -> Option<DateTime> {
        if let Ok(day) = Date::strptime("%Y%m%d", end) {
            let time = match self.all_day {
                true => Time::midnight(),
                false => Time::constant(23, 59, 59, 0),
            };
            return Some(day.to_datetime(time));
        }
        let text = end.strip_suffix('Z');
        let at = DateTime::strptime("%Y%m%dT%H%M%S", text.unwrap_or(end)).ok()?;
        match (text, &self.zone) {
            (Some(_), Some(_)) => Some(self.civil(at.to_zoned(TimeZone::UTC).ok()?.timestamp())),
            _ => Some(at),
        }
    }

    /// The `UNTIL` value of the wall time `at`: a date in an all-day series,
    /// UTC in a series with a zone, the wall time in a floating one.
    fn end(&self, at: DateTime) -> Option<String> {
        if self.all_day {
            return Some(at.strftime("%Y%m%d").to_string());
        }
        Some(match &self.zone {
            Some(zone) => {
                let at = at.to_zoned(zone.clone()).ok()?.timestamp();
                at.strftime("%Y%m%dT%H%M%SZ").to_string()
            }
            None => at.strftime("%Y%m%dT%H%M%S").to_string(),
        })
    }
}

#[cfg(test)]
mod tests;
