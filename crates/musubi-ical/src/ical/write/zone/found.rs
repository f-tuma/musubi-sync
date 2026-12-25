//! Which VTIMEZONEs an edit must check: the one of each TZID the edit's
//! time lines name, found once, and whether it is stale for the edit.

use calcard::icalendar::ICalendar;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use musubi_model::write::Unsupported;

use super::{check, member, parsed, reach};
use crate::patch::{Doc, Map, Res, head, head_parts, raw_value};

/// The line range of a VTIMEZONE, and its lines.
type Found<'a> = ((usize, usize), Vec<&'a str>);

/// The line range and lines of the VTIMEZONE of `tzid`; `None` without one.
/// Copies that differ are refused: which one a reader takes is not known.
pub(super) fn vtimezone_of<'a>(doc: &'a Doc<ICalendar>, tzid: &str) -> Res<Option<Found<'a>>> {
    let mut found: Option<Found> = None;
    for c in doc.comps.iter().filter(|c| c.name == "VTIMEZONE") {
        let lines = &doc.lines[c.begin..=c.end];
        let named = lines
            .iter()
            .any(|l| head(&l.text).eq_ignore_ascii_case("TZID") && raw_value(&l.text) == tzid);
        if !named {
            continue;
        }
        let body: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        match &found {
            Some((_, first)) if *first != body => {
                return Err(Unsupported::new(
                    "two VTIMEZONEs of one TZID with different rules",
                ));
            }
            Some(_) => {}
            None => found = Some(((c.begin, c.end), body)),
        }
    }
    Ok(found)
}

/// Why the VTIMEZONE `body` is wrong for an edit from `old` to `new` in
/// zone `tz`; `None` when its offsets match tzdb where the edit may make
/// them wrong.
pub(super) fn stale(
    body: &[&str],
    tz: &TimeZone,
    times: &[(&str, &str)],
    old: &Map,
    new: &Map,
    stamp: Option<Timestamp>,
) -> Res<Option<Unsupported>> {
    let Some(r) = reach(new, times, tz, stamp)? else {
        return Ok(None);
    };
    let at = |d: DateTime| {
        tz.to_timestamp(d)
            .map_err(|e| Unsupported::new(format!("time zone: {e}")))
    };
    let (t0, t1) = (at(r.from)?, at(r.to)?);
    // Before the base's last modification, only what the edit newly
    // covers: those occurrences are past, and a VTIMEZONE wrong for them
    // already stays so. From it on, the whole new span: the edit may move
    // occurrences to dates the VTIMEZONE gets wrong. The modification is
    // the earliest of the base's stamps, so that a future one cannot
    // shrink that check.
    let mut ranges = vec![(t0, t1)];
    if let Some(b) = reach(old, times, tz, stamp).ok().flatten() {
        let (b0, b1) = (at(b.from)?, at(b.to)?);
        let mut stamps = vec![member::<Timestamp>(old, "updated")?, stamp];
        stamps.push(member(old, "created")?);
        let modified = stamps.into_iter().flatten().min();
        ranges = [(t0, t1.min(b0)), (t0.max(b1), t1)].into();
        ranges.extend(modified.map(|m| (t0.max(m), t1)));
        ranges.retain(|(a, b)| a < b);
    }
    Ok(match parsed(body, t1) {
        None => Some(Unsupported::new(
            "the VTIMEZONE is not read for a check against tzdb",
        )),
        Some(onsets) => ranges
            .into_iter()
            .find_map(|(a, b)| check(tz, onsets.clone(), a, b).err()),
    })
}

/// The TZIDs of the time lines `changes` write anew (`(begin, end, lines)`
/// replacing `doc.lines[begin..end]`).
pub(in crate::ical::write) fn written<E>(
    doc: &Doc<ICalendar>,
    changes: &[(usize, usize, Vec<crate::patch::PLine<E>>)],
) -> Vec<String> {
    const TIMES: &[&str] = &["DTSTART", "DTEND", "DUE", "DURATION"];
    let timed = |text: &str| {
        head_parts(head(text))
            .first()
            .is_some_and(|n| TIMES.iter().any(|t| n.eq_ignore_ascii_case(t)))
    };
    let mut out = Vec::new();
    for (begin, end, lines) in changes {
        let was: Vec<&str> = doc.lines[*begin..*end]
            .iter()
            .map(|l| l.text.as_str())
            .filter(|t| timed(t))
            .collect();
        let now: Vec<&str> = lines
            .iter()
            .map(|l| l.text.as_str())
            .filter(|t| timed(t))
            .collect();
        if was == now {
            continue;
        }
        for t in now {
            let tzid = head_parts(head(t)).into_iter().skip(1).find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim()
                    .eq_ignore_ascii_case("TZID")
                    .then(|| v.trim_matches('"').to_owned())
            });
            out.extend(tzid.filter(|z| !out.contains(z)));
        }
    }
    out
}
