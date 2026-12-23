//! The VTIMEZONE of a custom zone, from its POSIX rule.

use jiff::civil::{Date, Weekday};
use jiff::tz::Offset;

use super::zone::utc_offset;
use crate::patch::{Res, escape, refuse_fields};

/// The VTIMEZONE of the custom zone `/id` with the POSIX rule `posix`, as
/// [`crate::tz`] reads it back (step 5): one STANDARD, and one DAYLIGHT
/// when the zone has daylight time, each with its yearly rule.
pub(super) fn lines(id: &str, posix: &str) -> Res<Vec<String>> {
    let unknown = || refuse_fields(vec!["timeZone".into()], "a custom zone without its rule");
    let Some(zone) = crate::tz::Posix::parse(posix) else {
        return unknown();
    };
    if id.is_empty() || id.chars().any(char::is_control) {
        return unknown();
    }
    let mut lines = vec!["BEGIN:VTIMEZONE".to_owned(), format!("TZID:{}", escape(id))];
    for crate::tz::Observed {
        dst,
        name,
        from,
        to,
        onset: rule,
    } in zone.observances()
    {
        let kind = if dst { "DAYLIGHT" } else { "STANDARD" };
        let offset = |secs: i32| Offset::from_seconds(secs).map(utc_offset);
        let (Ok(from), Ok(to)) = (offset(from), offset(to)) else {
            return unknown();
        };
        lines.push(format!("BEGIN:{kind}"));
        match rule {
            None => lines.push("DTSTART:16010101T000000".to_owned()),
            Some((month, week, weekday, at)) => {
                let nth = if week == 5 { -1 } else { week };
                let day = Weekday::from_sunday_zero_offset(weekday)
                    .and_then(|d| Date::new(1970, month, 1)?.nth_weekday_of_month(nth, d));
                let Ok(day) = day else {
                    return unknown();
                };
                let (h, m, sec) = (at / 3600, at / 60 % 60, at % 60);
                lines.push(format!(
                    "DTSTART:{}T{h:02}{m:02}{sec:02}",
                    day.strftime("%Y%m%d")
                ));
                let code = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];
                let code = code[usize::try_from(weekday).unwrap_or(0) % 7];
                lines.push(format!(
                    "RRULE:FREQ=YEARLY;BYMONTH={month};BYDAY={nth}{code}"
                ));
            }
        }
        lines.push(format!("TZOFFSETFROM:{from}"));
        lines.push(format!("TZOFFSETTO:{to}"));
        lines.extend(name.map(|n| format!("TZNAME:{n}")));
        lines.push(format!("END:{kind}"));
    }
    lines.push("END:VTIMEZONE".to_owned());
    Ok(lines)
}
