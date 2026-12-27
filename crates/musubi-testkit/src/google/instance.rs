//! The occurrences Google shows for a series. The testkit does not expand
//! recurrences: it works out plain daily and weekly rules with extra and
//! excluded dates, and a request that needs any other line is a panic, never
//! a guess.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan, Zoned};
use serde_json::{Value, json};

use super::Calendar;
use super::state::{is_cancelled, when};

/// The event `id`, or for `<series id>_<original start>` without an event of
/// its own the unchanged instance Google shows for that occurrence: the
/// series' fields without `recurrence`, at the occurrence's time, with
/// `recurringEventId` and `originalStartTime` (`modified-occurrence.json`
/// of the live fixtures has the shape). The original start is UTC
/// `YYYYMMDDTHHMMSSZ`, or `YYYYMMDD` for an all-day series. It has the
/// series' etag (E1), so a change of the series is a stale `If-Match` for it.
///
/// Panics when only a rule the fake does not model could tell whether the
/// occurrence exists ([`Rule::of`]).
pub(super) fn event_or_instance(c: &Calendar, id: &str) -> Option<Value> {
    let own = c.events.get(id).map(|e| &e.body);
    // An occurrence dropped by a change of the series can occur again after
    // the next one, and is a plain one then.
    let dropped =
        |e: &Value| id.contains('_') && is_cancelled(e) && e.get("recurringEventId").is_none();
    match own {
        Some(e) if !dropped(e) => Some(e.clone()),
        _ => unchanged(c, id).or_else(|| own.cloned()),
    }
}

fn unchanged(c: &Calendar, id: &str) -> Option<Value> {
    let (series, at) = id.rsplit_once('_')?;
    let m = &c.events.get(series)?.body;
    let times = Times::of(m)?;
    let original = if times.all_day {
        let d = Date::strptime("%Y%m%d", at).ok()?;
        d.to_zoned(TimeZone::UTC).ok()?.timestamp()
    } else {
        utc(at)?.timestamp()
    };
    if !times.has(original) {
        return None;
    }
    let mut inst = m.clone();
    let o = inst.as_object_mut()?;
    o.remove("recurrence");
    o.insert("id".into(), json!(id));
    o.insert("recurringEventId".into(), json!(series));
    o.insert("originalStartTime".into(), times.time(original));
    o.insert("start".into(), times.time(original));
    o.insert("end".into(), times.time(original + times.len));
    Some(inst)
}

/// The original start of `exception` is an occurrence of `series`: what
/// decides whether Google keeps the exception when the series changes
/// (M1 to M10 of `docs/research/google-series-move.md`).
pub(super) fn still_occurs(series: &Value, exception: &Value) -> bool {
    let original = &exception["originalStartTime"];
    let (Some(times), Some(at)) = (Times::of(series), when(original)) else {
        return false;
    };
    times.all_day == original.get("date").is_some() && times.has(at)
}

/// When a live series occurs.
struct Times {
    start: Timestamp,
    len: SignedDuration,
    zone: TimeZone,
    /// The zone as the event names it.
    name: String,
    all_day: bool,
    rule: Rule,
}

impl Times {
    /// `None` for an event that is not a live series.
    fn of(m: &Value) -> Option<Self> {
        if is_cancelled(m) || m.get("recurrence").is_none() {
            return None;
        }
        let start = when(&m["start"])?;
        let all_day = m["start"].get("date").is_some();
        let name = m["start"]["timeZone"].as_str().unwrap_or("UTC");
        let zone = match all_day {
            true => TimeZone::UTC,
            false => TimeZone::get(name).ok()?,
        };
        Some(Self {
            start,
            len: start.duration_until(when(&m["end"])?),
            zone,
            name: name.to_owned(),
            all_day,
            rule: Rule::of(&m["recurrence"]),
        })
    }

    fn has(&self, at: Timestamp) -> bool {
        let zoned = |t: Timestamp| t.to_zoned(self.zone.clone());
        self.rule.has(&zoned(self.start), &zoned(at))
    }

    /// `t` as an event time of the series.
    fn time(&self, t: Timestamp) -> Value {
        let t = t.to_zoned(self.zone.clone());
        if self.all_day {
            json!({ "date": t.date().to_string() })
        } else {
            json!({
                "dateTime": t.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
                "timeZone": self.name,
            })
        }
    }
}

/// A `YYYYMMDDTHHMMSSZ`.
fn utc(v: &str) -> Option<Zoned> {
    let t = DateTime::strptime("%Y%m%dT%H%M%SZ", v).ok()?;
    t.to_zoned(TimeZone::UTC).ok()
}

/// The instants an `RDATE` or `EXDATE` line names: `;TZID=<zone>:<local>,…`,
/// `:<UTC>,…` or `;VALUE=DATE:<day>,…`.
fn dates(v: &str) -> Option<Vec<Timestamp>> {
    if let Some(v) = v.strip_prefix(";TZID=") {
        return zoned(v);
    }
    if let Some(v) = v.strip_prefix(";VALUE=DATE:") {
        let day = |d| {
            Date::strptime("%Y%m%d", d)
                .ok()?
                .to_zoned(TimeZone::UTC)
                .ok()
        };
        return v.split(',').map(|d| Some(day(d)?.timestamp())).collect();
    }
    let v = v.strip_prefix(':')?;
    v.split(',').map(|t| Some(utc(t)?.timestamp())).collect()
}

