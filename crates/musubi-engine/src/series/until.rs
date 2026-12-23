//! The end of a rule follows the dates of its series when that moves.
//!
//! Where the occurrences stay on their dates (Mondays that start a week
//! later) the last date stays: the series is shorter, and none is added
//! after its end. Where they go to other dates, the end goes with them and
//! none is lost. A `COUNT` is the client's number either way. An `UNTIL` is
//! a moment: of a daily 9:00 until the last 9:00, a move to 10:00 takes the
//! end to 10:00 of the same day.
//!
//! No series is expanded to its end, which may be thousands of years away:
//! how it moves shows in its first occurrences.

use std::collections::BTreeSet;

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ToSpan};
use musubi_model::MutationError;
use musubi_model::event::PatchObject;
use musubi_model::patch::Map;
use musubi_model::series::{SeriesMove, anchor};
use musubi_recurrence::{RecurrenceError, Series, expand, recurrence_id};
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
/// times, needs changed for its end to follow. A member the edit itself
/// changed is the client's. Refused with the member where the end is no time
/// or the rule does not expand.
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

/// So many occurrences tell how a series repeats.
const SAMPLE: usize = 24;

/// The most occurrences that are counted to find the end of a series that
/// moves unevenly.
const COUNTED: usize = 1000;

/// The `UNTIL` value of `rule` in `new` that `end` is in `old`; `end` itself
/// where it ends the series at the same occurrence, and where the end is too
/// far for a calendar or a count to reach. `None` when `end` is no time or
/// the rule does not expand.
fn moved_end(rule: &str, end: &str, old: &Map, new: &Map) -> Option<String> {
    let at = written(end)?;
    let (from, to) = (Repeats::of(old)?, Repeats::of(new)?);
    let shift = SeriesMove::between(old, new)?;
    let same_form = from.all_day == to.all_day && from.zone.is_some() == to.zone.is_some();
    let kept = same_form.then_some(end.to_owned());
    let goes = Goes::of(rule, &from, &to, shift)?;
    let ends = match several_a_day(rule) {
        true => moment_after(rule, end, &from, &to, shift, goes, kept.clone()),
        false => day_after(rule, end, &from, &to, shift, goes, kept.clone()),
    };
    Some(ends.or(kept).unwrap_or_else(|| to.text(at)))
}

/// How the occurrences of a rule go when its series moves.
#[derive(Clone, Copy, PartialEq)]
enum Goes {
    /// Each stays on its date, or at its moment where a day has several.
    Stay,
    /// As the time of day does, which is over midnight.
    Time,
    /// Each goes as far as the start.
    Along,
    Unevenly,
}

impl Goes {
    /// `None` when `rule` does not expand.
    fn of(rule: &str, from: &Repeats, to: &Repeats, shift: SeriesMove) -> Option<Self> {
        let (was, now) = samples(&endless(rule), from, to)?;
        let several = several_a_day(rule);
        let place = |t: DateTime| match several {
            true => t,
            false => t.date().to_datetime(Time::midnight()),
        };
        // The first occurrence is the start, whatever the rule says.
        let after = |start: DateTime, on: Vec<DateTime>| -> BTreeSet<DateTime> {
            let on = on.into_iter().map(place);
            on.filter(|t| *t > place(start)).collect()
        };
        let mapped = |by: &dyn Fn(DateTime) -> Option<DateTime>| -> Vec<DateTime> {
            was.iter().filter_map(|t| by(*t)).collect()
        };
        let later = from.start.max(to.start);
        let there = after(later, now.clone());
        let by_time = after(later, mapped(&|t| shift.same_day(t)));
        let alike = by_time.intersection(&there).count() * 2 > there.len();
        Some(if together(after(later, was.clone()), there) {
            match alike && !several {
                true => Self::Time,
                false => Self::Stay,
            }
        } else if together(
            after(to.start, mapped(&|t| shift.key(t))),
            after(to.start, now),
        ) {
            Self::Along
        } else {
            Self::Unevenly
        })
    }
}

