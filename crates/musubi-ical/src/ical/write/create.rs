//! New content: the body of a create, the VTIMEZONE of a new zone, and the
//! components and lines a patch adds (VALARM, ORGANIZER).

use jiff::civil::{Date, DateTime};
use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, ToSpan};
use musubi_model::event::{Alert, AlertAction, AlertTrigger, Duration, PatchObject, RelativeTo};
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::Writable;
use super::value::{flag, member, moment, signed_duration, utc_stamp};
use crate::patch::{Map, Res, escape, param_value, refuse_fields, str_of};

/// Parameters and `Z` of a new time in zone `zone` (`""`: floating), and
/// the IANA zone whose VTIMEZONE the body must carry.
pub(super) fn zone_form<'z>(
    zone: &'z str,
    date: bool,
    field: &str,
) -> Res<(String, bool, Option<&'z str>)> {
    match zone {
        _ if date => Ok((";VALUE=DATE".into(), false, None)),
        "" => Ok((String::new(), false, None)),
        "Etc/UTC" => Ok((String::new(), true, None)),
        z if !z.starts_with('/') => Ok((format!(";TZID={z}"), false, Some(z))),
        _ => refuse_fields(
            vec![field.into(), "timeZone".into()],
            "custom time zones are not written",
        ),
    }
}

