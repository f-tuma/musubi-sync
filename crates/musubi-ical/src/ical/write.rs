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
//! | `participants` | one `ATTENDEE` line each (`CN`, `ROLE`, `PARTSTAT`, `RSVP`) and the owner's `ORGANIZER` |
//! | `alerts` | `VALARM`s by position: a changed `TRIGGER`, a removed or a new component |
//! | `recurrenceRules`, `excludedRecurrenceRules` | `RRULE`, `EXRULE` |
//! | `relatedTo` (tasks) | the parent's `RELATED-TO` |
//! | `created`, `updated`, `sequence` | `CREATED`, `LAST-MODIFIED`, `SEQUENCE` |
//!
//! An override that becomes `excluded` adds an `EXDATE` value (and removes
//! the exception component), an added date an `RDATE` value; dropping such
//! an override removes the value; a new override with changes adds an
//! exception component copied from the base (without its rules), and
//! dropping one removes the component. A cancelled exception that comes
//! back is edited in place: its `STATUS` goes, its other lines and its
//! `SEQUENCE` stay.
//!
//! Another zone or date form, a task's first time and a moved series whose
//! patch replaces its overrides are not edits of single lines: the master's
//! time lines are written anew ([`reframed`]) with the VTIMEZONE of the new
//! zone ([`zone`]), and the overrides are added again as for a create. A
//! moved series whose overrides stay as they were is refused: its
//! recurrence ids would no longer match. What an iCalendar object does not
//! store of an item ([`super::project`]) is [`Unsupported`] when a patch
//! sets it, and so is any other change, naming its fields.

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

    fn project(canonical: &CalendarEvent) -> CalendarEvent {
        super::project::event(canonical).0
    }

    fn lift(base: &CalendarEvent, current: &Raw) -> Result<EventPatch, Unsupported> {
        lift(&super::project::event(base).0, current).map(EventPatch)
    }
}

impl CodecWrite<Task> for IcalCodec {
    fn encode(base: Option<&Raw>, patch: &TaskPatch) -> Result<Raw, Unsupported> {
        encode::<CalendarTask>(base, &patch.0).map_err(|e| naming(e, || members(&patch.0)))
    }

    fn project(canonical: &CalendarTask) -> CalendarTask {
        super::project::task(canonical).0
    }

    fn lift(base: &CalendarTask, current: &Raw) -> Result<TaskPatch, Unsupported> {
        lift(&super::project::task(base).0, current).map(TaskPatch)
    }
}

/// What [`encode`] needs beyond [`Item`].
trait Writable: Item + DeserializeOwned {
    /// Members a patch may change on one component.
    const FIELDS: &'static [&'static str];
    /// Component name and the members written into the template of a create.
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]);
    /// The other properties that hold or hang on the item's times.
    const TIMED: &'static [&'static str];
    /// Edits `b` from the members `old` to `new` (only `FIELDS` differ).
    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()>;
    /// Sets the member `STATUS` maps to as a component without `STATUS` reads.
    fn without_status(m: &mut Map) -> Res<()>;
    /// What an iCalendar object stores of the item, and the pointers of
    /// what it does not ([`super::project`]).
    fn project(&self) -> (Self, musubi_model::patch::Lost);
}

/// How the times of one component are written.
struct Form {
    /// Zone of the component's times.
    zone: Option<Zone>,
    /// Its zone is the base's, so effective times can be written as they are.
    same_zone: bool,
    /// The keys of the item's alerts before and after the patch, each in
    /// the order `project` numbers them: an alert is its `VALARM` by key,
    /// whatever the others do. `None` for an exception, whose override
    /// replaces its alerts whole.
    alerts: Option<(Vec<String>, Vec<String>)>,
}

/// The item as read and as patched, before `project`: what the patch
/// names, by the keys the body has.
#[derive(Clone, Copy)]
struct Named<'a> {
    read: &'a Map,
    patched: &'a Map,
}