/// `a` and `b` are the same up to where the shorter one is cut off.
fn together(mut a: BTreeSet<DateTime>, mut b: BTreeSet<DateTime>) -> bool {
    let Some(last) = a.last().min(b.last()).copied() else {
        return a.is_empty() && b.is_empty();
    };
    a.retain(|t| *t <= last);
    b.retain(|t| *t <= last);
    a == b
}

/// The first occurrences of `rule`, which has no end, in both series: enough
/// of them after the later start, or all of a hundred years.
fn samples(rule: &str, from: &Repeats, to: &Repeats) -> Option<(Vec<DateTime>, Vec<DateTime>)> {
    let later = from.start.max(to.start);
    let mut out = None;
    let spans = [1.day(), 30.days(), 400.days(), 10.years(), 100.years()];
    for span in spans {
        let until = later.saturating_add(span);
        let (was, now) = match (from.before(rule, until), to.before(rule, until)) {
            (Ok(was), Ok(now)) => (was, now),
            // Rare occurrences of a rule by the minute: those found will do.
            (Err(RecurrenceError::TooExpensive), _) | (_, Err(RecurrenceError::TooExpensive))
                if out.is_some() =>
            {
                break;
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "a rule with an end does not expand; the move of its series is refused");
                return None;
            }
        };
        let rest = |on: &[DateTime]| on.iter().filter(|t| **t > later).count();
        let enough = rest(&was).min(rest(&now)) >= SAMPLE;
        out = Some((was, now));
        if enough {
            break;
        }
    }
    out
}

/// The end of a rule with one occurrence a day at most: the date of the last
/// one it lets in decides.
fn day_after(
    rule: &str,
    end: &str,
    from: &Repeats,
    to: &Repeats,
    shift: SeriesMove,
    goes: Goes,
    kept: Option<String>,
) -> Option<String> {
    let last = from.last_day(end)?;
    let at = last.to_datetime(from.start.time());
    let day = match goes {
        Goes::Stay => last,
        Goes::Time => shift.same_day(at)?.date(),
        Goes::Along => shift.key(at)?.date(),
        Goes::Unevenly => counted(rule, end, from, to)?.date(),
    };
    // A date ends a series with times too, at the end of that day.
    let on_day = is_date(end) && !from.all_day && !to.all_day;
    let moment = from.moment(end).filter(|_| !is_date(end));
    let moment = moment.map(|t| from.civil(t)).and_then(|t| match goes {
        Goes::Along => shift.key(t),
        _ => shift.same_day(t),
    });
    let candidates = [
        kept,
        on_day.then(|| day.strftime("%Y%m%d").to_string()),
        moment.and_then(|t| to.end(t)),
        to.end(day.to_datetime(to.start.time())),
    ];
    let mut candidates = candidates.into_iter().flatten();
    candidates.find(|end| to.last_day(end) == Some(day))
}

/// The end of a rule with several occurrences a day.
fn moment_after(
    rule: &str,
    end: &str,
    from: &Repeats,
    to: &Repeats,
    shift: SeriesMove,
    goes: Goes,
    kept: Option<String>,
) -> Option<String> {
    let at = from.civil(from.moment(end)?);
    let there = match goes {
        Goes::Stay | Goes::Time => at,
        Goes::Along => shift.key(at)?,
        Goes::Unevenly => counted(rule, end, from, to)?,
    };
    if let Some(end) = kept.filter(|end| to.moment(end).map(|t| to.civil(t)) == Some(there)) {
        return Some(end);
    }
    let whole = is_date(end) && !to.all_day && there.time() == END_OF_DAY;
    match whole {
        true => Some(there.strftime("%Y%m%d").to_string()),
        false => to.end(there),
    }
}

