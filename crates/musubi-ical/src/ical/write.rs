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
//! Another zone or date form, a task's first time and a series that moves
//! with its exceptions are not edits of single lines: the times are written
//! first ([`reframe::reframed`]), the exceptions keeping their components
//! with new recurrence ids, then the rest of the patch is an edit of that
//! body. A series moved by a patch that leaves its overrides keyed by the
//! old occurrence times is refused. What an iCalendar object does not
//! store of an item ([`super::project`]) is [`Unsupported`] when a patch
//! sets it, and so is any other change, naming its fields.

use std::collections::{BTreeMap, BTreeSet};

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::series::RULES;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use serde::de::DeserializeOwned;

use super::{
    CalendarEvent, CalendarTask, Cx, DateTime, Event, HashMap, ICalendarValue, IcalCodec, Item,
    MediaType, NOT_PATCHED, Part, PatchObject, Raw, Task, Value, Zone, fold, local_in, parts,
};
use crate::patch::{
    self, Block, Doc, Map, PLine, Res, differing, members, naming, obj, params, raw_value, refuse,
    refuse_fields,
};
use value::{changed, flag, is_utc, member, moment};

mod create;
mod custom_zone;
mod members;
mod occurrences;
mod reframe;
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

/// The member with the zone of an item's times.
const ZONE: &str = "timeZone";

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
        (alert_keys(self.read), alert_keys(self.patched))
    }
}

/// The keys of the alerts of `item`, in the order `project` numbers them.
fn alert_keys(item: &Map) -> Vec<String> {
    let alerts = item.get("alerts").and_then(Value::as_object);
    let mut keys: Vec<String> = alerts.into_iter().flat_map(Map::keys).cloned().collect();
    keys.sort_by(|a, b| super::project::alert_order(a).cmp(&super::project::alert_order(b)));
    keys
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
    // Nor a zone the item leaves: all its times are written again.
    let left = |f: &String| f == "timeZone" && !lost.changed.contains(f);
    let zone_left = before.changed.iter().any(left) && read.get(ZONE) != patched.get(ZONE);
    let mut before = before;
    before.changed.retain(|f| !left(f));
    let lost = lost.refused(&before, &read, &patched);
    if !lost.is_empty() {
        return refuse_fields(lost, "not stored in iCalendar");
    }
    let old_json = obj(&old)?;
    let new_json = obj(&expected)?;
    if new_json == old_json && !zone_left {
        return Ok(Raw {
            media_type: MediaType::Calendar,
            body,
        });
    }
    let named = Named {
        read: &read,
        patched: &patched,
    };
    let differs = |k: &str| changed(&old_json, &new_json, k);
    // By another rule an exception may be of another occurrence: an edit in
    // place, which knows it by its key, would write it anew and lose what no
    // member carries.
    let rekeyed = RULES.iter().any(|k| differs(k)) && rekeyed(&old_json, &new_json)?;
    let refused = match rekeyed {
        true => None,
        false => match written::<T>(&doc, &old_json, &new_json, named) {
            Ok(out) if !zone_left => return Ok(out),
            Ok(_) => Some(Unsupported::new("the item leaves a zone without a rule")),
            Err(e) => Some(e),
        },
    };
    // What an edit in place does not reach: another zone or date form, a
    // first time of a task, a series that moves with its exceptions. There
    // the times of the item are written first.
    // Also where the master's own time lines are in two zones.
    let two_forms = refused.as_ref().is_some_and(|e| {
        let excepted = |f: &String| f.starts_with("recurrenceOverrides/");
        e.reason == members::TWO_FORMS && !e.fields.iter().any(excepted)
    });
    let timeless = !old_json.contains_key("start") && !old_json.contains_key("due");
    let anew =
        zone_left || differs("timeZone") || differs("showWithoutTime") || two_forms || timeless;
    let moved = differs("start") || differs("due");
    let excepted = !overrides(&read)?.is_empty();
    if let Some(e) = refused.clone()
        && (base.is_none() || !(anew || (moved && excepted)))
    {
        return Err(e);
    }
    // A refusal to write the times says more than the first.
    let body = reframe::reframed::<T>(&doc, &old_json, &new_json, named, anew)?;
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
    again().map_err(|e| refused.unwrap_or(e))
}