impl Named<'_> {
    /// The patch changes the value at `pointer`.
    fn names(&self, pointer: &str) -> bool {
        musubi_model::patch::at(self.read, pointer)
            != musubi_model::patch::at(self.patched, pointer)
    }

    fn alert_keys(&self) -> (Vec<String>, Vec<String>) {
        let keys = |m: &Map| {
            let mut keys: Vec<String> = m
                .get("alerts")
                .and_then(Value::as_object)
                .map(|a| a.keys().cloned().collect())
                .unwrap_or_default();
            keys.sort_by(|a, b| {
                super::project::alert_order(a).cmp(&super::project::alert_order(b))
            });
            keys
        };
        (keys(self.read), keys(self.patched))
    }
}

fn lift<T: Writable>(base: &T, current: &Raw) -> Res<PatchObject> {
    let current: T = super::decode(current).map_err(Unsupported::new)?;
    Ok(patch::diff(&obj(base)?, &obj(&current.project().0)?))
}

fn encode<T: Writable>(base: Option<&Raw>, patch: &PatchObject) -> Res<Raw> {
    let body = match base {
        Some(b) if b.media_type == MediaType::Calendar => b.body.clone(),
        Some(_) => return refuse("base is not an iCalendar object"),
        None => create::template::<T>(patch)?.into_bytes(),
    };
    let doc = Doc::<ICalendar>::parse(&body)?;
    let old: T = fold(&doc.ast).map_err(Unsupported::new)?;
    let read = obj(&old)?;
    let mut patched = Value::Object(read.clone());
    patch::apply(&mut patched, patch)?;
    let expected: T = serde_json::from_value(patched)
        .map_err(|e| Unsupported::new(format!("patched item is invalid: {e}")))?;
    let patched = obj(&expected)?;
    // What the object does not store may stay as it is, never be set or changed.
    let (old, before) = old.project();
    let (expected, lost) = expected.project();
    let lost = lost.refused(&before, &read, &patched);
    if !lost.is_empty() {
        return refuse_fields(lost, "not stored in iCalendar");
    }
    let old_json = obj(&old)?;
    let new_json = obj(&expected)?;
    if new_json == old_json {
        return Ok(Raw {
            media_type: MediaType::Calendar,
            body,
        });
    }
    let named = Named {
        read: &read,
        patched: &patched,
    };
    let refused = match written::<T>(&doc, &old_json, &new_json, named) {
        Ok(out) => return Ok(out),
        Err(e) => e,
    };
    // What an edit in place does not reach: another zone or date form, a
    // first time of a task, a moved series whose patch says what becomes of
    // its overrides. There the item's time lines are written anew. A moved
    // series whose overrides stay as they were is refused: they are keyed
    // by the old occurrence times.
    let differs = |k: &str| changed(&old_json, &new_json, k);
    let overrides = old_json.get("recurrenceOverrides");
    let moved = ["start", "due", "timeZone", "recurrenceRules"]
        .into_iter()
        .any(differs);
    // Also where the master's own time lines are in two zones.
    let two_forms = refused.reason == members::TWO_FORMS
        && !refused
            .fields
            .iter()
            .any(|f| f.starts_with("recurrenceOverrides/"));
    let frame = differs("timeZone") || differs("showWithoutTime") || two_forms;
    let timeless = !old_json.contains_key("start") && !old_json.contains_key("due");
    let stale = moved && overrides.is_some() && !differs("recurrenceOverrides");
    if base.is_none() || stale || !(frame || timeless || (moved && overrides.is_some())) {
        return Err(refused);
    }
    // A refusal to write the time lines anew says more than the first.
    let body = reframed::<T>(&doc, &new_json)?;
    let again = || -> Res<Raw> {
        let doc = Doc::<ICalendar>::parse(body.as_bytes())?;
        let old: T = fold(&doc.ast).map_err(Unsupported::new)?;
        let read = obj(&old)?;
        let named = Named {
            read: &read,
            patched: &patched,
        };
        written::<T>(&doc, &obj(&old.project().0)?, &new_json, named)
    };
    again().map_err(|_| refused)
}

