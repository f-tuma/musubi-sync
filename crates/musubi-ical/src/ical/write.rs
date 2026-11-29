//! [`CodecWrite`] for VEVENT and VTODO over the raw patch layer
//! ([`crate::patch`]).
//!
//! `encode` applies the patch to the decoded item, then edits only the
//! components and properties whose members changed, and accepts the result
//! only when it decodes to exactly the patched item. Per component (the
//! base, and every exception with its effective state: the base at the
//! exception's key with its override applied) a changed member maps to its
//! property:
//!
//! | member | property |
//! | --- | --- |
//! | `title`, `description`, `locations` (one) | `SUMMARY`, `DESCRIPTION`, `LOCATION` |
//! | `start`, `duration` (events) | `DTSTART` and `DTEND` (moved along) or `DURATION` |
//! | `start`, `due`, `estimatedDuration` (tasks) | `DTSTART`, `DUE`, `DURATION` |
//! | `status`, `freeBusyStatus`, `privacy` | `STATUS`, `TRANSP`, `CLASS` |
//! | `progress`, `progressUpdated`, `percentComplete`, `priority`, `keywords` | `STATUS`, `COMPLETED`, `PERCENT-COMPLETE`, `PRIORITY`, `CATEGORIES` |
//! | `participants/<id>/participationStatus` | `PARTSTAT` of that `ATTENDEE` |
//! | `recurrenceRules`, `created`, `updated`, `sequence` | `RRULE`, `CREATED`, `LAST-MODIFIED`, `SEQUENCE` |
//!
//! An override that becomes `excluded` adds an `EXDATE` value (and removes
//! the exception component); dropping such an override removes the value; a
//! new override with changes adds an exception component copied from the
//! base (without its rules), and dropping one removes the component. Any
//! other change is [`Unsupported`] with its fields.

use calcard::icalendar::{ICalendar, ICalendarEntry};
use jiff::Span;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use serde::de::DeserializeOwned;

use super::{
    CalendarEvent, CalendarTask, Cx, DateTime, Duration, Event, HashMap, ICalendarValue, IcalCodec,
    Item, MediaType, NOT_PATCHED, PatchObject, Raw, Task, Time, Timestamp, Value, Zone, fold,
    local_in, parts, person,
};
use crate::patch::{
    self, Block, Doc, PLine, Res, escape, params, raw_value, refuse, refuse_fields,
};

type Map = serde_json::Map<String, Value>;

impl CodecWrite<Event> for IcalCodec {
    fn encode(base: Option<&Raw>, patch: &EventPatch) -> Result<Raw, Unsupported> {
        encode::<CalendarEvent>(base, &patch.0)
    }

    /// Everything but `useDefaultAlerts` (Google only).
    fn project(canonical: &CalendarEvent) -> CalendarEvent {
        let mut c = canonical.clone();
        c.use_default_alerts = false;
        c
    }

    fn lift(base: &CalendarEvent, current: &Raw) -> Result<EventPatch, Unsupported> {
        lift(&<Self as CodecWrite<Event>>::project(base), current).map(EventPatch)
    }
}

impl CodecWrite<Task> for IcalCodec {
    fn encode(base: Option<&Raw>, patch: &TaskPatch) -> Result<Raw, Unsupported> {
        encode::<CalendarTask>(base, &patch.0)
    }

    /// Everything but `hidden` (Google only).
    fn project(canonical: &CalendarTask) -> CalendarTask {
        let mut c = canonical.clone();
        c.hidden = false;
        c
    }

    fn lift(base: &CalendarTask, current: &Raw) -> Result<TaskPatch, Unsupported> {
        lift(&<Self as CodecWrite<Task>>::project(base), current).map(TaskPatch)
    }
}

/// What [`encode`] needs beyond [`Item`].
trait Writable: Item + DeserializeOwned {
    /// Members a patch may change on one component.
    const FIELDS: &'static [&'static str];
    /// Component name and the members written into the template of a create.
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]);
    /// Edits `b` from the members `old` to `new` (only `FIELDS` differ).
    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()>;
}

