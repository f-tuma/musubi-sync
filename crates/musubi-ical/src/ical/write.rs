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
//! | `start`, `duration` (events) | `DTSTART` and `DTEND` (moved along; `DURATION` for an end in a repeated hour) or `DURATION` |
//! | `start`, `due`, `estimatedDuration` (tasks) | `DTSTART`, `DUE`, `DURATION` |
//! | `status`, `freeBusyStatus`, `privacy` | `STATUS`, `TRANSP`, `CLASS` |
//! | `progress`, `progressUpdated`, `percentComplete`, `priority`, `keywords` | `STATUS`, `COMPLETED`, `PERCENT-COMPLETE`, `PRIORITY`, `CATEGORIES` |
//! | `participants/<id>/participationStatus` | `PARTSTAT` of that `ATTENDEE` |
//! | `recurrenceRules`, `created`, `updated`, `sequence` | `RRULE`, `CREATED`, `LAST-MODIFIED`, `SEQUENCE` |
//!
//! | `alerts` (on an item without any) | new `VALARM`s |
//! | `participants` (an organizer alone, on an item without any) | `ORGANIZER` |
//!
//! An override that becomes `excluded` adds an `EXDATE` value (and removes
//! the exception component); dropping such an override removes the value; a
//! new override with changes adds an exception component copied from the
//! base (without its rules), and dropping one removes the component. A
//! cancelled exception that comes back is edited in place: its `STATUS`
//! goes, its other lines and its `SEQUENCE` stay. While the item has
//! overrides, its `start`, zone and rules stay: the recurrence ids would no
//! longer match. A new IANA zone of a create gets its VTIMEZONE
//! ([`create::vtimezone`]). Any other change is [`Unsupported`] and names
//! its fields.

use std::collections::{BTreeMap, BTreeSet};

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use serde::de::DeserializeOwned;

use super::{
    CalendarEvent, CalendarTask, Cx, DateTime, Event, HashMap, ICalendarValue, IcalCodec, Item,
    MediaType, NOT_PATCHED, PatchObject, Raw, Task, Value, Zone, fold, local_in, parts,
};
use crate::patch::{
    self, Block, Doc, Map, PLine, Res, differing, members, naming, obj, params, raw_value, refuse,
    refuse_fields,
};
use value::{changed, flag, is_utc, member, moment};

mod create;
mod members;
mod value;
mod zone;

impl CodecWrite<Event> for IcalCodec {
    fn encode(base: Option<&Raw>, patch: &EventPatch) -> Result<Raw, Unsupported> {
        encode::<CalendarEvent>(base, &patch.0).map_err(|e| naming(e, || members(&patch.0)))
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
        encode::<CalendarTask>(base, &patch.0).map_err(|e| naming(e, || members(&patch.0)))
    }

