//! Members as iCalendar values.

use jiff::civil::{DateTime, Time};
use jiff::{SignedDuration, Span, Timestamp};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::patch::{Map, Res, raw_value, refuse};
use crate::tz::Zone;
use musubi_model::write::Unsupported;

/// Member `k` of `m`; absent and `null` are `None`.
pub(super) fn member<T: DeserializeOwned>(m: &Map, k: &str) -> Res<Option<T>> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| Unsupported::new(format!("{k}: {e}"))),
    }
}

pub(super) fn flag(m: &Map, k: &str) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or(false)
}

pub(super) fn changed(old: &Map, new: &Map, k: &str) -> bool {
    old.get(k) != new.get(k)
}

pub(super) fn is_utc(line: &str) -> bool {
    raw_value(line).trim().to_ascii_uppercase().ends_with('Z')
}

/// A DATE, or a DATE-TIME (with `Z` when `utc`).
pub(super) fn moment(at: DateTime, date: bool, utc: bool) -> String {
    if date {
        format!("{}", at.strftime("%Y%m%d"))
    } else if utc {
        format!("{}Z", at.strftime("%Y%m%dT%H%M%S"))
    } else {
        format!("{}", at.strftime("%Y%m%dT%H%M%S"))
    }
}

pub(super) fn utc_stamp(t: Timestamp) -> String {
    format!("{}", t.strftime("%Y%m%dT%H%M%SZ"))
}

/// A DURATION value (RFC 5545 3.3.6): weeks, days and time only.
pub(super) fn ical_duration(s: Span) -> Res<String> {
    if s.is_negative()
        || s.get_years() != 0
        || s.get_months() != 0
        || s.get_milliseconds() != 0
        || s.get_microseconds() != 0
        || s.get_nanoseconds() != 0
    {
        return refuse("negative duration, or one with years, months or fractions");
    }
    let (w, d) = (i64::from(s.get_weeks()), i64::from(s.get_days()));
    let (h, m, sec) = (i64::from(s.get_hours()), s.get_minutes(), s.get_seconds());
    if w > 0 && d == 0 && h == 0 && m == 0 && sec == 0 {
        return Ok(format!("P{w}W"));
    }
    Ok(dhms("", w * 7 + d, h, m, sec))
}

/// A signed DURATION (a `TRIGGER` offset) in days and time.
pub(super) fn signed_duration(d: SignedDuration) -> Res<String> {
    if d.subsec_nanos() != 0 {
        return refuse("an alarm offset with fractions of a second");
    }
    let s = d.as_secs().unsigned_abs();
    let sign = if d.is_negative() { "-" } else { "" };
    let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    Ok(dhms(
        sign,
        n(s / 86_400),
        n(s / 3600 % 24),
        n(s / 60 % 60),
        n(s % 60),
    ))
}

fn dhms(sign: &str, days: i64, h: i64, m: i64, s: i64) -> String {
    let mut out = format!("{sign}P");
    if days > 0 {
        out.push_str(&format!("{days}D"));
    }
    if h > 0 || m > 0 || s > 0 {
        out.push('T');
        for (n, u) in [(h, 'H'), (m, 'M'), (s, 'S')] {
            if n > 0 {
                out.push_str(&format!("{n}{u}"));
            }
        }
    }
    if out.ends_with('P') {
        out.push_str("T0S");
    }
    out
}

/// `start` plus `length`: days for a date, absolute time in a resolved zone,
/// wall time otherwise (as `between` reads it back). `None` when the end is
/// the second occurrence of a repeated wall time (the hour after a DST end):
/// a local time names the first one (RFC 5545, 3.3.5), so no local end reads
/// back as this end.
pub(super) fn plus(
    start: DateTime,
    length: Span,
    zone: Option<&Zone>,
    date: bool,
) -> Res<Option<DateTime>> {
    let bad = |e: jiff::Error| Unsupported::new(format!("end time: {e}"));
    if date {
        return Ok(Some(
            start
                .date()
                .checked_add(length)
                .map_err(bad)?
                .to_datetime(Time::midnight()),
        ));
    }
    match zone.and_then(|z| z.tz.clone()) {
        Some(tz) => {
            let end = start
                .to_zoned(tz.clone())
                .and_then(|z| z.checked_add(length))
                .map_err(bad)?;
            let read_back = end.datetime().to_zoned(tz).map_err(bad)?;
            Ok((read_back.timestamp() == end.timestamp()).then(|| end.datetime()))
        }
        None => start.checked_add(length).map(Some).map_err(bad),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(
            ical_duration(Span::new().hours(1).minutes(30)).unwrap(),
            "PT1H30M"
        );
        assert_eq!(ical_duration(Span::new().weeks(2)).unwrap(), "P2W");
        assert_eq!(ical_duration(Span::new()).unwrap(), "PT0S");
        assert!(ical_duration(Span::new().hours(-1)).is_err());
        assert_eq!(
            signed_duration(SignedDuration::from_mins(-15)).unwrap(),
            "-PT15M"
        );
        assert_eq!(
            signed_duration(SignedDuration::from_hours(26)).unwrap(),
            "P1DT2H"
        );
        assert_eq!(signed_duration(SignedDuration::ZERO).unwrap(), "PT0S");
    }
}
