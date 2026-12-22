//! The VTIMEZONE of an item: generated from tzdb on create, rebuilt or
//! checked against tzdb when an edit moves the item.

use calcard::icalendar::ICalendar;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::{Offset, TimeZone};
use jiff::{Span, Timestamp, ToSpan};
use musubi_model::event::Duration;
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::value::{changed, member, moment};
use crate::patch::{Doc, Map, Res, escape, head, head_parts, raw_value, refuse_fields, str_of};

/// Years the VTIMEZONE of an open series (no COUNT or UNTIL, or one
/// reaching further) covers, from its start or its last modification
/// (`updated`, `created`, the body's DTSTAMP), the later.
///
/// Where the zone follows `n`th-weekday yearly rules from some year on,
/// the VTIMEZONE ends in those rules and holds past the horizon as far as
/// tzdb's own rule does. Where it does not (Africa/Cairo, America/Santiago,
/// America/Nuuk), it lists every transition tzdb has up to the horizon and
/// nothing after: a reader that takes the VTIMEZONE over its own zone data
/// keeps the last offset from the horizon on. Every edit of the item's
/// times, length, rules or overrides writes the VTIMEZONE anew from the
/// tzdb then bundled, with the horizon counted from that edit
/// ([`regenerated`]); so does one after a tzdb change that makes the old
/// lines wrong for the item, and an item nobody edits keeps the lines it
/// has.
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

