//! Members as properties: the `Writable` edits of VEVENT and VTODO.

use calcard::icalendar::ICalendarEntry;
use musubi_model::write::Unsupported;

use super::value::{changed, flag, ical_duration, is_utc, member, moment, plus, utc_stamp};
use super::{CalendarEvent, CalendarTask, Form, Writable, create};
use crate::ical::{DateTime, Duration, EventStatus, TaskProgress, Timestamp, Value, person};
use crate::patch::{Block, Map, Res, escape, params, refuse_fields, str_of};

/// Text member `k` as property `prop`; empty removes it.
fn text_prop(b: &mut Block<ICalendarEntry>, new: &Map, k: &str, prop: &str) -> Res<()> {
    let v = str_of(new.get(k));
    b.put(prop, (!v.is_empty()).then(|| escape(v)).as_deref())
}

/// The members both kinds share.
fn edit_common(b: &mut Block<ICalendarEntry>, old: &Map, new: &Map) -> Res<()> {
    if changed(old, new, "title") {
        text_prop(b, new, "title", "SUMMARY")?;
    }
    if changed(old, new, "description") {
        text_prop(b, new, "description", "DESCRIPTION")?;
        // The HTML twin (Outlook) would keep showing the old text.
        b.put("X-ALT-DESC", None)?;
    }
    if changed(old, new, "locations") {
        let names: Vec<&str> = new
            .get("locations")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
            .map(|l| l.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        match names.as_slice() {
            [] => b.put("LOCATION", None)?,
            [name] => b.put("LOCATION", Some(&escape(name)))?,
            _ => return refuse_fields(vec!["locations".into()], "iCalendar has one LOCATION"),
        }
    }
    if changed(old, new, "recurrenceRules") {
        let rules = |m: &Map| -> Vec<String> {
            m.get("recurrenceRules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect()
        };
        let (o, n) = (rules(old), rules(new));
        let recur = |r: &String| {
            !r.is_empty()
                && r.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"=;,:+-".contains(&c))
        };
        if !n.iter().all(recur) {
            return refuse_fields(vec!["recurrenceRules".into()], "not a recurrence rule");
        }
        let lines = b.all("RRULE");
        if lines.len() != o.len() {
            return refuse_fields(
                vec!["recurrenceRules".into()],
                "RRULE lines do not match the rules",
            );
        }
        for k in 0..lines.len().max(n.len()) {
            match (lines.get(k), n.get(k)) {
                (Some(&i), Some(r)) if o.get(k) != Some(r) => b.set_value(i, r)?,
                (Some(&i), None) => b.remove(i),
                (None, Some(r)) => b.insert(format!("RRULE:{r}")),
                _ => {}
            }
        }
    }
    for (k, prop) in [("created", "CREATED"), ("updated", "LAST-MODIFIED")] {
        if changed(old, new, k) {
            let t: Option<Timestamp> = member(new, k)?;
            b.put(prop, t.map(utc_stamp).as_deref())?;
        }
    }
    if changed(old, new, "sequence") {
        let n = new.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        b.put("SEQUENCE", Some(&format!("{n}")))?;
    }
    if changed(old, new, "alerts") {
        if old.get("alerts").is_some() {
            // shortcut: VALARMs are only added to an item without any; upgrade when
            // clients edit or remove alerts.
            return refuse_fields(vec!["alerts".into()], "existing alarms are not changed");
        }
        for alarm in create::alarms(new)? {
            b.nest(alarm);
        }
    }
    Ok(())
}

/// A refusal of the time members marked `true`.
fn time_fields(fields: &[(&str, bool)]) -> Res<()> {
    refuse_fields(
        fields
            .iter()
            .filter(|f| f.1)
            .map(|f| f.0.to_owned())
            .collect(),
        "changing the time zone or all-day form is not written",
    )
}

impl Writable for CalendarEvent {
    const FIELDS: &'static [&'static str] = &[
        "title",
        "description",
        "locations",
        "start",
        "duration",
        "status",
        "freeBusyStatus",
        "privacy",
        "participants",
        "alerts",
        "recurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VEVENT", &[("start", "DTSTART")]);

    fn without_status(m: &mut Map) -> Res<()> {
        let v = serde_json::to_value(EventStatus::default())
            .map_err(|e| Unsupported::new(format!("{e}")))?;
        m.insert("status".into(), v);
        Ok(())
    }

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, old, new)?;
        if changed(old, new, "timeZone") || changed(old, new, "showWithoutTime") {
            return time_fields(&[("timeZone", true), ("showWithoutTime", true)]);
        }
        if changed(old, new, "start") || changed(old, new, "duration") {
            if !f.same_zone {
                let both = ["start", "duration"];
                return time_fields(&both.map(|k| (k, changed(old, new, k))));
            }
            let start: DateTime = member(new, "start")?.unwrap_or_default();
            let length = member::<Duration>(new, "duration")?.unwrap_or_default().0;
            let date = flag(new, "showWithoutTime");
            let ds = b
                .first("DTSTART")
                .ok_or_else(|| Unsupported::new("VEVENT without DTSTART"))?;
            if changed(old, new, "start") {
                b.set_value(ds, &moment(start, date, is_utc(b.text(ds))))?;
            }
            if let Some(de) = b.first("DTEND") {
                // shortcut: an end in another zone than the start is not moved; upgrade
                // if a client writes such events.
                if params(b.text(de)) != params(b.text(ds))
                    || is_utc(b.text(de)) != is_utc(b.text(ds))
                {
                    return time_fields(&[("duration", true)]);
                }
                match plus(start, length, f.zone.as_ref(), date)? {
                    Some(end) => b.set_value(de, &moment(end, date, is_utc(b.text(de))))?,
                    // An exact DURATION names the end a local DTEND cannot.
                    None => {
                        b.remove(de);
                        b.insert_after(ds, format!("DURATION:{}", ical_duration(length)?));
                    }
                }
            } else if let Some(du) = b.first("DURATION") {
                b.set_value(du, &ical_duration(length)?)?;
            } else if changed(old, new, "duration") {
                b.insert_after(ds, format!("DURATION:{}", ical_duration(length)?));
            }
        }
        for (k, prop, map) in [
            ("status", "STATUS", &[][..]),
            (
                "freeBusyStatus",
                "TRANSP",
                &[("busy", "OPAQUE"), ("free", "TRANSPARENT")][..],
            ),
            ("privacy", "CLASS", &[("secret", "CONFIDENTIAL")][..]),
        ] {
            if changed(old, new, k) {
                let v = str_of(new.get(k));
                let v = map
                    .iter()
                    .find(|(c, _)| *c == v)
                    .map_or_else(|| v.to_ascii_uppercase(), |(_, i)| (*i).to_owned());
                b.put(prop, Some(&v))?;
            }
        }
        if changed(old, new, "participants") {
            participants(b, old, new)?;
        }
        Ok(())
    }
}