/// How the times of one component are written.
struct Form {
    /// Zone of the component's times.
    zone: Option<Zone>,
    /// Its zone is the base's, so effective times can be written as they are.
    same_zone: bool,
}

fn obj<T: serde::Serialize>(item: &T) -> Res<Map> {
    super::json(item).map_err(Unsupported::new)
}

fn lift<T: Writable>(base: &T, current: &Raw) -> Res<PatchObject> {
    let current: T = super::decode(current).map_err(Unsupported::new)?;
    Ok(patch::diff(
        &obj(base)?,
        &obj(&current)?,
        &["recurrenceOverrides", "participants", "alerts"],
    ))
}

fn encode<T: Writable>(base: Option<&Raw>, patch: &PatchObject) -> Res<Raw> {
    let body = match base {
        Some(b) if b.media_type == MediaType::Calendar => b.body.clone(),
        Some(_) => return refuse("base is not an iCalendar object"),
        None => template::<T>(patch)?.into_bytes(),
    };
    let doc = Doc::<ICalendar>::parse(&body)?;
    let old: T = fold(&doc.ast).map_err(Unsupported::new)?;
    let old_json = obj(&old)?;
    let mut new_json = Value::Object(old_json.clone());
    patch::apply(&mut new_json, patch)?;
    let expected: T = serde_json::from_value(new_json)
        .map_err(|e| Unsupported::new(format!("patched item is invalid: {e}")))?;
    let new_json = obj(&expected)?;
    let raw = |body: Vec<u8>| Raw {
        media_type: MediaType::Calendar,
        body,
    };
    if new_json == old_json {
        return Ok(raw(body));
    }
    let out = edit::<T>(&doc, &old_json, &new_json)?;
    let out = raw(out.into_bytes());
    let got: T = super::decode(&out).map_err(Unsupported::new)?;
    if obj(&got)? != new_json {
        return refuse("the patched body does not decode to the patched item");
    }
    Ok(out)
}

