//! New content: the body of a create, the VTIMEZONE of a new zone, and the
//! components and lines a patch adds (VALARM, ORGANIZER).

use calcard::icalendar::ICalendar;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::{Offset, TimeZone};
use jiff::{Span, Timestamp, ToSpan};
use musubi_model::event::{Alert, AlertAction, AlertTrigger, Duration, PatchObject, RelativeTo};
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::Writable;
use super::value::{changed, flag, member, moment, signed_duration, utc_stamp};
use crate::patch::{Doc, Map, Res, escape, param_value, refuse_fields, str_of};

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
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(patch, k)? {
            let (form, utc, tzid) = zone_form(str_of(patch.get("timeZone")), date, k)?;
            zone = zone.or(tzid);
            item.push(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    if let Some(zone) = zone {
        lines.extend(zone_lines(zone, patch, times)?.unwrap_or_default());
    }
    lines.extend(item);
    lines.push(format!("END:{name}"));
    lines.push("END:VCALENDAR".to_owned());
    Ok(lines.iter().map(|l| format!("{l}\r\n")).collect())
}

/// Years from its start an open series is checked for.
///
/// shortcut: a series without COUNT or UNTIL (or one reaching past the
/// horizon) gets a VTIMEZONE checked against tzdb for 30 years, and needs a
/// zone with yearly rules over them; upgrade if longer series need more.
const HORIZON_YEARS: i16 = 30;

/// The wall times an item's VTIMEZONE must cover.
#[derive(Debug, Clone, Copy)]
struct Reach {
    from: DateTime,
    to: DateTime,
    /// The series reaches the horizon: its zone must follow yearly rules.
    open: bool,
}

/// The members [`reach`] reads.
const REACH: &[&str] = &[
    "start",
    "due",
    "duration",
    "estimatedDuration",
    "recurrenceRules",
    "recurrenceOverrides",
];

/// The span of `item` (its `times`, length, overrides and rules) in zone
/// `tz`; `None` without times.
fn reach(item: &Map, times: &[(&str, &str)], tz: &TimeZone) -> Res<Option<Reach>> {
    let mut span = Vec::new();
    for (k, _) in times {
        span.extend(member::<DateTime>(item, k)?);
    }
    let Some(&from) = span.first() else {
        return Ok(None);
    };
    let mut length = Span::new();
    for k in ["estimatedDuration", "duration"] {
        if let Some(d) = member::<Duration>(item, k)? {
            length = d.0;
        }
    }
    let end = |at: DateTime| at.checked_add(length).unwrap_or(at);
    span.push(end(from));
    if let Some(Value::Object(o)) = item.get("recurrenceOverrides") {
        let starts = o
            .values()
            .filter_map(|v| v.get("start")?.as_str()?.parse().ok());
        for at in starts.collect::<Vec<DateTime>>() {
            span.extend([at, end(at)]);
        }
    }
    let rules: Vec<String> = item
        .get("recurrenceRules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| Some(r.as_str()?.to_owned()))
        .collect();
    let mut open = false;
    if !rules.is_empty() {
        let horizon = from
            .checked_add(i64::from(HORIZON_YEARS).years())
            .map_err(|e| Unsupported::new(format!("recurrence horizon: {e}")))?;
        match series_end(from, tz, &rules, horizon) {
            Some(last) => span.push(end(last)),
            None => {
                open = true;
                span.push(horizon);
            }
        }
    }
    let (Some(&from), Some(&to)) = (span.iter().min(), span.iter().max()) else {
        return Ok(None);
    };
    Ok(Some(Reach { from, to, open }))
}

/// A wall time no occurrence of the series starts after, before `horizon`;
/// `None` when the series may reach the horizon.
///
/// shortcut: without the recurrence core (the dependency rules keep this
/// crate on `musubi-model`), the end is read from the rule: UNTIL, or COUNT
/// times INTERVAL periods where every period has an occurrence (no `BY`
/// part but `BYDAY` of a weekly rule; monthly and yearly rules on days
/// 1–28). Other bounded rules count as open, which only checks more years.
fn series_end(
    from: DateTime,
    tz: &TimeZone,
    rules: &[String],
    horizon: DateTime,
) -> Option<DateTime> {
    let mut end = from;
    for rule in rules {
        let rule = rule.to_ascii_uppercase();
        let part = |k: &str| {
            rule.split(';')
                .find_map(|p| p.strip_prefix(k)?.strip_prefix('='))
        };
        let last = if let Some(until) = part("UNTIL") {
            let day = DateTime::strptime("%Y%m%d", &until[..until.len().min(8)]).ok();
            let at = match until.strip_suffix('Z') {
                Some(u) => DateTime::strptime("%Y%m%dT%H%M%S", u)
                    .ok()
                    .and_then(|d| d.to_zoned(TimeZone::UTC).ok())
                    .map(|z| tz.to_datetime(z.timestamp())),
                None => DateTime::strptime("%Y%m%dT%H%M%S", until).ok().or(day),
            };
            at?.checked_add(1.day()).ok()?
        } else {
            let count: i64 = part("COUNT")?.parse().ok()?;
            let interval: i64 = part("INTERVAL").map_or(Some(1), |i| i.parse().ok())?;
            let freq = part("FREQ")?;
            let plain = rule.split(';').all(|p| {
                let k = p.split('=').next().unwrap_or("");
                matches!(k, "FREQ" | "INTERVAL" | "COUNT" | "WKST")
                    || (k == "BYDAY"
                        && freq == "WEEKLY"
                        && !p.contains(|c: char| c.is_ascii_digit()))
            });
            let n = count.checked_mul(interval)?;
            let span = match freq {
                "SECONDLY" => n.seconds(),
                "MINUTELY" => n.minutes(),
                "HOURLY" => n.hours(),
                "DAILY" => n.days(),
                "WEEKLY" => n.weeks(),
                "MONTHLY" if from.day() <= 28 => n.months(),
                "YEARLY" if from.day() <= 28 => n.years(),
                _ => return None,
            };
            if !plain {
                return None;
            }
            from.checked_add(span).ok()?
        };
        end = end.max(last);
    }
    (end < horizon).then_some(end)
}

/// The VTIMEZONE lines of IANA zone `name` for `item`; `None` when the item
/// has no times.
pub(super) fn zone_lines(
    name: &str,
    item: &Map,
    times: &[(&str, &str)],
) -> Res<Option<Vec<String>>> {
    let Ok(tz) = jiff::tz::db().get(name) else {
        return refuse_fields(vec!["timeZone".into()], "unknown time zone");
    };
    match reach(item, times, &tz)? {
        Some(r) => vtimezone(name, &tz, r).map(Some),
        None => Ok(None),
    }
}

/// A VTIMEZONE this codec wrote, rebuilt for the patched item: the line
/// range of the old one and the new lines, when they differ.
///
/// The codec's own VTIMEZONE is recognised by its text: it is exactly what
/// [`zone_lines`] gives for the base item (a create, or the last edit, wrote
/// it so). One from a server or another client, or ours after a tzdb update,
/// stays as it is and is not checked: its zone is resolved by name, and an
/// unrelated edit must not fail on it.
pub(super) fn regenerated(
    doc: &Doc<ICalendar>,
    times: &[(&str, &str)],
    old: &Map,
    new: &Map,
) -> Res<Option<(usize, usize, Vec<String>)>> {
    let zone = str_of(new.get("timeZone"));
    let tzid = format!("TZID:{zone}");
    let Some(c) = doc.comps.iter().find(|c| {
        c.name == "VTIMEZONE" && doc.lines[c.begin..=c.end].iter().any(|l| l.text == tzid)
    }) else {
        return Ok(None);
    };
    let body = doc.lines[c.begin..=c.end].iter().map(|l| l.text.as_str());
    let ours = zone_lines(zone, old, times).ok().flatten();
    if !ours.is_some_and(|o| o.iter().map(String::as_str).eq(body)) {
        return Ok(None);
    }
    let lines = zone_lines(zone, new, times).map_err(|mut e| {
        let mut fields: Vec<String> = REACH
            .iter()
            .filter(|k| changed(old, new, k))
            .map(|k| (*k).to_owned())
            .collect();
        fields.push("timeZone".into());
        e.fields = fields;
        e
    })?;
    match lines {
        Some(l)
            if !l
                .iter()
                .map(String::as_str)
                .eq(doc.lines[c.begin..=c.end].iter().map(|l| l.text.as_str())) =>
        {
            Ok(Some((c.begin, c.end, l)))
        }
        _ => Ok(None),
    }
}

/// The VTIMEZONE of IANA zone `name` over `reach` (wall times in the zone),
/// from the bundled tzdb: one STANDARD and one DAYLIGHT with yearly rules
/// when the zone's transitions follow them from the year before the item on
/// (fixed offsets: one STANDARD), otherwise one observance per transition
/// over the item's span. Its offsets are checked against tzdb over the
/// span: the body's VTIMEZONE is these lines.
fn vtimezone(name: &str, tz: &TimeZone, reach: Reach) -> Res<Vec<String>> {
    let instant = |at: DateTime| {
        tz.to_timestamp(at)
            .map_err(|e| Unsupported::new(format!("time zone: {e}")))
    };
    let (t0, t1) = (instant(reach.from)?, instant(reach.to)?);
    let first = reach.from.year() - 1;
    let last = reach.to.year().saturating_add(1);
    let observances = match yearly(tz, first, last, reach.from) {
        Some(o) => o,
        None if reach.open => {
            return refuse_fields(
                vec!["timeZone".into(), "recurrenceRules".into()],
                "the zone's transitions follow no yearly rule",
            );
        }
        None => explicit(tz, t0, t1, reach.from),
    };
    check(tz, &observances, t0, t1)?;
    let mut lines = vec!["BEGIN:VTIMEZONE".to_owned(), format!("TZID:{name}")];
    for o in observances {
        let kind = if o.dst { "DAYLIGHT" } else { "STANDARD" };
        lines.push(format!("BEGIN:{kind}"));
        lines.push(format!("DTSTART:{}", moment(o.start, false, false)));
        lines.push(format!("TZOFFSETFROM:{}", utc_offset(o.from)));
        lines.push(format!("TZOFFSETTO:{}", utc_offset(o.to)));
        if let Some((month, n, weekday)) = o.rule {
            let day = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
                [usize::from(weekday.to_monday_zero_offset().unsigned_abs())];
            lines.push(format!("RRULE:FREQ=YEARLY;BYMONTH={month};BYDAY={n}{day}"));
        }
        lines.push(format!("TZNAME:{}", escape(&o.name)));
        lines.push(format!("END:{kind}"));
    }
    lines.push("END:VTIMEZONE".to_owned());
    Ok(lines)
}

/// The offsets of `observances` equal tzdb's from `t0` to `t1`: at `t0`,
/// and on both sides of every transition of either.
fn check(tz: &TimeZone, observances: &[Observance], t0: Timestamp, t1: Timestamp) -> Res<()> {
    let mut onsets: Vec<(Timestamp, Offset)> =
        observances.iter().flat_map(|o| onsets(o, t1)).collect();
    onsets.sort_by_key(|o| o.0);
    let ours = |t: Timestamp| onsets.iter().rev().find(|o| o.0 <= t).map(|o| o.1);
    let mut points = vec![t0];
    points.extend(
        tz.following(t0)
            .take_while(|t| t.timestamp() <= t1)
            .map(|t| t.timestamp()),
    );
    points.extend(onsets.iter().map(|o| o.0).filter(|t| (t0..=t1).contains(t)));
    for p in points {
        for q in [p, p.checked_sub(1.second()).unwrap_or(p)] {
            if q >= t0 && ours(q) != Some(tz.to_offset(q)) {
                return refuse_fields(
                    vec!["timeZone".into()],
                    "the VTIMEZONE does not match tzdb over the item",
                );
            }
        }
    }
    Ok(())
}

/// The onsets of `o` up to `until`, with the offset each sets.
fn onsets(o: &Observance, until: Timestamp) -> Vec<(Timestamp, Offset)> {
    let Some((month, n, weekday)) = o.rule else {
        return o
            .from
            .to_timestamp(o.start)
            .ok()
            .map(|t| (t, o.to))
            .into_iter()
            .collect();
    };
    (o.start.year()..=i16::MAX)
        .map_while(|y| {
            let day = Date::new(y, month, 1)
                .ok()?
                .nth_weekday_of_month(n, weekday)
                .ok()?;
            let t = o.from.to_timestamp(day.to_datetime(o.start.time())).ok()?;
            (t <= until).then_some((t, o.to))
        })
        .collect()
}

/// One STANDARD or DAYLIGHT.
#[derive(Debug, PartialEq)]
struct Observance {
    dst: bool,
    /// Onset: wall time in `from`.
    start: DateTime,
    from: Offset,
    to: Offset,
    /// Yearly onsets: month, `n`th (`-1`: last) weekday.
    rule: Option<(i8, i8, Weekday)>,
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

/// The earliest onset of a fixed observance: 1601-01-01, or the item's
/// start (`from`) when that is earlier, so that it precedes every time.
fn floor(from: DateTime) -> DateTime {
    from.min(DateTime::constant(1601, 1, 1, 0, 0, 0, 0))
}

/// The zone over the years `first..=last` as yearly observances, when every
/// year has the same two transitions (`n`th or last weekday of a month at a
/// fixed wall time), or one STANDARD from [`floor`] when it has none.
fn yearly(tz: &TimeZone, first: i16, last: i16, from: DateTime) -> Option<Vec<Observance>> {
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
        o.start = floor(from);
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
        let mut o = group.swap_remove(0);
        o.rule = Some((same.4, n, same.5));
        out.push(o);
    }
    Some(out)
}

/// The observance in effect at `t0` and one per transition up to `t1`.
fn explicit(tz: &TimeZone, t0: Timestamp, t1: Timestamp, from: DateTime) -> Vec<Observance> {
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
            o.start = floor(from);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn series_ends_are_read_from_the_rule() {
        let tz = jiff::tz::db().get("Europe/Prague").unwrap();
        let from = DateTime::constant(2026, 12, 1, 10, 0, 0, 0);
        let horizon = DateTime::constant(2056, 12, 1, 10, 0, 0, 0);
        let end = |r: &str| series_end(from, &tz, &[r.to_owned()], horizon);
        assert_eq!(
            end("FREQ=DAILY;UNTIL=20270101T090000Z"),
            Some(DateTime::constant(2027, 1, 2, 10, 0, 0, 0))
        );
        assert_eq!(
            end("FREQ=WEEKLY;COUNT=3;INTERVAL=2;BYDAY=MO,TU"),
            Some(DateTime::constant(2027, 1, 12, 10, 0, 0, 0))
        );
        assert_eq!(end("FREQ=WEEKLY"), None);
        assert_eq!(end("FREQ=MONTHLY;COUNT=3;BYMONTHDAY=31"), None);
        assert_eq!(end("FREQ=YEARLY;COUNT=40"), None);
    }
}
