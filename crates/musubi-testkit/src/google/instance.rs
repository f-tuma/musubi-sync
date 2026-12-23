//! The unchanged instances Google shows for a series. The testkit does not
//! expand recurrences: it works out plain daily rules and extra dates, and a
//! request that needs any other line is a panic, never a guess.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan, Zoned};
use serde_json::{Value, json};

use super::Calendar;
use super::state::{is_cancelled, when};

/// The event `id`, or for `<series id>_<original start>` without an event of
/// its own the unchanged instance Google shows for that occurrence: the
/// series' fields without `recurrence`, at the occurrence's time, with
/// `recurringEventId` and `originalStartTime` (`modified-occurrence.json`
/// of the live fixtures has the shape). The original start is UTC
/// `YYYYMMDDTHHMMSSZ`, or `YYYYMMDD` for an all-day series. It keeps the
/// series' etag, so a change of the series is a stale `If-Match` for it.
///
/// Panics when only a rule the fake does not model could tell whether the
/// occurrence exists ([`Daily::of`]).
pub(super) fn event_or_instance(c: &Calendar, id: &str) -> Option<Value> {
    if let Some(e) = c.events.get(id) {
        return Some(e.body.clone());
    }
    let (series, at) = id.rsplit_once('_')?;
    let m = &c.events.get(series)?.body;
    if is_cancelled(m) || m.get("recurrence").is_none() {
        return None;
    }
    let start = when(&m["start"])?;
    let len = start.duration_until(when(&m["end"])?);
    let all_day = m["start"].get("date").is_some();
    let name = m["start"]["timeZone"].as_str().unwrap_or("UTC");
    let (original, zone) = if all_day {
        let d = Date::strptime("%Y%m%d", at).ok()?;
        (d.to_zoned(TimeZone::UTC).ok()?, TimeZone::UTC)
    } else {
        (utc(at)?, TimeZone::get(name).ok()?)
    };
    let original = original.with_time_zone(zone.clone());
    if !Daily::of(&m["recurrence"]).has(&start.to_zoned(zone.clone()), &original) {
        return None;
    }
    let original = original.timestamp();
    let time = |t: Timestamp| {
        let t = t.to_zoned(zone.clone());
        if all_day {
            json!({ "date": t.date().to_string() })
        } else {
            json!({
                "dateTime": t.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
                "timeZone": name,
            })
        }
    };
    let mut inst = m.clone();
    let o = inst.as_object_mut()?;
    o.remove("recurrence");
    o.insert("id".into(), json!(id));
    o.insert("recurringEventId".into(), json!(series));
    o.insert("originalStartTime".into(), time(original));
    o.insert("start".into(), time(original));
    o.insert("end".into(), time(original + len));
    Some(inst)
}

/// A `YYYYMMDDTHHMMSSZ`.
fn utc(v: &str) -> Option<Zoned> {
    let t = DateTime::strptime("%Y%m%dT%H%M%SZ", v).ok()?;
    t.to_zoned(TimeZone::UTC).ok()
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

/// `FREQ=DAILY` with `INTERVAL`, `COUNT` and `UNTIL`, the one rule modelled,
/// and the `RDATE;TZID=` lines beside it.
struct Daily {
    extra: Vec<Timestamp>,
    interval: i32,
    count: Option<i32>,
    until: Option<Until>,
}

enum Until {
    Day(Date),
    Instant(Timestamp),
}

impl Daily {
    /// The rule and extra dates of a `recurrence` array. Panics on every line
    /// and part but those of a plain daily rule and of `RDATE;TZID=`.
    fn of(recurrence: &Value) -> Self {
        let unknown = || -> ! {
            panic!(
                "the fake models instances of a plain FREQ=DAILY series only, with RDATE;TZID= lines, not {recurrence}"
            )
        };
        let (mut rule, mut extra) = (None, Vec::new());
        for line in recurrence.as_array().into_iter().flatten() {
            let line = line.as_str().unwrap_or_default();
            if let Some(r) = line.strip_prefix("RRULE:")
                && rule.is_none()
            {
                rule = Some(r);
            } else if let Some(dates) = line.strip_prefix("RDATE;TZID=").and_then(zoned) {
                extra.extend(dates);
            } else {
                unknown()
            }
        }
        let Some(rule) = rule else { unknown() };
        let (mut daily, mut interval, mut count, mut until) = (false, 1, None, None);
        for part in rule.split(';') {
            match part.split_once('=') {
                Some(("FREQ", "DAILY")) => daily = true,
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
        if !daily || (count.is_some() && until.is_some()) {
            unknown();
        }
        Self {
            extra,
            interval,
            count,
            until,
        }
    }

    /// `at` is an occurrence of the series from `start`, both in its zone.
    fn has(&self, start: &Zoned, at: &Zoned) -> bool {
        self.extra.contains(&at.timestamp()) || self.in_rule(start, at)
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
        Daily::of(&json!([rule])).has(&start, &at.to_zoned(start.time_zone().clone()))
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
        let series = Daily::of(&json!(["RRULE:FREQ=DAILY;COUNT=2", rdate]));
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
    fn other_rules_panic() {
        for lines in [
            json!(["RRULE:FREQ=WEEKLY"]),
            json!(["RRULE:FREQ=DAILY;BYDAY=MO"]),
            json!(["RRULE:FREQ=DAILY;INTERVAL=0"]),
            json!(["RRULE:FREQ=DAILY;UNTIL=soon"]),
            json!(["RRULE:FREQ=DAILY;COUNT=0"]),
            json!(["RRULE:FREQ=DAILY;COUNT=2;UNTIL=20260328"]),
            json!(["RRULE:COUNT=3"]),
            json!(["RRULE:FREQ=DAILY", "EXDATE:20260328T013000Z"]),
            json!(["RRULE:FREQ=DAILY", "RRULE:FREQ=DAILY"]),
            json!([
                "RRULE:FREQ=DAILY",
                "RDATE;TZID=Europe/Prague:20260402T120000Z"
            ]),
            json!([
                "RRULE:FREQ=DAILY",
                "RDATE;TZID=Nowhere/Else:20260402T120000"
            ]),
            json!(["RRULE:FREQ=DAILY", "RDATE;VALUE=DATE:20260402"]),
            json!(["RRULE:FREQ=DAILY", 1]),
            json!(["RDATE;TZID=Europe/Prague:20260402T120000"]),
            json!([]),
        ] {
            let r = std::panic::catch_unwind(|| Daily::of(&lines));
            assert!(r.is_err(), "{lines}");
        }
    }
}
