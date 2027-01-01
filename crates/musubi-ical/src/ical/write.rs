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

use std::collections::BTreeMap;

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::series::RULES;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use serde::de::DeserializeOwned;

use super::{
    CalendarEvent, CalendarTask, Cx, DateTime, Event, HashMap, ICalendarValue, IcalCodec, Item,
    MediaType, NOT_PATCHED, Part, PatchObject, Raw, Task, Value, Zone, fold, local_in, parts,
};
use crate::patch::{
    self, Block, Doc, Map, Res, differing, members, naming, obj, refuse, refuse_fields,
};
use value::changed;

mod create;
mod custom_zone;
mod in_place;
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

/// The expected effort of a task, `DURATION` of a VTODO.
const DURATION: &str = "estimatedDuration";

/// The pointers of `due` and the effort where `patched` makes or changes a
/// pair of them (RFC 5545 3.6.2: a VTODO holds DUE or DURATION, not both):
/// on the series, or on one occurrence that is not excluded, with its
/// override's values over the series'. A pair another client wrote may stay.
fn paired(read: &Map, patched: &Map) -> Option<Vec<String>> {
    const DUE: &str = "due";
    const OVERRIDES: &str = "recurrenceOverrides";
    let own = |m: &Map, at: Option<&str>| m.get(OVERRIDES)?.get(at?)?.as_object().cloned();
    // `k` of the occurrence at `at`, or of the series: the override's value
    // when it names `k` (`null` removes it), else the series'.
    let of = |m: &Map, at: Option<&str>, k: &str| match own(m, at).and_then(|o| o.get(k).cloned()) {
        Some(v) => (!v.is_null()).then_some(v),
        None => m.get(k).cloned(),
    };
    let excluded =
        |at| own(patched, at).is_some_and(|o| o.get("excluded") == Some(&Value::Bool(true)));
    let occurrences = patched.get(OVERRIDES).and_then(Value::as_object);
    let occurrences = occurrences
        .into_iter()
        .flat_map(|o| o.keys().map(|k| Some(k.as_str())));
    for at in std::iter::once(None).chain(occurrences) {
        let both = of(patched, at, DUE).is_some() && of(patched, at, DURATION).is_some();
        let set = |k| of(read, at, k) != of(patched, at, k);
        if both && (set(DUE) || set(DURATION)) && !excluded(at) {
            let named = |k: &str| match at {
                Some(at) => format!("{OVERRIDES}/{at}/{k}"),
                None => k.to_owned(),
            };
            return Some(vec![named(DUE), named(DURATION)]);
        }
    }
    None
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
    if let Some(fields) = paired(&read, &patched) {
        return refuse_fields(fields, "a VTODO holds DUE or DURATION, not both");
    }
    // What the object does not store may stay as it is, never be set or changed.
    let (old, before) = old.project();
    let (expected, lost) = expected.project();
    // Nor a zone the item leaves: all its times are written again.
    let left = |f: &String| f == "timeZone" && !lost.changed.contains(f);
    let zone_left = before.changed.iter().any(left) && read.get(ZONE) != patched.get(ZONE);
    let mut before = before;
    // A pair of DUE and DURATION is judged above: a patch may undo it.
    before.changed.retain(|f| !left(f) && f != DURATION);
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
    let (out, kept) = in_place::edit::<T>(doc, old, &new, named)
        .map_err(|e| naming(e, || differing(old, &new)))?;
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