fn edit<T: Writable>(doc: &Doc<ICalendar>, old: &Map, new: &Map) -> Res<String> {
    let mut cx = Cx {
        cal: &doc.ast,
        zones: HashMap::new(),
    };
    let (parts, base) = parts::<T>(&mut cx).map_err(Unsupported::new)?;
    let comp = |ast: usize| {
        doc.comp_of_ast(ast)
            .ok_or_else(|| Unsupported::new("component not aligned"))
    };
    let base_zone = parts[base].1.zone.clone();
    let zone_id = |z: &Option<Zone>| z.as_ref().map(|z| z.id.clone());
    let form = |zone: &Option<Zone>| Form {
        zone: zone.clone(),
        same_zone: zone_id(zone) == zone_id(&base_zone),
    };
    let base_form = form(&base_zone);
    let master_comp = comp(parts[base].0)?;
    let mut master = doc.block(master_comp);
    edit_checked::<T>(&mut master, &base_form, old, new, "")?;

    let mut changes = Vec::new();
    let mut added: Vec<PLine<ICalendarEntry>> = Vec::new();
    let mut exceptions = HashMap::new();
    for (j, (_, p)) in parts.iter().enumerate().filter(|(j, _)| *j != base) {
        let rid = p
            .rid
            .as_ref()
            .ok_or_else(|| Unsupported::new("exception without RECURRENCE-ID"))?;
        let at = local_in(rid, base_zone.as_ref()).map_err(Unsupported::new)?;
        exceptions.insert(at, j);
    }
    let (old_ov, new_ov) = (overrides(old)?, overrides(new)?);
    let keys: std::collections::BTreeSet<DateTime> = old_ov
        .keys()
        .chain(new_ov.keys())
        .chain(exceptions.keys())
        .copied()
        .collect();
    let excluded = |v: Option<&Map>| v.and_then(|m| m.get("excluded")) == Some(&Value::Bool(true));
    let is_master = parts[base].1.rid.is_none();
    for at in keys {
        let (o, n) = (old_ov.get(&at), new_ov.get(&at));
        let field = format!("recurrenceOverrides/{}", key(at)?);
        let mut add_exdate = false;
        let mut add_component = false;
        match exceptions.get(&at) {
            Some(&j) => {
                let (ast, p) = &parts[j];
                let c = comp(*ast)?;
                let range = (doc.comps[c].begin, doc.comps[c].end + 1);
                let cancelled = p.item.cancelled();
                if n.is_none() || excluded(n) != cancelled {
                    changes.push((range.0, range.1, Vec::new()));
                    add_exdate = excluded(n);
                    add_component = n.is_some() && !excluded(n);
                } else if !cancelled {
                    let (oe, ne) = (effective(old, o, at)?, effective(new, n, at)?);
                    if oe != ne {
                        let mut b = doc.block(c);
                        edit_checked::<T>(&mut b, &form(&p.zone), &oe, &ne, &field)?;
                        changes.push((range.0, range.1, b.lines));
                    }
                }
            }
            None if o == n => {}
            None => {
                match o {
                    Some(_) if excluded(o) => {
                        remove_exdate(&mut master, &mut cx, at, base_zone.as_ref(), new)?;
                    }
                    Some(_) => return refuse_fields(vec![field], "RDATE changes are not written"),
                    None => {}
                }
                add_exdate = excluded(n);
                match n {
                    Some(m) if m.is_empty() => {
                        return refuse_fields(vec![field], "RDATE changes are not written");
                    }
                    Some(_) => add_component = !add_exdate,
                    None => {}
                }
            }
        }
        if (add_exdate || add_component) && !is_master {
            // shortcut: an item of exceptions only (an invitation to some occurrences)
            // has no rule to exclude from or copy; upgrade if such writes are needed.
            return refuse_fields(vec![field], "the item has no master component");
        }
        if add_exdate {
            let ds = master
                .first("DTSTART")
                .ok_or_else(|| Unsupported::new("master without DTSTART"))?;
            let date = flag(new, "showWithoutTime");
            let line = master.text(ds);
            let value = moment(at, date, is_utc(line));
            let line = format!("EXDATE{}:{value}", params(line));
            match master.all("EXDATE").last() {
                Some(&i) => master.insert_after(i, line),
                None => master.insert(line),
            }
        }
        if add_component {
            let mut b = exception_from(&master, at, new)?;
            let base_now = effective(new, None, at)?;
            let mut copied = base_now.clone();
            copied.insert(
                "start".into(),
                new.get("start").cloned().unwrap_or(Value::Null),
            );
            if new.get("start").is_none() {
                copied.remove("start");
            }
            edit_checked::<T>(&mut b, &base_form, &copied, &effective(new, n, at)?, &field)?;
            added.extend(b.lines);
        }
    }
    let m = &doc.comps[master_comp];
    changes.push((m.begin, m.end + 1, master.lines));
    if !added.is_empty() {
        let mut last = 0;
        for (ast, _) in &parts {
            last = last.max(doc.comps[comp(*ast)?].end);
        }
        changes.push((last + 1, last + 1, added));
    }
    doc.render(changes)
}

/// `edit` after checking that only writable members differ.
fn edit_checked<T: Writable>(
    b: &mut Block<ICalendarEntry>,
    f: &Form,
    old: &Map,
    new: &Map,
    prefix: &str,
) -> Res<()> {
    let fields: Vec<String> = old
        .keys()
        .chain(new.keys())
        .filter(|k| {
            old.get(*k) != new.get(*k)
                && *k != "recurrenceOverrides"
                && !T::FIELDS.contains(&k.as_str())
        })
        .map(|k| {
            if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}/{k}")
            }
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if !fields.is_empty() {
        return refuse_fields(fields, "not written to iCalendar");
    }
    T::edit(b, f, old, new)
}