/// The span of `item` (its `times`, length, overrides and their ids, and
/// rules) in zone `tz`; `None` without times. `stamp` is the body's
/// DTSTAMP, a base for the horizon besides `updated` and `created`.
fn reach(
    item: &Map,
    times: &[(&str, &str)],
    tz: &TimeZone,
    stamp: Option<Timestamp>,
) -> Res<Option<Reach>> {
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
        // An id is an occurrence (an RDATE ones may lie outside the rules).
        let ids = o.keys().filter_map(|k| k.parse().ok());
        let starts = o
            .values()
            .filter_map(|v| v.get("start")?.as_str()?.parse().ok());
        for at in ids.chain(starts).collect::<Vec<DateTime>>() {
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
        let mut base = from;
        for k in ["updated", "created"] {
            if let Some(t) = member::<Timestamp>(item, k)? {
                base = base.max(tz.to_datetime(t));
            }
        }
        if let Some(t) = stamp {
            base = base.max(tz.to_datetime(t));
        }
        let horizon = base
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
            let day = until
                .get(..8)
                .and_then(|d| DateTime::strptime("%Y%m%d", d).ok());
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
    stamp: Option<Timestamp>,
) -> Res<Option<Vec<String>>> {
    if let Some(id) = name.strip_prefix('/') {
        let rule = item.get("timeZones").and_then(|z| z.get(name));
        return custom(id, str_of(rule)).map(Some);
    }
    let Ok(tz) = jiff::tz::db().get(name) else {
        return refuse_fields(vec!["timeZone".into()], "unknown time zone");
    };
    match reach(item, times, &tz, stamp)? {
        Some(r) => vtimezone(name, &tz, r).map(Some),
        None => Ok(None),
    }
}

/// The VTIMEZONE of the custom zone `/id` with the POSIX rule `posix`, as
/// [`crate::tz`] reads it back (step 5): one STANDARD, and one DAYLIGHT
/// when the zone has daylight time, each with its yearly rule.
fn custom(id: &str, posix: &str) -> Res<Vec<String>> {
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

/// The item's VTIMEZONE after an edit of its span ([`REACH`]): the line
/// range of the old one and the new lines, when they differ.
///
/// The codec's own VTIMEZONE is recognised by its text: it is exactly what
/// [`zone_lines`] gives for the base item (a create, or the last edit, wrote
/// it so). It is rebuilt for the patched item. Any other (from a server or
/// another client, or ours after a tzdb or format change) stays byte for
/// byte if its offsets match tzdb where the edit may make them wrong (see
/// the ranges below). Otherwise it is replaced by the generated one when
/// its TZID is the item's IANA zone, and the edit is refused when not (a
/// Windows or custom TZID). Edits that leave the span alone touch no
/// VTIMEZONE: its zone is resolved by name.
pub(super) fn regenerated(
    doc: &Doc<ICalendar>,
    master: usize,
    times: &[(&str, &str)],
    old: &Map,
    new: &Map,
) -> Res<Option<(usize, usize, Vec<String>)>> {
    let fields: Vec<String> = REACH
        .iter()
        .filter(|k| changed(old, new, k))
        .map(|k| (*k).to_owned())
        .collect();
    let zone = str_of(new.get("timeZone"));
    let Ok(tz) = jiff::tz::db().get(zone) else {
        return Ok(None);
    };
    if fields.is_empty() || zone.starts_with('/') {
        return Ok(None);
    }
    let m = &doc.comps[master];
    let own = &doc.lines[m.begin..=m.end];
    let prop = |name: &str| {
        own.iter().find(|l| {
            head_parts(head(&l.text))
                .first()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
    };
    let stamp = prop("DTSTAMP").and_then(|l| {
        let v = raw_value(&l.text).strip_suffix('Z')?;
        DateTime::strptime("%Y%m%dT%H%M%S", v)
            .ok()?
            .to_zoned(TimeZone::UTC)
            .ok()
            .map(|z| z.timestamp())
    });
    let tzid = times.iter().find_map(|(_, p)| {
        let line = prop(p)?;
        head_parts(head(&line.text))
            .into_iter()
            .skip(1)
            .find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim()
                    .eq_ignore_ascii_case("TZID")
                    .then(|| v.trim_matches('"').to_owned())
            })
    });
    let Some(tzid) = tzid else {
        return Ok(None);
    };
    let Some(c) = doc.comps.iter().find(|c| {
        c.name == "VTIMEZONE"
            && doc.lines[c.begin..=c.end]
                .iter()
                .any(|l| head(&l.text).eq_ignore_ascii_case("TZID") && raw_value(&l.text) == tzid)
    }) else {
        return Ok(None);
    };
    let body: Vec<&str> = doc.lines[c.begin..=c.end]
        .iter()
        .map(|l| l.text.as_str())
        .collect();
    let refused = |mut e: Unsupported| {
        e.fields = fields.clone();
        e.fields.push("timeZone".into());
        e
    };
    let ours = tzid == zone
        && zone_lines(zone, old, times, stamp)
            .ok()
            .flatten()
            .is_some_and(|o| o.iter().map(String::as_str).eq(body.iter().copied()));
    if !ours {
        let Some(r) = reach(new, times, &tz, stamp)? else {
            return Ok(None);
        };
        let at = |d: DateTime| {
            tz.to_timestamp(d)
                .map_err(|e| Unsupported::new(format!("time zone: {e}")))
        };
        let (t0, t1) = (at(r.from)?, at(r.to)?);
        // Before the base's last modification, only what the edit newly
        // covers: those occurrences are past, and a VTIMEZONE wrong for
        // them already stays so. From it on, the whole new span: the edit
        // may move occurrences to dates the VTIMEZONE gets wrong. The
        // modification is the earliest of the base's stamps, so that a
        // future one cannot shrink that check.
        let mut ranges = vec![(t0, t1)];
        if let Some(b) = reach(old, times, &tz, stamp).ok().flatten() {
            let (b0, b1) = (at(b.from)?, at(b.to)?);
            let mut stamps = vec![member::<Timestamp>(old, "updated")?, stamp];
            stamps.push(member(old, "created")?);
            let modified = stamps.into_iter().flatten().min();
            ranges = [(t0, t1.min(b0)), (t0.max(b1), t1)].into();
            ranges.extend(modified.map(|m| (t0.max(m), t1)));
            ranges.retain(|(a, b)| a < b);
        }
        let stale = match parsed(&body, t1) {
            None => Some(Unsupported::new(
                "the VTIMEZONE is not read for a check against tzdb",
            )),
            Some(onsets) => ranges
                .into_iter()
                .find_map(|(a, b)| check(&tz, onsets.clone(), a, b).err()),
        };
        match stale {
            None => return Ok(None),
            Some(e) if tzid != zone => return Err(refused(e)),
            Some(_) => {}
        }
    }
    match zone_lines(zone, new, times, stamp).map_err(refused)? {
        Some(l) if !l.iter().map(String::as_str).eq(body.iter().copied()) => {
            Ok(Some((c.begin, c.end, l)))
        }
        _ => Ok(None),
    }
}

/// The onsets up to `until` of a VTIMEZONE's lines, with the offset each
/// sets; `None` for what is not read: observances need DTSTART and both
/// offsets; rules are yearly on one `n`th weekday of one month (with
/// UNTIL); RDATEs are local date-times.
fn parsed(lines: &[&str], until: Timestamp) -> Option<Vec<(Timestamp, Offset)>> {
    let local = |v: &str| DateTime::strptime("%Y%m%dT%H%M%S", v).ok();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let kind = raw_value(lines[i]).to_ascii_uppercase();
        if !head(lines[i]).eq_ignore_ascii_case("BEGIN")
            || !["STANDARD", "DAYLIGHT"].contains(&kind.as_str())
        {
            i += 1;
            continue;
        }
        let (mut start, mut from, mut to) = (None, None, None);
        let (mut rules, mut rdates) = (Vec::new(), Vec::new());
        i += 1;
        while !head(lines.get(i)?).eq_ignore_ascii_case("END") {
            let (name, v) = (
                head_parts(head(lines[i])).first()?.to_ascii_uppercase(),
                raw_value(lines[i]),
            );
            match name.as_str() {
                "DTSTART" => start = Some(local(v)?),
                "TZOFFSETFROM" => from = Some(offset(v)?),
                "TZOFFSETTO" => to = Some(offset(v)?),
                "RRULE" => rules.push(v.to_ascii_uppercase()),
                "RDATE" => {
                    for d in v.split(',') {
                        rdates.push(local(d)?);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let (start, from, to) = (start?, from?, to?);
        for d in rdates {
            out.push((from.to_timestamp(d).ok()?, to));
        }
        if rules.is_empty() {
            out.extend(rule_onsets(start, from, to, None, until));
        }
        for r in rules {
            let (mut month, mut day, mut end) = (None, None, until);
            for part in r.split(';') {
                match part.split_once('=')? {
                    ("FREQ", "YEARLY") | ("INTERVAL", "1") | ("WKST", _) => {}
                    ("BYMONTH", m) => month = Some(m.parse::<i8>().ok()?),
                    ("BYDAY", d) => {
                        let (n, wd) = d.split_at(d.len().checked_sub(2)?);
                        let wd = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
                            .iter()
                            .position(|w| *w == wd)?;
                        let n: i8 = if n.is_empty() { 1 } else { n.parse().ok()? };
                        day = Some((
                            n,
                            Weekday::from_monday_zero_offset(i8::try_from(wd).ok()?).ok()?,
                        ));
                    }
                    ("UNTIL", u) => {
                        let t = match u.strip_suffix('Z') {
                            Some(u) => local(u)?.to_zoned(TimeZone::UTC).ok()?.timestamp(),
                            None => from.to_timestamp(local(u)?).ok()?,
                        };
                        end = end.min(t);
                    }
                    _ => return None,
                }
            }
            let (n, wd) = day?;
            out.extend(rule_onsets(start, from, to, Some((month?, n, wd)), end));
        }
        i += 1;
    }
    Some(out)
}

/// `±hhmm[ss]`.
fn offset(v: &str) -> Option<Offset> {
    let (sign, digits) = match v.as_bytes().first()? {
        b'+' => (1, &v[1..]),
        b'-' => (-1, &v[1..]),
        _ => return None,
    };
    if !matches!(digits.len(), 4 | 6) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| digits.get(r).map_or(0, |d| d.parse::<i32>().unwrap_or(0));
    Offset::from_seconds(sign * (n(0..2) * 3600 + n(2..4) * 60 + n(4..6))).ok()
}

/// The VTIMEZONE of IANA zone `name` over `reach` (wall times in the zone),
/// from the bundled tzdb: one STANDARD and one DAYLIGHT with yearly rules
/// when the zone's transitions follow them from the year before the item on
/// (fixed offsets: one STANDARD), otherwise one observance per transition
/// over the item's span; an open series gets explicit transitions up to the
/// year its zone's rules hold from, then those rules. Its offsets are checked against tzdb over the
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
            // The first year whose rules hold to the horizon: at most the
            // base year of the horizon, or any year for a fixed offset (a
            // zone that ends DST; exact, no rule is guessed). Explicit
            // transitions before it.
            let newest = reach.to.year() - HORIZON_YEARS;
            let Some((cut, rules)) = (first + 1..=last).find_map(|y| {
                let rules = yearly(tz, y, last, reach.from)?;
                let fixed = rules.iter().all(|o| o.rule.is_none());
                (y <= newest || fixed).then(|| (year_start(y), rules))
            }) else {
                // No yearly rule holds to the horizon (Cairo, Santiago,
                // Nuuk): every transition tzdb has up to it, none guessed.
                return lines_of(name, tz, explicit(tz, t0, t1, reach.from), t0, t1);
            };
            let before = cut.checked_sub(1.second()).unwrap_or(cut);
            let mut out = explicit(tz, t0, before, reach.from);
            for mut o in rules {
                if o.rule.is_none() {
                    o.start = o.from.to_datetime(cut);
                }
                out.push(o);
            }
            out
        }
        None => explicit(tz, t0, t1, reach.from),
    };
    lines_of(name, tz, observances, t0, t1)
}

/// The VTIMEZONE lines of `observances`, checked against tzdb from `t0` to
/// `t1`.
fn lines_of(
    name: &str,
    tz: &TimeZone,
    observances: Vec<Observance>,
    t0: Timestamp,
    t1: Timestamp,
) -> Res<Vec<String>> {
    check(
        tz,
        observances.iter().flat_map(|o| onsets(o, t1)).collect(),
        t0,
        t1,
    )?;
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

/// The offsets a VTIMEZONE's `onsets` set equal tzdb's from `t0` to `t1`:
/// at `t0`, and on both sides of every transition of either.
fn check(
    tz: &TimeZone,
    mut onsets: Vec<(Timestamp, Offset)>,
    t0: Timestamp,
    t1: Timestamp,
) -> Res<()> {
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
    rule_onsets(o.start, o.from, o.to, o.rule, until)
}

/// The onsets of an observance up to `until`: its start (wall time in
/// `from`) and, with a yearly `rule` (month, `n`th weekday), every later
/// one.
fn rule_onsets(
    start: DateTime,
    from: Offset,
    to: Offset,
    rule: Option<(i8, i8, Weekday)>,
    until: Timestamp,
) -> Vec<(Timestamp, Offset)> {
    let Ok(first) = from.to_timestamp(start) else {
        return Vec::new();
    };
    let mut out = vec![(first, to)];
    if let Some((month, n, weekday)) = rule {
        out.extend((start.year()..=i16::MAX).map_while(|y| {
            let day = Date::new(y, month, 1)
                .ok()?
                .nth_weekday_of_month(n, weekday)
                .ok()?;
            let t = from.to_timestamp(day.to_datetime(start.time())).ok()?;
            (t <= until).then_some((t, to))
        }));
    }
    out.retain(|o| o.0 >= first && o.0 <= until);
    out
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
        assert_eq!(end("FREQ=DAILY;UNTIL=2027010é"), None);
    }

    #[test]
    fn override_ids_are_in_the_reach() {
        let tz = jiff::tz::db().get("America/Asuncion").unwrap();
        let item = crate::patch::obj(&serde_json::json!({
            "start": "2024-09-01T10:00:00",
            "duration": "PT1H",
            "recurrenceRules": ["FREQ=DAILY;COUNT=2"],
            "recurrenceOverrides": {"2025-02-01T10:00:00": {}},
        }))
        .unwrap();
        let r = reach(&item, &[("start", "DTSTART")], &tz, None)
            .unwrap()
            .unwrap();
        assert_eq!(r.to, DateTime::constant(2025, 2, 1, 11, 0, 0, 0));
    }
}