/// The instants of `<zone>:<YYYYMMDDTHHMMSS>,…`.
fn zoned(v: &str) -> Option<Vec<Timestamp>> {
    let (zone, times) = v.split_once(':')?;
    let zone = TimeZone::get(zone).ok()?;
    let instant = |t| {
        let t = DateTime::strptime("%Y%m%dT%H%M%S", t).ok()?;
        Some(t.to_zoned(zone.clone()).ok()?.timestamp())
    };
    times.split(',').map(instant).collect()
}

/// `FREQ=DAILY` or `FREQ=WEEKLY` with `INTERVAL`, `COUNT` and `UNTIL`, the
/// rules modelled, and the `RDATE` and `EXDATE` lines beside them.
struct Rule {
    extra: Vec<Timestamp>,
    excluded: Vec<Timestamp>,
    /// Days from one occurrence to the next.
    interval: i32,
    count: Option<i32>,
    until: Option<Until>,
}

enum Until {
    Day(Date),
    Instant(Timestamp),
}

impl Rule {
    /// The rule and extra dates of a `recurrence` array. Panics on every line
    /// and part but those of a plain daily or weekly rule and of the dates beside it.
    fn of(recurrence: &Value) -> Self {
        let unknown = || -> ! {
            panic!(
                "the fake models a plain FREQ=DAILY or FREQ=WEEKLY series only, with RDATE and EXDATE lines, not {recurrence}"
            )
        };
        let (mut rule, mut extra, mut excluded) = (None, Vec::new(), Vec::new());
        for line in recurrence.as_array().into_iter().flatten() {
            let line = line.as_str().unwrap_or_default();
            if let Some(r) = line.strip_prefix("RRULE:")
                && rule.is_none()
            {
                rule = Some(r);
            } else if let Some(dates) = line.strip_prefix("RDATE").and_then(dates) {
                extra.extend(dates);
            } else if let Some(dates) = line.strip_prefix("EXDATE").and_then(dates) {
                excluded.extend(dates);
            } else {
                unknown()
            }
        }
        let Some(rule) = rule else { unknown() };
        let (mut days, mut interval, mut count, mut until) = (None, 1, None, None);
        for part in rule.split(';') {
            match part.split_once('=') {
                Some(("FREQ", "DAILY")) => days = Some(1),
                Some(("FREQ", "WEEKLY")) => days = Some(7),
                Some(("INTERVAL", n)) => match n.parse() {
                    Ok(n) if n > 0 => interval = n,
                    _ => unknown(),
                },
                Some(("COUNT", n)) => match n.parse() {
                    Ok(n) if n > 0 => count = Some(n),
                    _ => unknown(),
                },
                Some(("UNTIL", v)) => {
                    until = Some(if let Ok(d) = Date::strptime("%Y%m%d", v) {
                        Until::Day(d)
                    } else if let Some(t) = utc(v) {
                        Until::Instant(t.timestamp())
                    } else {
                        unknown()
                    });
                }
                _ => unknown(),
            }
        }
        // Google refuses a rule with both ends.
        let Some(days) = days.filter(|_| count.is_none() || until.is_none()) else {
            unknown()
        };
        Self {
            extra,
            excluded,
            interval: days * interval,
            count,
            until,
        }
    }

    /// `at` is an occurrence of the series from `start`, both in its zone.
    fn has(&self, start: &Zoned, at: &Zoned) -> bool {
        !self.excluded.contains(&at.timestamp())
            && (self.extra.contains(&at.timestamp()) || self.in_rule(start, at))
    }