fn key(at: DateTime) -> Res<String> {
    match serde_json::to_value(at) {
        Ok(Value::String(s)) => Ok(s),
        _ => refuse("bad recurrence id"),
    }
}

fn overrides(item: &Map) -> Res<std::collections::BTreeMap<DateTime, Map>> {
    let Some(Value::Object(m)) = item.get("recurrenceOverrides") else {
        return Ok(Default::default());
    };
    m.iter()
        .map(|(k, v)| {
            let at = k
                .parse::<DateTime>()
                .map_err(|_| Unsupported::new(format!("bad override key {k}")))?;
            match v {
                Value::Object(p) => Ok((at, p.clone())),
                _ => refuse_fields(
                    vec![format!("recurrenceOverrides/{k}")],
                    "override is not an object",
                ),
            }
        })
        .collect()
}

/// The members of the occurrence at `at`: the base without the members an
/// override cannot patch, starting at `at`, with `patch` applied.
fn effective(item: &Map, patch: Option<&Map>, at: DateTime) -> Res<Map> {
    let mut m: Map = item
        .iter()
        .filter(|(k, _)| !NOT_PATCHED.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if m.contains_key("start") {
        m.insert("start".into(), Value::String(key(at)?));
    }
    let mut v = Value::Object(m);
    if let Some(p) = patch {
        patch::apply(&mut v, p)?;
    }
    match v {
        Value::Object(m) => Ok(m),
        _ => refuse("override is not an object"),
    }
}

/// A new exception at `at`: the base's lines without its rules, with a
/// `RECURRENCE-ID` in the form of its `DTSTART`.
fn exception_from(
    master: &Block<ICalendarEntry>,
    at: DateTime,
    new: &Map,
) -> Res<Block<ICalendarEntry>> {
    let mut b = master.fresh();
    for name in ["RRULE", "RDATE", "EXDATE", "EXRULE", "RECURRENCE-ID"] {
        for i in b.all(name) {
            b.remove(i);
        }
    }
    let anchor = b
        .first("DTSTART")
        .or_else(|| b.first("DUE"))
        .ok_or_else(|| Unsupported::new("no DTSTART or DUE to place the exception"))?;
    let line = b.text(anchor);
    let rid = format!(
        "RECURRENCE-ID{}:{}",
        params(line),
        moment(at, flag(new, "showWithoutTime"), is_utc(line))
    );
    let uid = b.first("UID").unwrap_or(0);
    b.insert_after(uid, rid);
    Ok(b.fresh())
}

/// Removes the `EXDATE` value that excludes `at`.
fn remove_exdate(
    b: &mut Block<ICalendarEntry>,
    cx: &mut Cx<'_>,
    at: DateTime,
    zone: Option<&Zone>,
    item: &Map,
) -> Res<()> {
    let start: Option<DateTime> = member(item, "start")?;
    let start = start.or(member(item, "due")?).unwrap_or_default();
    for i in b.all("EXDATE") {
        let Some(e) = b.lines[i].entry.clone() else {
            continue;
        };
        let raw: Vec<&str> = raw_value(b.text(i)).split(',').collect();
        if raw.len() != e.values.len() {
            return refuse("EXDATE values do not match calcard");
        }
        for (n, v) in e.values.iter().enumerate() {
            let ICalendarValue::PartialDateTime(d) = v else {
                continue;
            };
            let m = cx.read_moment(&e, d).map_err(Unsupported::new)?;
            let key = if m.date {
                m.local.date().to_datetime(start.time())
            } else {
                local_in(&m, zone).map_err(Unsupported::new)?
            };
            if key != at {
                continue;
            }
            if raw.len() == 1 {
                b.remove(i);
            } else {
                let rest: Vec<&str> = (0..raw.len()).filter(|&k| k != n).map(|k| raw[k]).collect();
                b.set_value(i, &rest.join(","))?;
            }
            return Ok(());
        }
    }
    refuse("no EXDATE value for the override")
}

fn member<T: DeserializeOwned>(m: &Map, k: &str) -> Res<Option<T>> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| Unsupported::new(format!("{k}: {e}"))),
    }
}

