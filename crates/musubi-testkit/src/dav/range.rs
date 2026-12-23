//! `calendar-query` time ranges: a deliberately small subset of RFC 4791 9.9
//! (FIDELITY.md). A time the fake cannot resolve is a panic: the fixture is
//! outside what it models, and any answer would be a guess. So is a date or a
//! floating time so near the edge of the range that the answer depends on the
//! zone the server reads it in: RFC 4791 9.9 takes `calendar-timezone` or any
//! zone of the server's choice, and no recorded answer shows iCloud's.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Span, Zoned};

/// The unfolded property lines of the first `comp` component of an iCalendar body.
pub(super) fn component(body: &str, comp: &str) -> Option<Vec<String>> {
    let unfolded = body
        .replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "");
    let begin = format!("BEGIN:{comp}");
    let end = format!("END:{comp}");
    let mut lines = unfolded.lines().map(str::trim_end);
    lines.find(|l| *l == begin)?;
    Some(lines.take_while(|l| *l != end).map(str::to_owned).collect())
}

/// A bound of a `time-range`: a UTC date-time (RFC 4791 9.9), else `None`.
pub(super) fn bound(value: &str) -> Option<Zoned> {
    let t = DateTime::strptime("%Y%m%dT%H%M%SZ", value).ok()?;
    t.to_zoned(TimeZone::UTC).ok()
}

/// The instant of a `DTSTART`, `DTEND` or `DUE`, as the first and the last one
/// it can be: they differ for a date and a floating time, by the zones in use
/// (UTC+14 to UTC-12).
struct When {
    first: Zoned,
    last: Zoned,
    is_date: bool,
}

impl When {
    fn plus(&self, by: Span) -> Self {
        let add = |t: &Zoned| {
            t.checked_add(by)
                .unwrap_or_else(|e| panic!("the fake cannot resolve {t} plus {by}: {e}"))
        };
        Self {
            first: add(&self.first),
            last: add(&self.last),
            is_date: self.is_date,
        }
    }
}

/// A `TZID` is an IANA name.
fn parse_time(params: &str, value: &str) -> When {
    let param = |name: &str| {
        params.split(';').find_map(|p| {
            let (n, v) = p.split_once('=')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim_matches('"'))
        })
    };
    let is_date = param("VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    let format = match (is_date, value.ends_with('Z')) {
        (true, _) => "%Y%m%d",
        (false, true) => "%Y%m%dT%H%M%SZ",
        (false, false) => "%Y%m%dT%H%M%S",
    };
    let civil = if is_date {
        Date::strptime(format, value).map(DateTime::from)
    } else {
        DateTime::strptime(format, value)
    };
    let zones = match param("TZID") {
        _ if value.ends_with('Z') => Ok([TimeZone::UTC, TimeZone::UTC]),
        Some(name) if !is_date => TimeZone::get(name).map(|z| [z.clone(), z]),
        _ => Ok([14, -12].map(|h| TimeZone::fixed(jiff::tz::offset(h)))),
    };
    let resolved = civil.and_then(|t| {
        let [first, last] = zones?;
        Ok(When {
            first: t.to_zoned(first)?,
            last: t.to_zoned(last)?,
            is_date,
        })
    });
    resolved
        .unwrap_or_else(|e| panic!("the fake cannot resolve the time {params:?} {value:?}: {e}"))
}

fn prop_line<'a>(lines: &'a [String], name: &str) -> Option<(&'a str, &'a str)> {
    lines.iter().find_map(|l| {
        let (head, value) = l.split_once(':')?;
        let (n, params) = head.split_once(';').unwrap_or((head, ""));
        (n == name).then_some((params, value))
    })
}