    fn in_rule(&self, start: &Zoned, at: &Zoned) -> bool {
        let days = (at.date() - start.date()).get_days();
        // A start in a DST gap moves as `to_zoned` moves it.
        let nth = start
            .datetime()
            .checked_add(days.days())
            .and_then(|t| t.to_zoned(start.time_zone().clone()));
        days >= 0
            && days % self.interval == 0
            && self.count.is_none_or(|n| days / self.interval < n)
            && nth.is_ok_and(|t| t.timestamp() == at.timestamp())
            && match &self.until {
                None => true,
                Some(Until::Day(d)) => at.date() <= *d,
                Some(Until::Instant(t)) => at.timestamp() <= *t,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(rule: &str, at: &str) -> bool {
        let start: Zoned = "2026-03-27T02:30[Europe/Prague]".parse().unwrap();
        let at: Timestamp = at.parse().unwrap();
        Rule::of(&json!([rule])).has(&start, &at.to_zoned(start.time_zone().clone()))
    }

    #[test]
    fn daily_occurrences_follow_the_rule() {
        let daily = "RRULE:FREQ=DAILY";
        assert!(has(daily, "2026-03-27T01:30:00Z"));
        assert!(has(daily, "2026-03-28T01:30:00Z"));
        assert!(!has(daily, "2026-03-26T01:30:00Z"), "before the start");
        assert!(!has(daily, "2026-03-28T02:30:00Z"), "another time of day");
        // 02:30 does not exist on 29 March: the occurrence moves to 03:30.
        assert!(has(daily, "2026-03-29T01:30:00Z"));
        assert!(has(daily, "2026-03-30T00:30:00Z"));

        assert!(has("RRULE:FREQ=DAILY;COUNT=2", "2026-03-28T01:30:00Z"));
        assert!(!has("RRULE:FREQ=DAILY;COUNT=2", "2026-03-29T01:30:00Z"));
        assert!(!has("RRULE:FREQ=DAILY;INTERVAL=2", "2026-03-28T01:30:00Z"));
        assert!(has("RRULE:FREQ=DAILY;INTERVAL=2", "2026-03-29T01:30:00Z"));
        let until = "RRULE:FREQ=DAILY;UNTIL=20260328T013000Z";
        assert!(has(until, "2026-03-28T01:30:00Z"));
        assert!(!has(until, "2026-03-29T01:30:00Z"));
        assert!(!has(
            "RRULE:FREQ=DAILY;UNTIL=20260327",
            "2026-03-28T01:30:00Z"
        ));
    }

    #[test]
    fn an_extra_date_is_an_occurrence_beside_the_rule() {
        let start: Zoned = "2026-03-27T02:30[Europe/Prague]".parse().unwrap();
        let rdate = "RDATE;TZID=Europe/Prague:20260402T120000,20260403T120000";
        let series = Rule::of(&json!(["RRULE:FREQ=DAILY;COUNT=2", rdate]));
        let has = |at: &str| {
            let at: Timestamp = at.parse().unwrap();
            series.has(&start, &at.to_zoned(start.time_zone().clone()))
        };
        assert!(has("2026-03-28T01:30:00Z"), "the rule's");
        assert!(has("2026-04-02T10:00:00Z"));
        assert!(has("2026-04-03T10:00:00Z"));
        assert!(!has("2026-04-02T00:30:00Z"), "after COUNT");
    }

    #[test]
    fn weekly_occurrences_follow_the_rule_and_its_excluded_dates() {
        assert!(has("RRULE:FREQ=WEEKLY", "2026-04-03T00:30:00Z"));
        assert!(!has("RRULE:FREQ=WEEKLY", "2026-04-02T00:30:00Z"));
        assert!(!has("RRULE:FREQ=WEEKLY;INTERVAL=2", "2026-04-03T00:30:00Z"));
        assert!(has("RRULE:FREQ=WEEKLY;INTERVAL=2", "2026-04-10T00:30:00Z"));
        assert!(!has("RRULE:FREQ=WEEKLY;COUNT=2", "2026-04-10T00:30:00Z"));

        let start: Zoned = "2026-03-27T02:30[Europe/Prague]".parse().unwrap();
        let at: Zoned = "2026-04-03T02:30[Europe/Prague]".parse().unwrap();
        for (excluded, left) in [
            ("EXDATE;TZID=Europe/Prague:20260403T023000", false),
            ("EXDATE:20260403T003000Z", false),
            ("EXDATE:20260403T013000Z", true),
        ] {
            let rule = Rule::of(&json!(["RRULE:FREQ=WEEKLY", excluded]));
            assert_eq!(rule.has(&start, &at), left, "{excluded}");
        }
    }

    #[test]
    fn other_rules_panic() {
        for lines in [
            json!(["RRULE:FREQ=MONTHLY"]),
            json!(["RRULE:FREQ=WEEKLY;BYDAY=MO"]),
            json!(["RRULE:FREQ=DAILY;BYDAY=MO"]),
            json!(["RRULE:FREQ=DAILY;INTERVAL=0"]),
            json!(["RRULE:FREQ=DAILY;UNTIL=soon"]),
            json!(["RRULE:FREQ=DAILY;COUNT=0"]),
            json!(["RRULE:FREQ=DAILY;COUNT=2;UNTIL=20260328"]),
            json!(["RRULE:COUNT=3"]),
            json!(["RRULE:FREQ=DAILY", "EXDATE:20260328T013000"]),
            json!(["RRULE:FREQ=DAILY", "RRULE:FREQ=DAILY"]),
            json!([
                "RRULE:FREQ=DAILY",
                "RDATE;TZID=Europe/Prague:20260402T120000Z"
            ]),
            json!([
                "RRULE:FREQ=DAILY",
                "RDATE;TZID=Nowhere/Else:20260402T120000"
            ]),
            json!(["RRULE:FREQ=DAILY", "RDATE;VALUE=PERIOD:20260402"]),
            json!(["RRULE:FREQ=DAILY", 1]),
            json!(["RDATE;TZID=Europe/Prague:20260402T120000"]),
            json!([]),
        ] {
            let r = std::panic::catch_unwind(|| Rule::of(&lines));
            assert!(r.is_err(), "{lines}");
        }
    }
}