/// An exception of `old` has no key in `new`, which has one at another.
fn rekeyed(old: &Map, new: &Map) -> Res<bool> {
    let (old, new) = (overrides(old)?, overrides(new)?);
    Ok(old.keys().any(|k| !new.contains_key(k)) && new.keys().any(|k| !old.contains_key(k)))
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
    let keys_at = |m: &Map, at: &str| -> Vec<String> {
        match musubi_model::patch::at(m, &format!("recurrenceOverrides/{at}/alerts")) {
            Some(own) => alert_keys(&Map::from_iter([("alerts".to_owned(), own.clone())])),
            None => alert_keys(m),
        }
    };
    let exception_form = |zone: &Option<Zone>, at: &str| Form {
        alerts: Some((keys_at(named.read, at), keys_at(named.patched, at))),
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
    let moved: Vec<String> = ["start", "due", "timeZone"]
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
            "the exceptions of a moved series are not at the times of the edit",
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
    let is_master = parts[base].1.rid.is_none();
    let (was, whole) = (cancelled::<T>(old)?, cancelled::<T>(new)?);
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
                // A component may hold lines no member carries: it goes only
                // when the patch says so of its own override, and in a
                // cancelled series only with its override.
                let named = named.names(&field);
                let goes = n.is_none() || (excluded(n) && !p.item.cancelled() && named && !whole);
                if goes && !named {
                    return refuse_fields(
                        vec![field],
                        "the patch does not name the occurrence whose component would go",
                    );
                }
                // A date line of the same occurrence says what became of it
                // once the component does not.
                let mut undated = |which| {
                    remove_date(&mut master, &mut cx, which, at, base_zone.as_ref(), new).map(drop)
                };
                match (n, p.item.cancelled()) {
                    (None, _) => {
                        undated(Dates::Excluded)?;
                        undated(Dates::Added)?;
                        changes.push((range.0, range.1, Vec::new()));
                    }
                    // The whole series is cancelled, and with it each
                    // exception without a status of its own.
                    (Some(_), false) if excluded(n) && !goes => {
                        let mut b = doc.block(c);
                        b.put("STATUS", Some("CANCELLED"))?;
                        changes.push((range.0, range.1, b.lines));
                    }
                    (Some(_), false) if excluded(n) => {
                        changes.push((range.0, range.1, Vec::new()));
                        add_exdate = true;
                    }
                    (Some(_), true) if excluded(n) => {}
                    (Some(patch), true) => {
                        undated(Dates::Excluded)?;
                        let mut b = doc.block(c);
                        b.put("STATUS", None)?;
                        let mut oe = own(p, &parts[base].1)?;
                        T::without_status(&mut oe)?;
                        let mut ne = effective(new, n, at)?;
                        if !patch.contains_key("sequence")
                            && oe.get("sequence") != ne.get("sequence")
                        {
                            let sequence = oe.get("sequence").cloned().unwrap_or(Value::Null);
                            ne.insert("sequence".into(), sequence.clone());
                            kept.push((key(at)?, sequence));
                        }
                        // Its override said nothing of its alerts.
                        let mut form = exception_form(&p.zone, &key(at)?);
                        form.alerts = form.alerts.map(|(_, now)| (alert_keys(&oe), now));
                        edit_checked::<T>(&mut b, &form, &oe, &ne, &field)?;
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
            // The series has another length, and with it an added date that
            // is written with its own (`VALUE=PERIOD`).
            None if o == n => {
                if added_date(n) && changed(old, new, "duration") {
                    let zone = base_zone.as_ref();
                    add_rdate =
                        remove_date(&mut master, &mut cx, Dates::AddedPeriods, at, zone, new)?;
                }
            }
            // The whole series is cancelled, and with it an added date.
            None if excluded(n) && !named.names(&field) => {}
            None => {
                add_exdate = excluded(n);
                add_rdate = added_date(n);
                add_component = n.is_some() && !add_exdate && !add_rdate;
                if let Some(o) = o {
                    let which = match excluded(Some(o)) {
                        true => Dates::Excluded,
                        false => Dates::Added,
                    };
                    // An added date with changes of its own is a period; its
                    // line stays next to the component that says more.
                    let stays = add_component && which == Dates::Added && !o.is_empty();
                    let zone = base_zone.as_ref();
                    let mut dated =
                        stays || remove_date(&mut master, &mut cx, which, at, zone, new)?;
                    // An added date of a cancelled series: only the status
                    // excluded it, and its own line is there for it.
                    if !dated && was && which == Dates::Excluded {
                        dated = n.is_some()
                            || remove_date(&mut master, &mut cx, Dates::Added, at, zone, new)?;
                        add_rdate = false;
                    }
                    if !dated {
                        return refuse_fields(vec![field], "no date line for the override");
                    }
                }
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

/// The whole of `item` is cancelled.
fn cancelled<T: Writable>(item: &Map) -> Res<bool> {
    let item: T = serde_json::from_value(Value::Object(item.clone()))
        .map_err(|e| Unsupported::new(format!("patched item is invalid: {e}")))?;
    Ok(item.cancelled())
}

/// The override of an added date without changes.
fn added_date(o: Option<&Map>) -> bool {
    o.is_some_and(Map::is_empty)
}

fn excluded(o: Option<&Map>) -> bool {
    o.and_then(|m| m.get("excluded")) == Some(&Value::Bool(true))
}

/// The members of the exception `part` an override can patch, with its
/// times in the zone of the series `base`, as a decode reads them.
fn own<T: Writable>(part: &Part<T>, base: &Part<T>) -> Res<Map> {
    let mut item: T = serde_json::from_value(Value::Object(obj(&part.item)?))
        .map_err(|e| Unsupported::new(format!("{e}")))?;
    item.rebase(part.zone.as_ref(), base.zone.as_ref(), &base.item)
        .map_err(Unsupported::new)?;
    let mut m = obj(&item)?;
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

/// Which values of the date lines [`remove_date`] removes.
#[derive(Clone, Copy, PartialEq)]
enum Dates {
    Excluded,
    Added,
    /// Added with a length of their own (`VALUE=PERIOD`).
    AddedPeriods,
}

/// Removes the values `which` for `at`; `false` when there is none.
fn remove_date(
    b: &mut Block<ICalendarEntry>,
    cx: &mut Cx<'_>,
    which: Dates,
    at: DateTime,
    zone: Option<&Zone>,
    item: &Map,
) -> Res<bool> {
    let prop = match which {
        Dates::Excluded => "EXDATE",
        Dates::Added | Dates::AddedPeriods => "RDATE",
    };
    let mut removed = false;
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
        let mut names = Vec::new();
        for v in &e.values {
            let d = match v {
                ICalendarValue::PartialDateTime(d) if which != Dates::AddedPeriods => d.as_ref(),
                ICalendarValue::Period(
                    calcard::icalendar::ICalendarPeriod::Range { start, .. }
                    | calcard::icalendar::ICalendarPeriod::Duration { start, .. },
                ) => start,
                _ => {
                    names.push(false);
                    continue;
                }
            };
            let m = cx.read_moment(&e, d).map_err(Unsupported::new)?;
            let key = if m.date {
                m.local.date().to_datetime(start.time())
            } else {
                local_in(&m, zone).map_err(Unsupported::new)?
            };
            names.push(key == at);
        }
        if !names.contains(&true) {
            continue;
        }
        removed = true;
        let stays = |k: &usize| !names[*k];
        let rest: Vec<&str> = (0..raw.len()).filter(stays).map(|k| raw[k]).collect();
        if rest.is_empty() {
            b.remove(i);
            continue;
        }
        let rest = rest.join(",");
        b.set_value(i, &rest)?;
        // The line may lose another of its values.
        if let Some(e) = &mut b.lines[i].entry {
            let mut names = names.iter();
            e.values.retain(|_| names.next() == Some(&false));
        }
    }
    Ok(removed)
}