/// The body of `doc` edited from `old` to `new`, accepted only when it
/// decodes to `new`.
fn written<T: Writable>(doc: &Doc<ICalendar>, old: &Map, new: &Map, named: Named) -> Res<Raw> {
    let mut new = new.clone();
    let (out, kept) =
        edit::<T>(doc, old, &new, named).map_err(|e| naming(e, || differing(old, &new)))?;
    // A restored exception keeps its own SEQUENCE.
    for (key, sequence) in kept {
        if let Some(Value::Object(o)) = new
            .get_mut("recurrenceOverrides")
            .and_then(|m| m.get_mut(&key))
        {
            o.insert("sequence".into(), sequence);
        }
    }
    let out = Raw {
        media_type: MediaType::Calendar,
        body: out.into_bytes(),
    };
    let got: T =
        super::decode(&out).map_err(|e| naming(Unsupported::new(e), || differing(old, &new)))?;
    let wrong = differing(&obj(&got.project().0)?, &new);
    if !wrong.is_empty() {
        return refuse_fields(
            wrong,
            "the patched body does not decode to the patched item",
        );
    }
    Ok(out)
}

/// The properties of an exception component a member carries whole.
const MODELLED: &[&str] = &[
    "UID",
    "DTSTAMP",
    "RECURRENCE-ID",
    "DTSTART",
    "DTEND",
    "DURATION",
    "DUE",
    "SUMMARY",
    "DESCRIPTION",
    "LOCATION",
    "STATUS",
    "TRANSP",
    "CLASS",
    "SEQUENCE",
    "CREATED",
    "LAST-MODIFIED",
    "COMPLETED",
    "PERCENT-COMPLETE",
    "PRIORITY",
    "CATEGORIES",
    "RELATED-TO",
];

/// Every one of `lines` (a component without its `BEGIN` and `END`) is
/// carried by a member: a property of [`MODELLED`], a participant's line
/// with the parameters `participants` writes, or an alarm as `alerts`
/// writes it. Anything else is the component's own: an attachment, another
/// client's property or parameter, an alarm with a recipient or a sound.
fn carried<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut alarm = false;
    lines.into_iter().all(|l| {
        let name = crate::patch::property_name(l);
        let params = || {
            crate::patch::head_parts(crate::patch::head(l))
                .into_iter()
                .skip(1)
                .map(|p| {
                    p.split('=')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_uppercase()
                })
                .collect::<Vec<_>>()
        };
        match (alarm, name.as_str()) {
            (false, "BEGIN") => {
                alarm = raw_value(l).trim().eq_ignore_ascii_case("VALARM");
                alarm
            }
            (true, "END") => {
                alarm = false;
                true
            }
            (true, "ACTION") => raw_value(l).trim().eq_ignore_ascii_case("DISPLAY"),
            (true, "TRIGGER" | "DESCRIPTION") => true,
            (true, _) => false,
            (false, "ATTENDEE" | "ORGANIZER") => params()
                .iter()
                .all(|p| ["CN", "ROLE", "PARTSTAT", "RSVP"].contains(&p.as_str())),
            (false, name) => MODELLED.contains(&name),
        }
    })
}