/// The occurrence `rule` ends with in `to` to have as many as in `from`;
/// `None` for more than [`COUNTED`].
fn counted(rule: &str, end: &str, from: &Repeats, to: &Repeats) -> Option<DateTime> {
    let first = |of: &Repeats, n: usize| {
        let rule = with_end(rule, &format!("COUNT={n}"));
        of.before(&rule, DateTime::MAX).ok()
    };
    let until = from.moment(end)?;
    let all = first(from, COUNTED + 1)?;
    let within = |t: &&DateTime| recurrence_id(**t, from.zone.as_ref()).is_ok_and(|t| t <= until);
    let count = all.iter().filter(within).count();
    if count > COUNTED {
        return None;
    }
    // The start is an occurrence also of a rule that ends before it.
    first(to, count.max(1))?.last().copied()
}

/// `rule` can give a day occurrences at several times.
fn several_a_day(rule: &str) -> bool {
    let parts = [
        "HOURLY", "MINUTELY", "SECONDLY", "BYHOUR", "BYMINUTE", "BYSECOND",
    ];
    let rule = rule.to_ascii_uppercase();
    parts.iter().any(|p| rule.contains(p))
}

/// `rule` without its `UNTIL`.
fn endless(rule: &str) -> String {
    let parts = rule.split(';').filter(|p| until(p).is_none());
    parts.collect::<Vec<_>>().join(";")
}

const END_OF_DAY: Time = Time::constant(23, 59, 59, 0);

fn is_date(end: &str) -> bool {
    Date::strptime("%Y%m%d", end).is_ok()
}

/// The time the `UNTIL` value `end` shows, a date at its end.
fn written(end: &str) -> Option<DateTime> {
    if let Ok(day) = Date::strptime("%Y%m%d", end) {
        return Some(day.to_datetime(END_OF_DAY));
    }
    DateTime::strptime("%Y%m%dT%H%M%S", end.strip_suffix('Z').unwrap_or(end)).ok()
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

    /// The wall times of the occurrences of `rule` before `until`.
    fn before(&self, rule: &str, until: DateTime) -> Result<Vec<DateTime>, RecurrenceError> {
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
        let until = recurrence_id(until, self.zone.as_ref()).unwrap_or(Timestamp::MAX);
        let all = expand(&series, Timestamp::MIN..until, usize::MAX)?;
        Ok(all.iter().map(|i| self.civil(i.recurrence_id)).collect())
    }

    /// The wall time of an occurrence or a moment.
    fn civil(&self, at: Timestamp) -> DateTime {
        let zone = self.zone.clone().unwrap_or(TimeZone::UTC);
        at.to_zoned(zone).datetime()
    }

    /// The last moment the `UNTIL` value `end` lets in, as occurrences are
    /// keyed; `None` for one no calendar reaches.
    fn moment(&self, end: &str) -> Option<Timestamp> {
        let utc = end.ends_with('Z') && self.zone.is_some();
        let zone = self.zone.as_ref().filter(|_| !utc);
        recurrence_id(written(end)?, zone).ok()
    }

    /// The last date the `UNTIL` value `end` lets an occurrence at the time
    /// of day of the series be on.
    fn last_day(&self, end: &str) -> Option<Date> {
        let until = self.moment(end)?;
        let day = self.civil(until).date();
        let at = day.to_datetime(self.start.time());
        match recurrence_id(at, self.zone.as_ref()).ok()? <= until {
            true => Some(day),
            false => day.yesterday().ok(),
        }
    }

    /// The `UNTIL` value of the wall time `at`.
    fn end(&self, at: DateTime) -> Option<String> {
        let at = match &self.zone {
            Some(zone) if !self.all_day => {
                let at = at.to_zoned(zone.clone()).ok()?.timestamp();
                at.to_zoned(TimeZone::UTC).datetime()
            }
            _ => at,
        };
        Some(self.text(at))
    }

    /// `at` in the form of an `UNTIL` of the series: a date in an all-day
    /// one, UTC in one with a zone, the wall time in a floating one.
    fn text(&self, at: DateTime) -> String {
        let form = match (self.all_day, &self.zone) {
            (true, _) => "%Y%m%d",
            (false, Some(_)) => "%Y%m%dT%H%M%SZ",
            (false, None) => "%Y%m%dT%H%M%S",
        };
        at.strftime(form).to_string()
    }
}

#[cfg(test)]
mod tests;