/// The body of a create: a calendar with the VTIMEZONE of the item's zone
/// and one component holding `UID`, `DTSTAMP` and the times of
/// `T::TEMPLATE`, composed line by line. The patch then fills in the rest.
pub(super) fn template<T: Writable>(patch: &PatchObject) -> Res<String> {
    let uid = str_of(patch.get("uid"));
    if uid.is_empty() {
        return refuse_fields(vec!["uid".into()], "a new item needs a uid");
    }
    // `encode` has no clock: DTSTAMP is the item's own modification or
    // creation time, which the engine puts into every create (plan K7).
    let stamp: Option<Timestamp> = member(patch, "updated")?.or(member(patch, "created")?);
    let Some(stamp) = stamp else {
        return refuse_fields(
            vec!["updated".into()],
            "a new item needs updated or created for DTSTAMP",
        );
    };
    let (name, times) = T::TEMPLATE;
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//musubi-sync//musubi-ical//EN".to_owned(),
    ];
    let mut item = vec![
        format!("BEGIN:{name}"),
        format!("UID:{}", escape(uid)),
        format!("DTSTAMP:{}", utc_stamp(stamp)),
    ];
    let date = flag(patch, "showWithoutTime");
    let mut zone = None;
    let mut span: Vec<DateTime> = Vec::new();
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(patch, k)? {
            let (form, utc, tzid) = zone_form(str_of(patch.get("timeZone")), date, k)?;
            zone = zone.or(tzid);
            span.push(at);
            item.push(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    if let Some(zone) = zone {
        for k in ["duration", "estimatedDuration"] {
            if let (Some(&from), Some(d)) = (span.first(), member::<Duration>(patch, k)?) {
                span.push(from.checked_add(d.0).unwrap_or(from));
            }
        }
        let recurring = patch
            .get("recurrenceRules")
            .and_then(Value::as_array)
            .is_some_and(|r| !r.is_empty());
        let (from, to) = (span.iter().min(), span.iter().max());
        if let (Some(&from), Some(&to)) = (from, to) {
            lines.extend(vtimezone(zone, from, to, recurring)?);
        }
    }
    lines.extend(item);
    lines.push(format!("END:{name}"));
    lines.push("END:VCALENDAR".to_owned());
    Ok(lines.iter().map(|l| format!("{l}\r\n")).collect())
}

/// The VTIMEZONE of IANA zone `name` for an item from `from` to `to` (wall
/// times in the zone), from the bundled tzdb: one STANDARD and one DAYLIGHT
/// with yearly rules when the zone's transitions follow them from the year
/// before the item on (fixed offsets: one STANDARD), otherwise one
/// observance per transition over the item's span.
///
/// shortcut: a recurring item in a zone whose transitions follow no yearly
/// rule (Africa/Casablanca) is refused, its span is open; upgrade with an
/// explicit window if such zones are written.
pub(super) fn vtimezone(
    name: &str,
    from: DateTime,
    to: DateTime,
    recurring: bool,
) -> Res<Vec<String>> {
    let no_zone = |reason: &str| refuse_fields(vec!["timeZone".into()], reason);
    let Ok(tz) = jiff::tz::db().get(name) else {
        return no_zone("unknown time zone");
    };
    let instant = |at: DateTime| {
        tz.to_timestamp(at)
            .map_err(|e| Unsupported::new(format!("time zone: {e}")))
    };
    let (t0, t1) = (instant(from)?, instant(to)?);
    // A recurring item checks the rules for the coming decades of tzdb.
    let last = if recurring {
        from.year() + 30
    } else {
        to.year() + 1
    };
    let observances = match yearly(&tz, from.year() - 1, last) {
        Some(o) => o,
        None if recurring => {
            return refuse_fields(
                vec!["timeZone".into(), "recurrenceRules".into()],
                "the zone's transitions follow no yearly rule",
            );
        }
        None => explicit(&tz, t0, t1),
    };
    let mut lines = vec!["BEGIN:VTIMEZONE".to_owned(), format!("TZID:{name}")];
    for o in observances {
        let kind = if o.dst { "DAYLIGHT" } else { "STANDARD" };
        lines.push(format!("BEGIN:{kind}"));
        lines.push(format!("DTSTART:{}", moment(o.start, false, false)));
        lines.push(format!("TZOFFSETFROM:{}", utc_offset(o.from)));
        lines.push(format!("TZOFFSETTO:{}", utc_offset(o.to)));
        if let Some(r) = o.rule {
            lines.push(format!("RRULE:{r}"));
        }
        lines.push(format!("TZNAME:{}", escape(&o.name)));
        lines.push(format!("END:{kind}"));
    }
    lines.push("END:VTIMEZONE".to_owned());
    Ok(lines)
}

/// One STANDARD or DAYLIGHT.
#[derive(Debug, PartialEq)]
struct Observance {
    dst: bool,
    /// Onset: wall time in `from`.
    start: DateTime,
    from: Offset,
    to: Offset,
    rule: Option<String>,
    name: String,
}

/// A transition as an observance starting there.
fn observance(at: Timestamp, before: Offset, after: Offset, dst: bool, name: &str) -> Observance {
    Observance {
        dst,
        start: before.to_datetime(at),
        from: before,
        to: after,
        rule: None,
        name: name.to_owned(),
    }
}

fn year_start(year: i16) -> Timestamp {
    Date::new(year, 1, 1)
        .ok()
        .and_then(|d| d.to_zoned(TimeZone::UTC).ok())
        .map_or(Timestamp::UNIX_EPOCH, |z| z.timestamp())
}

/// The zone over the years `first..=last` as yearly observances, when every
/// year has the same two transitions (`n`th or last weekday of a month at a
/// fixed wall time), or one STANDARD when it has none.
fn yearly(tz: &TimeZone, first: i16, last: i16) -> Option<Vec<Observance>> {
    let (start, end) = (year_start(first), year_start(last.saturating_add(1)));
    let transitions: Vec<_> = tz
        .following(start)
        .take_while(|t| t.timestamp() < end)
        .collect();
    if transitions.is_empty() {
        let info = tz.to_offset_info(start);
        let mut o = observance(
            start,
            info.offset(),
            info.offset(),
            false,
            info.abbreviation(),
        );
        o.start = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);
        return Some(vec![o]);
    }
    let years = usize::try_from(last - first + 1).ok()?;
    if transitions.len() != 2 * years {
        return None;
    }
    let mut out = Vec::new();
    for parity in 0..2 {
        let mut group = Vec::new();
        for t in transitions.iter().skip(parity).step_by(2) {
            let before = tz.to_offset(t.timestamp().checked_sub(1.second()).ok()?);
            let dst = t.dst().is_dst();
            group.push(observance(
                t.timestamp(),
                before,
                t.offset(),
                dst,
                t.abbreviation(),
            ));
        }
        let shape = |o: &Observance| {
            let day = o.start.date();
            let nth = (day.day() - 1) / 7 + 1;
            let last = day.day() + 7 > day.days_in_month();
            let same = (
                o.dst,
                o.from,
                o.to,
                o.start.time(),
                day.month(),
                day.weekday(),
            );
            (same, o.name.clone(), nth, last)
        };
        let shapes: Vec<_> = group.iter().map(shape).collect();
        let (same, name, nth, _) = shapes.first()?.clone();
        if shapes.iter().any(|s| (&s.0, &s.1) != (&same, &name)) {
            return None;
        }
        let n = if nth <= 4 && shapes.iter().all(|s| s.2 == nth) {
            nth
        } else if shapes.iter().all(|s| s.3) {
            -1
        } else {
            return None;
        };
        let weekday = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
            [usize::try_from(same.5.to_monday_zero_offset()).ok()?];
        let mut o = group.swap_remove(0);
        o.rule = Some(format!("FREQ=YEARLY;BYMONTH={};BYDAY={n}{weekday}", same.4));
        out.push(o);
    }
    Some(out)
}