/// `PARTSTAT` changes of existing attendees, or the organizer of an item
/// without participants; anything else is refused.
///
/// shortcut: the `PARTSTAT` of any attendee is written, the codec has no
/// notion of the account's own address; the API layer allows a change only
/// on the account's own ATTENDEE (plan K8, with its test).
fn participants(b: &mut Block<ICalendarEntry>, old: &Map, new: &Map) -> Res<()> {
    let empty = Map::new();
    let of = |m: &'_ Map| {
        m.get("participants")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let (o, n) = (of(old), of(new));
    if let (true, [(id, p)]) = (o.is_empty(), n.iter().collect::<Vec<_>>().as_slice()) {
        b.insert(create::organizer(id, p)?);
        return Ok(());
    }
    if !o.keys().eq(n.keys()) {
        // shortcut: adding or removing attendees is the organizer flow of K8; upgrade there.
        return refuse_fields(
            vec!["participants".into()],
            "adding or removing participants is not written",
        );
    }
    let lines = b.all("ATTENDEE");
    for (id, nv) in &n {
        let ov = o.get(id).unwrap_or(&Value::Null);
        if ov == nv {
            continue;
        }
        let field = vec![format!("participants/{id}")];
        let rest = |v: &Value| {
            let mut m = v.as_object().unwrap_or(&empty).clone();
            m.remove("participationStatus");
            m
        };
        if rest(ov) != rest(nv) {
            return refuse_fields(field, "only participationStatus is written");
        }
        let line = lines.iter().enumerate().find(|(k, i)| {
            b.lines[**i]
                .entry
                .as_ref()
                .is_some_and(|e| person(e, || format!("attendee-{k}")).0 == *id)
        });
        let Some((_, &i)) = line else {
            return refuse_fields(field, "the participant has no ATTENDEE line");
        };
        let status = nv
            .get("participationStatus")
            .and_then(Value::as_str)
            .unwrap_or("needs-action")
            .to_ascii_uppercase();
        b.set_param(i, "PARTSTAT", Some(&status))?;
    }
    Ok(())
}