fn flag(m: &Map, k: &str) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn str_of<'a>(m: &'a Map, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

fn changed(old: &Map, new: &Map, k: &str) -> bool {
    old.get(k) != new.get(k)
}

fn is_utc(line: &str) -> bool {
    raw_value(line).trim().to_ascii_uppercase().ends_with('Z')
}

/// A DATE, or a DATE-TIME (with `Z` when `utc`).
fn moment(at: DateTime, date: bool, utc: bool) -> String {
    if date {
        format!("{}", at.strftime("%Y%m%d"))
    } else if utc {
        format!("{}Z", at.strftime("%Y%m%dT%H%M%S"))
    } else {
        format!("{}", at.strftime("%Y%m%dT%H%M%S"))
    }
}

fn utc_stamp(t: Timestamp) -> String {
    format!("{}", t.strftime("%Y%m%dT%H%M%SZ"))
}

/// A DURATION value (RFC 5545 3.3.6): weeks, days and time only.
fn ical_duration(s: Span) -> Res<String> {
    if s.get_years() != 0
        || s.get_months() != 0
        || s.get_milliseconds() != 0
        || s.get_microseconds() != 0
        || s.get_nanoseconds() != 0
    {
        return refuse("duration with years, months or fractions");
    }
    let s = s.abs();
    let mut out = String::from(if s.is_negative() { "-P" } else { "P" });
    let (w, d) = (i64::from(s.get_weeks()), i64::from(s.get_days()));
    let (h, m, sec) = (i64::from(s.get_hours()), s.get_minutes(), s.get_seconds());
    if w > 0 && d == 0 && h == 0 && m == 0 && sec == 0 {
        return Ok(format!("{out}{w}W"));
    }
    if w * 7 + d > 0 {
        out.push_str(&format!("{}D", w * 7 + d));
    }
    if h > 0 || m > 0 || sec > 0 {
        out.push('T');
        for (n, u) in [(h, 'H'), (m, 'M'), (sec, 'S')] {
            if n > 0 {
                out.push_str(&format!("{n}{u}"));
            }
        }
    }
    if out.ends_with('P') {
        out.push_str("T0S");
    }
    Ok(out)
}

/// `start` plus `length`: days for a date, absolute time in a resolved zone,
/// wall time otherwise (as `between` reads it back).
fn plus(start: DateTime, length: Span, zone: Option<&Zone>, date: bool) -> Res<DateTime> {
    let bad = |e: jiff::Error| Unsupported::new(format!("end time: {e}"));
    if date {
        return Ok(start
            .date()
            .checked_add(length)
            .map_err(bad)?
            .to_datetime(Time::midnight()));
    }
    match zone.and_then(|z| z.tz.clone()) {
        Some(tz) => Ok(start
            .to_zoned(tz)
            .and_then(|z| z.checked_add(length))
            .map_err(bad)?
            .datetime()),
        None => start.checked_add(length).map_err(bad),
    }
}

/// Text member `k` as property `prop`; empty removes it.
fn text_prop(b: &mut Block<ICalendarEntry>, new: &Map, k: &str, prop: &str) -> Res<()> {
    let v = str_of(new, k);
    b.put(prop, (!v.is_empty()).then(|| escape(v)).as_deref())
}