    /// Everything but `hidden` (Google only), and the form and zone of the
    /// times of a task that has none.
    fn project(canonical: &CalendarTask) -> CalendarTask {
        let mut c = canonical.clone();
        c.hidden = false;
        if c.start.is_none() && c.due.is_none() {
            c.show_without_time = false;
            c.time_zone = None;
            c.time_zones.clear();
        }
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
    /// Sets the member `STATUS` maps to as a component without `STATUS` reads.
    fn without_status(m: &mut Map) -> Res<()>;
}

/// How the times of one component are written.
struct Form {
    /// Zone of the component's times.
    zone: Option<Zone>,
    /// Its zone is the base's, so effective times can be written as they are.
    same_zone: bool,
}

fn lift<T: Writable>(base: &T, current: &Raw) -> Res<PatchObject> {
    let current: T = super::decode(current).map_err(Unsupported::new)?;
    Ok(patch::diff(&obj(base)?, &obj(&current)?))
}

fn encode<T: Writable>(base: Option<&Raw>, patch: &PatchObject) -> Res<Raw> {
    let body = match base {
        Some(b) if b.media_type == MediaType::Calendar => b.body.clone(),
        Some(_) => return refuse("base is not an iCalendar object"),
        None => create::template::<T>(patch)?.into_bytes(),
    };
    let doc = Doc::<ICalendar>::parse(&body)?;
    let old: T = fold(&doc.ast).map_err(Unsupported::new)?;
    let old_json = obj(&old)?;
    let mut new_json = Value::Object(old_json.clone());
    patch::apply(&mut new_json, patch)?;
    let expected: T = serde_json::from_value(new_json)
        .map_err(|e| Unsupported::new(format!("patched item is invalid: {e}")))?;
    let mut new_json = obj(&expected)?;
    let raw = |body: Vec<u8>| Raw {
        media_type: MediaType::Calendar,
        body,
    };
    if new_json == old_json {
        return Ok(raw(body));
    }
    let (out, kept) = edit::<T>(&doc, &old_json, &new_json)
        .map_err(|e| naming(e, || differing(&old_json, &new_json)))?;
    // A restored exception keeps its own SEQUENCE.
    for (key, sequence) in kept {
        if let Some(Value::Object(o)) = new_json
            .get_mut("recurrenceOverrides")
            .and_then(|m| m.get_mut(&key))
        {
            o.insert("sequence".into(), sequence);
        }
    }
    let out = raw(out.into_bytes());
    let got: T = super::decode(&out)
        .map_err(|e| naming(Unsupported::new(e), || differing(&old_json, &new_json)))?;
    let wrong = differing(&obj(&got)?, &new_json);
    if !wrong.is_empty() {
        return refuse_fields(
            wrong,
            "the patched body does not decode to the patched item",
        );
    }
    Ok(out)
}

/// The edited body, and the `SEQUENCE` of each restored exception by
/// override key.
fn edit<T: Writable>(
    doc: &Doc<ICalendar>,
    old: &Map,
    new: &Map,
) -> Res<(String, Vec<(String, Value)>)> {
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
    let moved: Vec<String> = ["start", "due", "timeZone", "recurrenceRules"]
        .into_iter()
        .filter(|k| changed(old, new, k))
        .map(str::to_owned)
        .collect();
    if !moved.is_empty() && !(old_ov.is_empty() && exceptions.is_empty()) {
        // Overrides and EXDATEs are keyed by the old occurrence times.
        let mut fields = moved;
        fields.push("recurrenceOverrides".into());
        return refuse_fields(
            fields,
            "moving a series with overrides or excluded dates is not written",
        );
    }
    let master_comp = comp(parts[base].0)?;
    let mut master = doc.block(master_comp);
    edit_checked::<T>(&mut master, &base_form, old, new, "")?;

    let mut changes = Vec::new();
    let mut kept = Vec::new();
    let mut added: Vec<PLine<ICalendarEntry>> = Vec::new();
    let keys: BTreeSet<DateTime> = old_ov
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
                match (n, p.item.cancelled()) {
                    (None, _) => changes.push((range.0, range.1, Vec::new())),
                    (Some(_), false) if excluded(n) => {
                        changes.push((range.0, range.1, Vec::new()));
                        add_exdate = true;
                    }
                    (Some(_), true) if excluded(n) => {}
                    (Some(patch), true) => {
                        let mut b = doc.block(c);
                        b.put("STATUS", None)?;
                        let mut oe = own(&p.item)?;
                        T::without_status(&mut oe)?;
                        let mut ne = effective(new, n, at)?;
                        if !patch.contains_key("sequence")
                            && oe.get("sequence") != ne.get("sequence")
                        {
                            let sequence = oe.get("sequence").cloned().unwrap_or(Value::Null);
                            ne.insert("sequence".into(), sequence.clone());
                            kept.push((key(at)?, sequence));
                        }
                        edit_checked::<T>(&mut b, &form(&p.zone), &oe, &ne, &field)?;
                        changes.push((range.0, range.1, b.lines));
                    }
                    (Some(_), false) => {
                        let (oe, ne) = (effective(old, o, at)?, effective(new, n, at)?);
                        if oe != ne {
                            let mut b = doc.block(c);
                            edit_checked::<T>(&mut b, &form(&p.zone), &oe, &ne, &field)?;
                            changes.push((range.0, range.1, b.lines));
                        }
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
            let Some(ds) = master.first("DTSTART") else {
                return refuse_fields(vec![field], "the master has no DTSTART to exclude from");
            };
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
    if let Some((begin, end, lines)) = zone::regenerated(doc, master_comp, T::TEMPLATE.1, old, new)?
    {
        let lines = lines.into_iter().map(|text| PLine {
            text,
            orig: None,
            own: true,
            entry: None,
        });
        changes.push((begin, end + 1, lines.collect()));
    }
    Ok((doc.render(changes)?, kept))
}

/// `edit` after checking that only writable members differ; a refusal
/// names its members under `prefix` (an override's pointer).
fn edit_checked<T: Writable>(
    b: &mut Block<ICalendarEntry>,
    f: &Form,
    old: &Map,
    new: &Map,
    prefix: &str,
) -> Res<()> {
    let under = |k: &str| {
        if prefix.is_empty() {
            k.to_owned()
        } else {
            format!("{prefix}/{k}")
        }
    };
    let differ: BTreeSet<&String> = old
        .keys()
        .chain(new.keys())
        .filter(|k| old.get(*k) != new.get(*k) && *k != "recurrenceOverrides")
        .collect();
    let unwritable: Vec<String> = differ
        .iter()
        .filter(|k| !T::FIELDS.contains(&k.as_str()))
        .map(|k| under(k))
        .collect();
    if !unwritable.is_empty() {
        return refuse_fields(unwritable, "not written to iCalendar");
    }
    T::edit(b, f, old, new).map_err(|mut e| {
        e.fields = e.fields.iter().map(|k| under(k)).collect();
        naming(e, || differ.iter().map(|k| under(k)).collect())
    })
}

fn key(at: DateTime) -> Res<String> {
    match serde_json::to_value(at) {
        Ok(Value::String(s)) => Ok(s),
        _ => refuse("bad recurrence id"),
    }
}

fn overrides(item: &Map) -> Res<BTreeMap<DateTime, Map>> {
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

/// The members of exception `item` an override can patch.
fn own<T: Writable>(item: &T) -> Res<Map> {
    let mut m = obj(item)?;
    m.retain(|k, _| !NOT_PATCHED.contains(&k.as_str()));
    Ok(m)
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
            return refuse_fields(
                vec![format!("recurrenceOverrides/{}", key(at)?)],
                "EXDATE values do not match calcard",
            );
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
    let field = format!("recurrenceOverrides/{}", key(at)?);
    refuse_fields(vec![field], "no EXDATE value for the override")
}