impl Writable for CalendarTask {
    const FIELDS: &'static [&'static str] = &[
        "title",
        "description",
        "locations",
        "start",
        "due",
        "timeZone",
        "timeZones",
        "showWithoutTime",
        "estimatedDuration",
        "progress",
        "progressUpdated",
        "percentComplete",
        "priority",
        "keywords",
        "alerts",
        "recurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VTODO", &[("start", "DTSTART"), ("due", "DUE")]);

    fn without_status(m: &mut Map) -> Res<()> {
        let v = serde_json::to_value(TaskProgress::default())
            .map_err(|e| Unsupported::new(format!("{e}")))?;
        m.insert("progress".into(), v);
        Ok(())
    }

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, old, new)?;
        // The first time brings its form, the last one takes it along.
        let timed = |m: &Map| m.contains_key("start") || m.contains_key("due");
        let form = ["timeZone", "showWithoutTime"];
        if timed(old) && timed(new) && form.iter().any(|k| changed(old, new, k)) {
            return time_fields(&[("timeZone", true), ("showWithoutTime", true)]);
        }
        let date = flag(new, "showWithoutTime");
        // The form of the task's times before the edit, for a time that replaces another.
        let before = b
            .first("DTSTART")
            .or(b.first("DUE"))
            .map(|i| b.text(i).to_owned());
        for (k, prop, sibling) in [("start", "DTSTART", "DUE"), ("due", "DUE", "DTSTART")] {
            if !changed(old, new, k) {
                continue;
            }
            if !f.same_zone {
                return time_fields(&[(k, true)]);
            }
            let at: Option<DateTime> = member(new, k)?;
            let other = b.first(sibling).map(|i| b.text(i).to_owned());
            match (at, b.first(prop)) {
                (None, _) => b.put(prop, None)?,
                (Some(at), Some(i)) => {
                    if other
                        .as_deref()
                        .is_some_and(|o| params(o) != params(b.text(i)))
                    {
                        // shortcut: DTSTART and DUE in different zones are not edited; upgrade
                        // if a client writes such tasks.
                        return time_fields(&[(k, true)]);
                    }
                    b.set_value(i, &moment(at, date, is_utc(b.text(i))))?;
                }
                (Some(at), None) => {
                    let (form, utc) = match other.as_ref().or(before.as_ref()) {
                        Some(o) => (params(o).to_owned(), is_utc(o)),
                        None => {
                            let zone = str_of(new.get("timeZone"));
                            match create::zone_form(zone, date, k)? {
                                // shortcut: a VTIMEZONE is generated for creates only; upgrade
                                // if zoned times are added to timeless tasks.
                                (_, _, Some(_)) => {
                                    return refuse_fields(
                                        vec![k.into(), "timeZone".into()],
                                        "a new zone is written only on create",
                                    );
                                }
                                (form, utc, None) => (form, utc),
                            }
                        }
                    };
                    b.insert(format!("{prop}{form}:{}", moment(at, date, utc)));
                }
            }
        }
        if changed(old, new, "estimatedDuration") {
            let d: Option<Duration> = member(new, "estimatedDuration")?;
            b.put(
                "DURATION",
                d.map(|d| ical_duration(d.0)).transpose()?.as_deref(),
            )?;
        }
        if changed(old, new, "progress") {
            b.put(
                "STATUS",
                Some(&str_of(new.get("progress")).to_ascii_uppercase()),
            )?;
        }
        if changed(old, new, "progressUpdated") {
            let t: Option<Timestamp> = member(new, "progressUpdated")?;
            b.put("COMPLETED", t.map(utc_stamp).as_deref())?;
        }
        if changed(old, new, "percentComplete") {
            let p = new.get("percentComplete").and_then(Value::as_u64);
            b.put("PERCENT-COMPLETE", p.map(|p| format!("{p}")).as_deref())?;
        }
        if changed(old, new, "priority") {
            let p = new.get("priority").and_then(Value::as_u64).unwrap_or(0);
            b.put("PRIORITY", (p > 0).then(|| format!("{p}")).as_deref())?;
        }
        if changed(old, new, "keywords") {
            let words: Vec<String> = new
                .get("keywords")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(escape)
                .collect();
            let lines = b.all("CATEGORIES");
            for &i in lines.iter().skip(1) {
                b.remove(i);
            }
            b.put(
                "CATEGORIES",
                (!words.is_empty()).then(|| words.join(",")).as_deref(),
            )?;
        }
        Ok(())
    }
}