/// The body of `doc` with the master's times as `new` has them and nothing
/// that hangs on the old ones: its time lines are replaced by new ones in
/// the zone and form of `new`, its `EXDATE` and `RDATE` lines and its
/// exception components go (an edit from this body adds those of `new`
/// again, as copies of the master), and so does every VTIMEZONE but the one
/// of the new zone, which is added when missing. The master's other lines
/// stay as they are.
fn reframed<T: Writable>(doc: &Doc<ICalendar>, new: &Map) -> Res<String> {
    let mut cx = Cx {
        cal: &doc.ast,
        zones: HashMap::new(),
    };
    let (parts, base) = parts::<T>(&mut cx).map_err(Unsupported::new)?;
    if parts[base].1.rid.is_some() {
        return refuse("the item has no master component");
    }
    let comp = |ast: usize| {
        doc.comp_of_ast(ast)
            .ok_or_else(|| Unsupported::new("component not aligned"))
    };
    let mut changes = Vec::new();
    let base_zone = parts[base].1.zone.clone();
    for (j, (ast, p)) in parts.iter().enumerate() {
        if j == base {
            continue;
        }
        let c = &doc.comps[comp(*ast)?];
        // An exception that stays would come back as a copy of the master:
        // lines of its own that no member carries (an attachment, another
        // client's property) would be gone.
        let at = p.rid.as_ref().map(|r| local_in(r, base_zone.as_ref()));
        let stays = match at {
            Some(Ok(at)) => new
                .get("recurrenceOverrides")
                .and_then(|o| o.get(key(at).ok()?))
                .is_some(),
            _ => true,
        };
        let own = !carried(
            doc.lines[c.begin + 1..c.end]
                .iter()
                .map(|l| l.text.as_str()),
        );
        if stays && own {
            let field = at.and_then(Result::ok).and_then(|at| key(at).ok());
            return refuse_fields(
                vec![format!("recurrenceOverrides/{}", field.unwrap_or_default())],
                "the occurrence has lines of its own that a rewrite would lose",
            );
        }
        changes.push((c.begin, c.end + 1, Vec::new()));
    }
    let master_comp = comp(parts[base].0)?;
    let mut master = doc.block(master_comp);
    let times = T::TEMPLATE.1;
    for name in times.iter().map(|t| t.1).chain(T::TIMED.iter().copied()) {
        for i in master.all(name) {
            master.remove(i);
        }
    }
    let (date, zone) = (
        flag(new, "showWithoutTime"),
        crate::patch::str_of(new.get("timeZone")),
    );
    let mut tzid = None;
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(new, k)? {
            let (form, utc, id) = create::zone_form(zone, date, k)?;
            tzid = tzid.or(id);
            master.insert(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    let wanted = tzid.map(|z| z.strip_prefix('/').unwrap_or(z));
    let mut found = false;
    for c in doc.comps.iter().filter(|c| c.name == "VTIMEZONE") {
        let named = doc.lines[c.begin..=c.end].iter().any(|l| {
            crate::patch::head(&l.text).eq_ignore_ascii_case("TZID")
                && Some(raw_value(&l.text)) == wanted
        });
        if named && !found {
            found = true;
        } else {
            changes.push((c.begin, c.end + 1, Vec::new()));
        }
    }
    let mut lines = Vec::new();
    if let (Some(zone), false) = (tzid, found) {
        let fresh = zone::zone_lines(zone, new, times, None)?.unwrap_or_default();
        lines.extend(fresh.into_iter().map(|text| PLine {
            text,
            orig: None,
            own: true,
            entry: None,
        }));
    }
    lines.extend(master.lines);
    let m = &doc.comps[master_comp];
    changes.push((m.begin, m.end + 1, lines));
    doc.render(changes)
}

/// The edited body, and the `SEQUENCE` of each restored exception by
/// override key.
fn edit<T: Writable>(
    doc: &Doc<ICalendar>,
    old: &Map,
    new: &Map,
    named: Named,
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
        alerts: None,
    };
    // The alerts of an exception by key: its override's, else the base's.
    let alert_keys = |m: &Map, at: &str| -> Vec<String> {
        let own = musubi_model::patch::at(m, &format!("recurrenceOverrides/{at}/alerts"));
        let mut keys: Vec<String> = own
            .or_else(|| m.get("alerts"))
            .and_then(Value::as_object)
            .map(|a| a.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort_by(|a, b| super::project::alert_order(a).cmp(&super::project::alert_order(b)));
        keys
    };
    let exception_form = |zone: &Option<Zone>, at: &str| Form {
        alerts: Some((alert_keys(named.read, at), alert_keys(named.patched, at))),
        ..form(zone)
    };
    let base_form = Form {
        alerts: Some(named.alert_keys()),
        ..form(&base_zone)
    };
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
        let mut add_rdate = false;
        let mut add_component = false;
        match exceptions.get(&at) {
            Some(&j) => {
                let (ast, p) = &parts[j];
                let c = comp(*ast)?;
                let range = (doc.comps[c].begin, doc.comps[c].end + 1);
                // A component goes only when the patch says so of its own
                // override: it may hold lines no member carries.
                let goes = n.is_none() || (excluded(n) && !p.item.cancelled());
                if goes && !named.names(&field) {
                    return refuse_fields(
                        vec![field],
                        "the patch does not name the occurrence whose component would go",
                    );
                }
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
                        edit_checked::<T>(
                            &mut b,
                            &exception_form(&p.zone, &key(at)?),
                            &oe,
                            &ne,
                            &field,
                        )?;
                        changes.push((range.0, range.1, b.lines));
                    }
                    (Some(_), false) => {
                        let (oe, ne) = (effective(old, o, at)?, effective(new, n, at)?);
                        if oe != ne {
                            let mut b = doc.block(c);
                            edit_checked::<T>(
                                &mut b,
                                &exception_form(&p.zone, &key(at)?),
                                &oe,
                                &ne,
                                &field,
                            )?;
                            changes.push((range.0, range.1, b.lines));
                        }
                    }
                }
            }
            None if o == n => {}
            None => {
                match o {
                    Some(_) if excluded(o) => {
                        remove_date(&mut master, &mut cx, "EXDATE", at, base_zone.as_ref(), new)?;
                    }
                    Some(m) if m.is_empty() => {
                        remove_date(&mut master, &mut cx, "RDATE", at, base_zone.as_ref(), new)?;
                    }
                    Some(_) => {
                        return refuse_fields(vec![field], "the override has no component");
                    }
                    None => {}
                }
                add_exdate = excluded(n);
                add_rdate = n.is_some_and(Map::is_empty);
                add_component = n.is_some() && !add_exdate && !add_rdate;
            }
        }
        if (add_exdate || add_rdate || add_component) && !is_master {
            // shortcut: an item of exceptions only (an invitation to some occurrences)
            // has no rule to exclude from or copy; upgrade if such writes are needed.
            return refuse_fields(vec![field], "the item has no master component");
        }
        if add_exdate || add_rdate {
            // In the form of the time the series repeats from.
            let Some(ds) = master.first("DTSTART").or_else(|| master.first("DUE")) else {
                return refuse_fields(vec![field], "the master has no time to repeat from");
            };
            let name = if add_exdate { "EXDATE" } else { "RDATE" };
            let date = flag(new, "showWithoutTime");
            let line = master.text(ds);
            let value = moment(at, date, is_utc(line));
            let line = format!("{name}{}:{value}", params(line));
            match master.all(name).last() {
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
            // A copy of the master as written: its alarms are the item's
            // new ones, in order.
            let now = effective(new, n, at)?;
            let numbered = |m: &Map| -> Vec<String> {
                let n = m
                    .get("alerts")
                    .and_then(Value::as_object)
                    .map_or(0, Map::len);
                (1..=n).map(|k| format!("{k}")).collect()
            };
            let fresh = Form {
                alerts: Some((numbered(&copied), numbered(&now))),
                ..form(&base_zone)
            };
            edit_checked::<T>(&mut b, &fresh, &copied, &now, &field)?;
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

/// Removes the `EXDATE` or `RDATE` (`prop`) value for `at`.
fn remove_date(
    b: &mut Block<ICalendarEntry>,
    cx: &mut Cx<'_>,
    prop: &str,
    at: DateTime,
    zone: Option<&Zone>,
    item: &Map,
) -> Res<()> {
    let start: Option<DateTime> = member(item, "start")?;
    let start = start.or(member(item, "due")?).unwrap_or_default();
    for i in b.all(prop) {
        let Some(e) = b.lines[i].entry.clone() else {
            continue;
        };
        let raw: Vec<&str> = raw_value(b.text(i)).split(',').collect();
        if raw.len() != e.values.len() {
            return refuse_fields(
                vec![format!("recurrenceOverrides/{}", key(at)?)],
                "the dates do not match calcard",
            );
        }
        for (n, v) in e.values.iter().enumerate() {
            let d = match v {
                ICalendarValue::PartialDateTime(d) => d.as_ref(),
                ICalendarValue::Period(
                    calcard::icalendar::ICalendarPeriod::Range { start, .. }
                    | calcard::icalendar::ICalendarPeriod::Duration { start, .. },
                ) => start,
                _ => continue,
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
    refuse_fields(vec![field], "no date line for the override")
}
