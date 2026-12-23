//! `calendar-query` time ranges: a deliberately small subset of RFC 4791 9.9
//! (FIDELITY.md). A time the fake cannot resolve is a panic: the fixture is
//! outside what it models, and any answer would be a guess.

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

/// `(instant, is_date)` of a `DTSTART`, `DTEND` or `DUE`. A `TZID` is an IANA
/// name; a date or a floating time is read in UTC, the zone this server uses
/// for a calendar without one.
fn parse_time(params: &str, value: &str) -> (Zoned, bool) {
    let param = |name: &str| {
        params.split(';').find_map(|p| {
            let (n, v) = p.split_once('=')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim_matches('"'))
        })
    };
    let parsed = if param("VALUE") == Some("DATE") {
        let d = Date::strptime("%Y%m%d", value);
        d.and_then(|d| d.to_zoned(TimeZone::UTC)).map(|t| (t, true))
    } else if value.ends_with('Z') {
        let t = DateTime::strptime("%Y%m%dT%H%M%SZ", value);
        t.and_then(|t| t.to_zoned(TimeZone::UTC))
            .map(|t| (t, false))
    } else {
        let zone = param("TZID").map_or(Ok(TimeZone::UTC), TimeZone::get);
        let t = DateTime::strptime("%Y%m%dT%H%M%S", value);
        zone.and_then(|z| t?.to_zoned(z)).map(|t| (t, false))
    };
    parsed.unwrap_or_else(|e| panic!("the fake cannot resolve the time {params:?} {value:?}: {e}"))
}

fn prop_line<'a>(lines: &'a [String], name: &str) -> Option<(&'a str, &'a str)> {
    lines.iter().find_map(|l| {
        let (head, value) = l.split_once(':')?;
        let (n, params) = head.split_once(';').unwrap_or((head, ""));
        (n == name).then_some((params, value))
    })
}

/// RFC 4791 9.9, simplified: a series matches every range from its start on.
pub(super) fn overlaps(lines: &[String], start: Option<&Zoned>, end: Option<&Zoned>) -> bool {
    let Some((params, value)) = prop_line(lines, "DTSTART").or_else(|| prop_line(lines, "DUE"))
    else {
        return true; // a VTODO without DTSTART and DUE matches every range
    };
    let (s, is_date) = parse_time(params, value);
    let after = |by: Span| {
        s.checked_add(by)
            .unwrap_or_else(|e| panic!("the fake cannot resolve {value:?} plus {by}: {e}"))
    };
    let e = if prop_line(lines, "RRULE").is_some() {
        None
    } else if let Some((p, v)) = prop_line(lines, "DTEND").or_else(|| prop_line(lines, "DUE")) {
        Some(parse_time(p, v).0)
    } else if let Some((_, v)) = prop_line(lines, "DURATION") {
        Some(after(v.parse().unwrap_or_else(|e| {
            panic!("the fake cannot resolve the duration {v:?}: {e}")
        })))
    } else if is_date {
        Some(after(Span::new().days(1)))
    } else {
        Some(s.clone())
    };
    let before_end = end.is_none_or(|end| s < *end);
    let after_start = match (start, e) {
        (None, _) | (_, None) => true,
        (Some(start), Some(e)) => e > *start || (e == s && s >= *start),
    };
    before_end && after_start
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
        assert!(!in_range(&["DTSTART;VALUE=DATE:20261109"]));
        assert!(in_range(&["DTSTART;VALUE=DATE:20261110"]));
        assert!(in_range(&["DTSTART:20250101T100000Z", "RRULE:FREQ=WEEKLY"]));
        assert!(in_range(&["DTSTART:20261111T100000"]), "floating is UTC");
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
}