/// RFC 4791 9.9, simplified: a series matches every range from its start on.
/// Panics when the answer depends on the zone of a date or a floating time.
pub(super) fn overlaps(lines: &[String], start: Option<&Zoned>, end: Option<&Zoned>) -> bool {
    let Some((params, value)) = prop_line(lines, "DTSTART").or_else(|| prop_line(lines, "DUE"))
    else {
        return true; // a VTODO without DTSTART and DUE matches every range
    };
    let s = parse_time(params, value);
    let e = if prop_line(lines, "RRULE").is_some() {
        None
    } else if let Some((p, v)) = prop_line(lines, "DTEND").or_else(|| prop_line(lines, "DUE")) {
        Some(parse_time(p, v))
    } else if let Some((_, v)) = prop_line(lines, "DURATION") {
        Some(
            s.plus(
                v.parse()
                    .unwrap_or_else(|e| panic!("the fake cannot resolve the duration {v:?}: {e}")),
            ),
        )
    } else {
        Some(s.plus(Span::new().days(i32::from(s.is_date))))
    };
    let before_end = |s: &Zoned| end.is_none_or(|end| s < end);
    let after_start = |s: &Zoned, e: Option<&Zoned>| match (start, e) {
        (None, _) | (_, None) => true,
        (Some(start), Some(e)) => e > start || (e == s && s >= start),
    };
    // A later zone only ever takes an item past the end and into the start, so
    // both ends of the zones say what holds in all of them.
    let before_end = (before_end(&s.first), before_end(&s.last));
    let after_start = (
        after_start(&s.first, e.as_ref().map(|e| &e.first)),
        after_start(&s.last, e.as_ref().map(|e| &e.last)),
    );
    match (before_end, after_start) {
        ((false, false), _) | (_, (false, false)) => false,
        ((true, true), (true, true)) => true,
        _ => panic!(
            "whether {value:?} is in the time range depends on the server's zone, \
             which the fake does not model; keep it 14 h away from the edge"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_owned()).collect()
    }

    fn in_range(l: &[&str]) -> bool {
        let (a, b) = (bound("20261110T000000Z"), bound("20261112T000000Z"));
        overlaps(&lines(l), Some(&a.unwrap()), Some(&b.unwrap()))
    }

    #[test]
    fn time_range_overlap() {
        assert!(in_range(&[
            "DTSTART:20261111T100000Z",
            "DTEND:20261111T110000Z"
        ]));
        assert!(!in_range(&["DTSTART:20261101T100000Z", "DURATION:PT1H"]));
        assert!(!in_range(&["DTSTART;VALUE=DATE:20261108"]));
        assert!(in_range(&["DTSTART;VALUE=DATE:20261110"]));
        assert!(in_range(&["DTSTART;value=date:20261110"]));
        assert!(in_range(&["DTSTART:20250101T100000Z", "RRULE:FREQ=WEEKLY"]));
        assert!(in_range(&["DTSTART:20261111T100000"]), "in every zone");
        assert!(in_range(&["SUMMARY:no dates"]));
    }

    #[test]
    fn a_tzid_is_resolved() {
        // 00:30 in Prague is 23:30 UTC of the day before.
        assert!(in_range(&["DTSTART;TZID=Europe/Prague:20261112T003000"]));
        assert!(!in_range(&["DTSTART;TZID=Europe/Prague:20261112T080000"]));
        let quoted = "DTSTART;VALUE=DATE-TIME;TZID=\"Europe/Prague\":20261112T003000";
        assert!(in_range(&[quoted]));
    }

    #[test]
    fn what_cannot_be_resolved_panics() {
        for l in [
            &["DTSTART;TZID=Custom/Zone:20261111T100000"][..],
            &["DTSTART:tomorrow"],
            &["DTSTART;VALUE=DATE:20261111T100000Z"],
            &["DTSTART:20261111T100000Z", "DTEND:later"],
            &["DTSTART:20261111T100000Z", "DURATION:long"],
        ] {
            assert!(std::panic::catch_unwind(|| in_range(l)).is_err(), "{l:?}");
        }
        assert!(bound("20261110").is_none());
    }

    #[test]
    fn a_time_whose_zone_decides_panics() {
        for l in [
            // 9 November ends inside the range west of UTC only.
            &["DTSTART;VALUE=DATE:20261109"][..],
            &["DTSTART;VALUE=DATE:20261112"],
            &["DTSTART:20261109T230000"],
            &["DTSTART:20261112T010000"],
            &["DTSTART:20261112T010000", "RRULE:FREQ=WEEKLY"],
            // A start with a zone does not settle a floating end.
            &["DTSTART:20261101T100000Z", "DTEND:20261110T010000"],
        ] {
            let e = std::panic::catch_unwind(|| in_range(l)).expect_err(l[0]);
            let why = e.downcast_ref::<String>().expect("a message");
            assert!(why.contains("the server's zone"), "{l:?}: {why}");
        }
        assert!(!in_range(&["DTSTART:20261113T000000"]));
        assert!(in_range(&[
            "DTSTART;VALUE=DATE:20261101",
            "RRULE:FREQ=DAILY"
        ]));
    }
}