/// The members both kinds share.
fn edit_common(b: &mut Block<ICalendarEntry>, old: &Map, new: &Map) -> Res<()> {
    if changed(old, new, "title") {
        text_prop(b, new, "title", "SUMMARY")?;
    }
    if changed(old, new, "description") {
        text_prop(b, new, "description", "DESCRIPTION")?;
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
    Ok(())
}

fn time_fields(fields: &[&str]) -> Res<()> {
    refuse_fields(
        fields.iter().map(|f| (*f).to_owned()).collect(),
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
        "recurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VEVENT", &[("start", "DTSTART")]);

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, old, new)?;
        if changed(old, new, "timeZone") || changed(old, new, "showWithoutTime") {
            return time_fields(&["timeZone", "showWithoutTime"]);
        }
        if changed(old, new, "start") || changed(old, new, "duration") {
            if !f.same_zone {
                return time_fields(&["start"]);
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
                    return time_fields(&["duration"]);
                }
                let end = plus(start, length, f.zone.as_ref(), date)?;
                b.set_value(de, &moment(end, date, is_utc(b.text(de))))?;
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
                let v = str_of(new, k);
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

/// `PARTSTAT` changes of existing attendees; anything else is refused.
fn participants(b: &mut Block<ICalendarEntry>, old: &Map, new: &Map) -> Res<()> {
    let empty = Map::new();
    let of = |m: &'_ Map| {
        m.get("participants")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let (o, n) = (of(old), of(new));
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
        "estimatedDuration",
        "progress",
        "progressUpdated",
        "percentComplete",
        "priority",
        "keywords",
        "recurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VTODO", &[("start", "DTSTART"), ("due", "DUE")]);

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, old, new)?;
        if changed(old, new, "timeZone") || changed(old, new, "showWithoutTime") {
            return time_fields(&["timeZone", "showWithoutTime"]);
        }
        let date = flag(new, "showWithoutTime");
        for (k, prop, sibling) in [("start", "DTSTART", "DUE"), ("due", "DUE", "DTSTART")] {
            if !changed(old, new, k) {
                continue;
            }
            if !f.same_zone {
                return time_fields(&[k]);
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
                        return time_fields(&[k]);
                    }
                    b.set_value(i, &moment(at, date, is_utc(b.text(i))))?;
                }
                (Some(at), None) => {
                    let (form, utc) = match &other {
                        Some(o) => (params(o).to_owned(), is_utc(o)),
                        None => zone_form(str_of(new, "timeZone"), date, k)?,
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
                Some(&str_of(new, "progress").to_ascii_uppercase()),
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

/// Parameters and `Z` of a new time in zone `zone` (`""`: floating).
///
/// shortcut: an IANA zone is written as `TZID=<name>` without a VTIMEZONE
/// (servers and clients resolve IANA names; iCloud adds the VTIMEZONE itself,
/// live-k13.md); a custom zone (`/<TZID>`) is refused. Upgrade when a server
/// rejects such bodies.
fn zone_form(zone: &str, date: bool, field: &str) -> Res<(String, bool)> {
    match zone {
        _ if date => Ok((";VALUE=DATE".into(), false)),
        "" => Ok((String::new(), false)),
        "Etc/UTC" => Ok((String::new(), true)),
        z if !z.starts_with('/') => Ok((format!(";TZID={z}"), false)),
        _ => refuse_fields(
            vec![field.into(), "timeZone".into()],
            "custom time zones are not written",
        ),
    }
}

/// The body of a create: a calendar with one component holding `UID`,
/// `DTSTAMP` and the times of `T::TEMPLATE`, composed line by line. The
/// patch then fills in the rest.
fn template<T: Writable>(patch: &PatchObject) -> Res<String> {
    let uid = str_of(patch, "uid");
    if uid.is_empty() {
        return refuse_fields(vec!["uid".into()], "a new item needs a uid");
    }
    // DTSTAMP without a clock: the item's own modification or creation time.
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
        format!("BEGIN:{name}"),
        format!("UID:{}", escape(uid)),
        format!("DTSTAMP:{}", utc_stamp(stamp)),
    ];
    let date = flag(patch, "showWithoutTime");
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(patch, k)? {
            let (form, utc) = zone_form(str_of(patch, "timeZone"), date, k)?;
            lines.push(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    lines.push(format!("END:{name}"));
    lines.push("END:VCALENDAR".to_owned());
    Ok(lines.iter().map(|l| format!("{l}\r\n")).collect())
}