/// The observance in effect at `t0` and one per transition up to `t1`.
fn explicit(tz: &TimeZone, t0: Timestamp, t1: Timestamp) -> Vec<Observance> {
    let mut out = Vec::new();
    let at = |t: &jiff::tz::TimeZoneTransition<'_>| {
        let before = t
            .timestamp()
            .checked_sub(1.second())
            .map_or(t.offset(), |b| tz.to_offset(b));
        observance(
            t.timestamp(),
            before,
            t.offset(),
            t.dst().is_dst(),
            t.abbreviation(),
        )
    };
    let inclusive = t0.checked_add(1.second()).unwrap_or(t0);
    match tz.preceding(inclusive).next() {
        Some(t) => out.push(at(&t)),
        None => {
            let info = tz.to_offset_info(t0);
            let mut o = observance(
                t0,
                info.offset(),
                info.offset(),
                info.dst().is_dst(),
                info.abbreviation(),
            );
            o.start = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);
            out.push(o);
        }
    }
    out.extend(
        tz.following(t0)
            .take_while(|t| t.timestamp() <= t1)
            .map(|t| at(&t)),
    );
    out
}

/// `±hhmm[ss]`.
fn utc_offset(o: Offset) -> String {
    let s = o.seconds();
    let sign = if s < 0 { '-' } else { '+' };
    let a = s.unsigned_abs();
    let mut out = format!("{sign}{:02}{:02}", a / 3600, a / 60 % 60);
    if !a.is_multiple_of(60) {
        out.push_str(&format!("{:02}", a % 60));
    }
    out
}

/// VALARM components for alerts on an item without any: alert `k` is the
/// `k`th VALARM, as the decoder keys them.
pub(super) fn alarms(new: &Map) -> Res<Vec<Vec<String>>> {
    let alerts = new.get("alerts").and_then(Value::as_object);
    let alerts = alerts.cloned().unwrap_or_default();
    let mut out = Vec::new();
    for k in 1..=alerts.len() {
        let key = format!("{k}");
        let field = || vec![format!("alerts/{key}")];
        let Some(a) = alerts.get(&key) else {
            return refuse_fields(
                vec!["alerts".into()],
                "alert ids are written as their VALARM positions 1..n",
            );
        };
        let a: Alert = serde_json::from_value(a.clone())
            .map_err(|e| Unsupported::new(format!("alerts/{key}: {e}")))?;
        let trigger = match a.trigger {
            AlertTrigger::Offset {
                offset,
                relative_to,
            } => {
                let related = if relative_to == RelativeTo::End {
                    ";RELATED=END"
                } else {
                    ""
                };
                format!("TRIGGER{related}:{}", signed_duration(offset)?)
            }
            AlertTrigger::Absolute { when } => {
                format!("TRIGGER;VALUE=DATE-TIME:{}", utc_stamp(when))
            }
            _ => return refuse_fields(field(), "unknown alert trigger"),
        };
        if a.action != AlertAction::Display {
            // shortcut: an EMAIL alarm needs an ATTENDEE recipient the alert does not carry;
            // upgrade if e-mail alerts are created.
            return refuse_fields(field(), "only display alerts are written");
        }
        out.push(vec![
            "BEGIN:VALARM".to_owned(),
            "ACTION:DISPLAY".to_owned(),
            "DESCRIPTION:Reminder".to_owned(),
            trigger,
            "END:VALARM".to_owned(),
        ]);
    }
    Ok(out)
}

/// The `ORGANIZER` line of participant `p` (an e-mail and a name).
pub(super) fn organizer(id: &str, p: &Value) -> Res<String> {
    let email = str_of(p.get("email"));
    if email.is_empty() {
        return refuse_fields(
            vec![format!("participants/{id}")],
            "an organizer is written with an e-mail",
        );
    }
    let cn = str_of(p.get("name"));
    let cn = if cn.is_empty() {
        String::new()
    } else {
        format!(";CN={}", param_value(cn))
    };
    Ok(format!("ORGANIZER{cn}:mailto:{email}"))
}
