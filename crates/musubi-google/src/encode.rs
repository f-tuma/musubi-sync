//! [`CodecWrite`] for Google Calendar events, Tasks tasks and People persons
//! (docs/plan/phase3.md K5).
//!
//! `encode` applies the patch to the decoded item, then edits only the
//! Google fields of the members that changed, in the JSON object it was
//! given; every other field (`conferenceData`, `extendedProperties`,
//! `memberships`, per-entry `metadata`, …) stays as it was. The result is
//! accepted only when it decodes back to exactly the patched item (outside
//! the members the server sets), so a mapping this module does not write is
//! [`Unsupported`] naming its members, never a silent loss.
//!
//! | kind | member | Google field |
//! | --- | --- | --- |
//! | event | `title`, `description`, `locations` (one) | `summary`, `description`, `location` |
//! | event | `start`, `timeZone`, `duration`, `showWithoutTime` | `start`, `end` (`date` or `dateTime` with `timeZone`) |
//! | event | `status`, `freeBusyStatus`, `privacy` | `status`, `transparency`, `visibility` |
//! | event | `recurrenceRules`, `excludedRecurrenceRules`, `recurrenceOverrides` (excluded or added dates) | `recurrence` |
//! | event | `recurrenceOverrides` (changed occurrences, update only) | the instance events, see [`INSTANCES`] |
//! | event | `participants` (attendees) | `attendees` (`email`, `displayName`, `responseStatus`, `optional`) |
//! | event | `alerts` (popup or e-mail before the start, whole minutes), `useDefaultAlerts` | `reminders` |
//! | event | `uid` (create only) | `extendedProperties.private["musubi.uid"]`; Google refuses `iCalUID` next to the client `id` and sets `<id>@google.com` |
//! | task | `title`, `description`, `due` (a date), `progress`, `progressUpdated` | `title`, `notes`, `due`, `status`, `completed` |
//! | contact | `name`, `nicknames`, `organizations`, `titles`, `emails`, `phones`, `addresses`, `links`, `notes`, birthdays | `names`, `nicknames`, `organizations`, `emailAddresses`, `phoneNumbers`, `addresses`, `urls`, `biographies`, `birthdays` |
//!
//! Members the server owns are neither written nor compared: an event's
//! `created`, `updated` and `sequence`; a task's `uid` (the server's id),
//! `updated` and `hidden`; a contact's `uid` (`resourceName`) and `updated`.
//! [`CodecWrite::project`] keeps what a client can store: an event without
//! its organizer (Google sets it) and with Google's keys and duration form,
//! a task with `showWithoutTime`, a contact without `pref` (People's
//! `metadata.primary` is output only).

use std::collections::BTreeSet;

use jiff::civil::{DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Unit, Zoned};
use musubi_model::contact::{AnniversaryKind, NameComponentKind};
use musubi_model::event::{
    AlertAction, AlertTrigger, Duration, EventStatus, FreeBusyStatus, ParticipantRole,
    ParticipationStatus, PatchObject, Privacy, RelativeTo,
};
use musubi_model::patch::{self, Map};
use musubi_model::remote::MediaType;
use musubi_model::task::TaskProgress;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch, Unsupported};
use musubi_model::{CalendarEvent, CalendarTask, Contact, ContactCard, Event, Raw, Task};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::codec::{UID_PROPERTY, UTC_NAME};
use crate::people::NAME_FIELDS;
use crate::{GoogleCodec, PeopleCodec, TasksCodec};

type Res<T> = Result<T, Unsupported>;

/// How one kind is encoded.
struct Spec<T> {
    decode: fn(&Raw) -> Result<T, String>,
    /// What a client can store: without the members the server sets
    /// (never written, never compared).
    project: fn(&T) -> T,
    /// Those members, which `project` leaves empty: never written, and out
    /// of the comparable view.
    server: &'static [&'static str],
    /// Field the server assigns on create (Tasks `id`, People
    /// `resourceName`), filled with a placeholder to decode a new body.
    assigned: Option<&'static str>,
    /// Writes the Google fields of the `changed` members of `new` into the
    /// raw object; `create` when there is no base.
    write: fn(&mut Map, &T, &BTreeSet<&str>, bool) -> Res<()>,
}

/// Member of an update body with the series' changed occurrences: a list of
/// `{id, recurrenceId, override, patch, before, after}`, where `id` is the
/// suffix of the instance event id (`<series id>_<id>`), `patch` its
/// `events.patch` body from the occurrence as the base series has it, and
/// `before`/`after` the comparable views of the occurrence unchanged and
/// changed. Never sent to Google: the writer patches each instance, then
/// the series.
pub(crate) const INSTANCES: &str = "musubi.instances";

const EVENT: Spec<CalendarEvent> = Spec {
    decode: decode_event,
    project: project_event,
    server: &["created", "updated", "sequence"],
    assigned: Some("id"),
    write: write_event,
};

const TASK: Spec<CalendarTask> = Spec {
    decode: crate::tasks::decode,
    project: project_task,
    server: &["uid", "updated", "hidden", "created", "sequence"],
    assigned: Some("id"),
    write: write_task,
};

const CONTACT: Spec<ContactCard> = Spec {
    decode: crate::people::decode,
    project: project_contact,
    server: &["uid", "updated"],
    assigned: Some("resourceName"),
    write: write_contact,
};

impl CodecWrite<Event> for GoogleCodec {
    fn encode(base: Option<&Raw>, patch: &EventPatch) -> Result<Raw, Unsupported> {
        encode(&EVENT, base, &patch.0)
    }

    fn project(canonical: &CalendarEvent) -> CalendarEvent {
        project_event(canonical)
    }

    fn lift(base: &CalendarEvent, current: &Raw) -> Result<EventPatch, Unsupported> {
        lift(&EVENT, base, current).map(EventPatch)
    }
}

impl CodecWrite<Task> for TasksCodec {
    fn encode(base: Option<&Raw>, patch: &TaskPatch) -> Result<Raw, Unsupported> {
        encode(&TASK, base, &patch.0)
    }

    fn project(canonical: &CalendarTask) -> CalendarTask {
        project_task(canonical)
    }

    fn lift(base: &CalendarTask, current: &Raw) -> Result<TaskPatch, Unsupported> {
        lift(&TASK, base, current).map(TaskPatch)
    }
}

impl CodecWrite<Contact> for PeopleCodec {
    fn encode(base: Option<&Raw>, patch: &ContactPatch) -> Result<Raw, Unsupported> {
        encode(&CONTACT, base, &patch.0)
    }

    fn project(canonical: &ContactCard) -> ContactCard {
        project_contact(canonical)
    }

    fn lift(base: &ContactCard, current: &Raw) -> Result<ContactPatch, Unsupported> {
        lift(&CONTACT, base, current).map(ContactPatch)
    }
}

/// Whether two task bodies hold the same task, apart from what the server
/// sets (`locate` of a Tasks create searches by content).
pub(crate) fn same_task(a: &Raw, b: &Raw) -> bool {
    match (json_object(a), json_object(b)) {
        (Ok(a), Ok(b)) => matches!((view(&TASK, &a), view(&TASK, &b)), (Ok(a), Ok(b)) if a == b),
        _ => false,
    }
}

fn refuse<T>(fields: Vec<String>, reason: &str) -> Res<T> {
    let mut u = Unsupported::new(reason);
    u.fields = fields;
    Err(u)
}

fn obj<T: Serialize>(t: &T) -> Res<Map> {
    match serde_json::to_value(t) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Unsupported::new("item is not a JSON object")),
    }
}

fn json_object(raw: &Raw) -> Res<Map> {
    if raw.media_type != MediaType::Json {
        return Err(Unsupported::new("base is not a Google JSON object"));
    }
    match serde_json::from_slice(&raw.body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Unsupported::new("base is not a JSON object")),
    }
}

fn to_raw(m: &Map) -> Raw {
    Raw {
        media_type: MediaType::Json,
        // A map of JSON values always serialises.
        body: serde_json::to_vec(m).unwrap_or_default(),
    }
}

/// The comparable view of a raw object: decoded, projected, without the
/// members the server sets.
fn view<T: Serialize>(spec: &Spec<T>, raw: &Map) -> Res<Map> {
    let mut raw = raw.clone();
    if let Some(f) = spec.assigned {
        raw.entry(f).or_insert_with(|| "new".into());
    }
    let item = (spec.decode)(&to_raw(&raw)).map_err(Unsupported::new)?;
    let mut out = obj(&(spec.project)(&item))?;
    for k in spec.server {
        out.remove(*k);
    }
    Ok(out)
}

fn differing(a: &Map, b: &Map) -> BTreeSet<String> {
    a.keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect()
}

fn encode<T: Serialize + DeserializeOwned>(
    spec: &Spec<T>,
    base: Option<&Raw>,
    p: &PatchObject,
) -> Res<Raw> {
    let (mut raw, old) = match base {
        Some(b) => {
            let raw = json_object(b)?;
            let old = obj(&(spec.decode)(b).map_err(Unsupported::new)?)?;
            (raw, old)
        }
        None => (Map::new(), Map::new()),
    };
    let mut doc = Value::Object(old);
    patch::apply(&mut doc, p)?;
    let new: T = serde_json::from_value(doc)
        .map_err(|e| Unsupported::new(format!("patched item is invalid: {e}")))?;
    let new = (spec.project)(&new);
    let mut want = obj(&new)?;
    for k in spec.server {
        want.remove(*k);
    }
    // A create starts from an empty object, as far as it decodes.
    let before = match base {
        Some(_) => view(spec, &raw)?,
        None => view(spec, &raw).unwrap_or_default(),
    };
    let changed = differing(&before, &want);
    if changed.is_empty()
        && let Some(b) = base
    {
        return Ok(b.clone());
    }
    let keys: BTreeSet<&str> = changed.iter().map(String::as_str).collect();
    (spec.write)(&mut raw, &new, &keys, base.is_none())?;
    let wrong = differing(&view(spec, &raw)?, &want);
    if !wrong.is_empty() {
        return refuse(
            wrong.into_iter().collect(),
            "the body does not decode to the patched item",
        );
    }
    Ok(to_raw(&raw))
}

fn lift<T: Serialize>(spec: &Spec<T>, base: &T, current: &Raw) -> Res<PatchObject> {
    let current = (spec.decode)(current).map_err(Unsupported::new)?;
    Ok(patch::diff(
        &obj(&(spec.project)(base))?,
        &obj(&(spec.project)(&current))?,
    ))
}

/// Sets a text field, or removes it when empty.
fn text(raw: &mut Map, field: &str, v: &str) {
    if v.is_empty() {
        raw.remove(field);
    } else {
        raw.insert(field.into(), v.into());
    }
}

/// Sets or removes (`None`) a field of a JSON object.
fn opt(o: &mut Value, field: &str, v: Option<Value>) {
    if let Some(o) = o.as_object_mut() {
        match v {
            Some(v) => o.insert(field.into(), v),
            None => o.remove(field),
        };
    }
}

/// Fails with `fields` collected so far, if any.
fn done(bad: Vec<String>, what: &str) -> Res<()> {
    if bad.is_empty() {
        Ok(())
    } else {
        refuse(bad, &format!("not written to {what}"))
    }
}

// ---------------------------------------------------------------- events

/// What Google stores of an event: no organizer-only participant and no
/// `Owner` role (the server sets the organizer), participants keyed by
/// e-mail, alerts by position (`1`…), the one location as `location`, a
/// floating timed event in `Etc/UTC`, and the duration as Google measures it
/// (days for all-day events, hours between the two instants otherwise).
fn project_event(c: &CalendarEvent) -> CalendarEvent {
    let mut c = c.clone();
    // Set by the server.
    (c.created, c.updated, c.sequence) = (None, None, 0);
    if c.locations.len() == 1 {
        c.locations = std::mem::take(&mut c.locations)
            .into_values()
            .map(|l| ("location".to_owned(), l))
            .collect();
    }
    c.alerts = std::mem::take(&mut c.alerts)
        .into_values()
        .enumerate()
        .map(|(i, a)| ((i + 1).to_string(), a))
        .collect();
    c.participants = std::mem::take(&mut c.participants)
        .into_iter()
        .filter(|(_, p)| {
            p.roles
                .iter()
                .any(|(r, on)| *on && *r != ParticipantRole::Owner)
        })
        .map(|(k, mut p)| {
            p.roles.remove(&ParticipantRole::Owner);
            // Google's `optional` attendee is one role, not two.
            if p.roles.get(&ParticipantRole::Optional) == Some(&true) {
                p.roles.remove(&ParticipantRole::Attendee);
            }
            p.expect_reply = false;
            (p.email.clone().unwrap_or(k), p)
        })
        .collect();
    if c.show_without_time {
        let day = c.start.date();
        if let Ok(days) = day
            .checked_add(c.duration.0)
            .and_then(|end| day.until((Unit::Day, end)))
        {
            c.duration = Duration(Span::new().days(days.get_days()));
        }
    } else {
        let name = c.time_zone.get_or_insert_with(|| UTC_NAME.to_owned());
        if let Ok(begin) = TimeZone::get(name).and_then(|tz| c.start.to_zoned(tz))
            && let Ok(span) = begin
                .checked_add(c.duration.0)
                .and_then(|end| begin.until((Unit::Hour, &end)))
        {
            c.duration = Duration(span);
        }
    }
    c
}

fn write_event(
    raw: &mut Map,
    e: &CalendarEvent,
    changed: &BTreeSet<&str>,
    create: bool,
) -> Res<()> {
    let mut bad = Vec::new();
    let (mut times, mut recurrence, mut reminders) = (create, false, false);
    // The series as Google has it: an instance starts from its occurrence.
    let old = changed.contains("recurrenceOverrides").then(|| raw.clone());
    for &k in changed {
        match k {
            "title" => text(raw, "summary", &e.title),
            "description" => text(raw, "description", &e.description),
            "locations" => match e.locations.values().collect::<Vec<_>>()[..] {
                [] => {
                    raw.remove("location");
                }
                [l] => {
                    raw.insert("location".into(), l.name.clone().into());
                }
                _ => bad.push(k.to_owned()),
            },
            "start" | "timeZone" | "duration" | "showWithoutTime" => times = true,
            "status" => {
                let v = match e.status {
                    EventStatus::Confirmed => "confirmed",
                    EventStatus::Tentative => "tentative",
                    // Cancelling a whole event is a delete; an occurrence is cancelled by status.
                    EventStatus::Cancelled if e.recurrence_id.is_some() => "cancelled",
                    _ => {
                        bad.push(k.to_owned());
                        continue;
                    }
                };
                raw.insert("status".into(), v.into());
            }
            "freeBusyStatus" => {
                let v = match e.free_busy_status {
                    FreeBusyStatus::Free => "transparent",
                    _ => "opaque",
                };
                raw.insert("transparency".into(), v.into());
            }
            "privacy" => {
                let now = raw.get("visibility").and_then(Value::as_str);
                let v = match (e.privacy, now) {
                    (Privacy::Public, Some(v @ ("public" | "default"))) => v.to_owned(),
                    (Privacy::Public, _) => "default".to_owned(),
                    (_, Some(v @ ("private" | "confidential"))) => v.to_owned(),
                    // Secret has no Google value; the check below refuses it.
                    _ => "private".to_owned(),
                };
                raw.insert("visibility".into(), v.into());
            }
            "recurrenceRules" | "excludedRecurrenceRules" | "recurrenceOverrides" => {
                recurrence = true;
            }
            "alerts" | "useDefaultAlerts" => reminders = true,
            "participants" => bad.extend(write_attendees(raw, e)),
            "uid" if create => {
                let ext = raw.entry("extendedProperties").or_insert_with(|| json!({}));
                ext["private"][UID_PROPERTY] = e.uid.clone().into();
            }
            _ => bad.push(k.to_owned()),
        }
    }
    if times {
        bad.extend(write_times(raw, e));
    }
    if reminders {
        bad.extend(write_reminders(raw, e));
    }
    // Last: a changed occurrence starts from the rest of the series as written.
    if recurrence {
        bad.extend(write_recurrence(raw, old.as_ref(), e));
    }
    done(bad, "Google Calendar")
}

/// `start` and `end`; the members that cannot be written, if any.
fn write_times(raw: &mut Map, e: &CalendarEvent) -> Vec<String> {
    let bad = || vec!["start".to_owned(), "duration".to_owned()];
    let (start, end) = if e.show_without_time {
        let day = e.start.date();
        let Ok(end) = day.checked_add(e.duration.0) else {
            return bad();
        };
        if e.start.time() != Time::midnight() {
            return bad();
        }
        (
            json!({ "date": day.to_string() }),
            json!({ "date": end.to_string() }),
        )
    } else {
        let name = e.time_zone.as_deref().unwrap_or(UTC_NAME);
        let Ok(tz) = TimeZone::get(name) else {
            return vec!["timeZone".to_owned()];
        };
        let Ok(begin) = e.start.to_zoned(tz) else {
            return bad();
        };
        let Ok(finish) = begin.checked_add(e.duration.0) else {
            return bad();
        };
        let at = |z: &Zoned| z.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string();
        (
            json!({ "dateTime": at(&begin), "timeZone": name }),
            json!({ "dateTime": at(&finish), "timeZone": name }),
        )
    };
    raw.insert("start".into(), start);
    raw.insert("end".into(), end);
    raw.remove("endTimeUnspecified");
    Vec::new()
}

/// `recurrence`: the rules, an `EXDATE` per excluded and an `RDATE` per added
/// occurrence. A changed occurrence is a separate Google event, the series'
/// instance: it goes to [`INSTANCES`] (an update only, with the base series
/// `old`; a create has no series to take the instance of yet).
fn write_recurrence(raw: &mut Map, old: Option<&Map>, e: &CalendarEvent) -> Vec<String> {
    let mut bad = Vec::new();
    let mut lines: Vec<Value> = Vec::new();
    let mut instances: Vec<Value> = Vec::new();
    for r in &e.recurrence_rules {
        lines.push(format!("RRULE:{}", r.0).into());
    }
    for r in &e.excluded_recurrence_rules {
        lines.push(format!("EXRULE:{}", r.0).into());
    }
    let zone = e.time_zone.as_deref().unwrap_or(UTC_NAME);
    for (at, o) in &e.recurrence_overrides {
        let name = if o.is_empty() {
            "RDATE"
        } else if o.len() == 1 && o.get("excluded") == Some(&Value::Bool(true)) {
            "EXDATE"
        } else {
            match old.and_then(|old| instance(old, raw, e, *at, o)) {
                Some(i) => instances.push(i),
                None => bad.push(format!("recurrenceOverrides/{at}")),
            }
            continue;
        };
        let line = if e.show_without_time {
            format!("{name};VALUE=DATE:{}", at.strftime("%Y%m%d"))
        } else {
            format!("{name};TZID={zone}:{}", at.strftime("%Y%m%dT%H%M%S"))
        };
        lines.push(line.into());
    }
    if lines.is_empty() {
        raw.remove("recurrence");
    } else {
        raw.insert("recurrence".into(), lines.into());
    }
    if instances.is_empty() {
        raw.remove(INSTANCES);
    } else {
        raw.insert(INSTANCES.into(), instances.into());
    }
    bad
}

/// The occurrence of the series `e` (written as `series`, `old` before the
/// write) at `at`, changed by `o`, as an [`INSTANCES`] entry. `None` when
/// the change cannot be written.
///
/// The changed body is checked like any event body ([`encode`]): it decodes
/// to the occurrence of `e` with `o` applied.
fn instance(
    old: &Map,
    series: &Map,
    e: &CalendarEvent,
    at: DateTime,
    o: &PatchObject,
) -> Option<Value> {
    // An instance has no rules of its own; `excluded` is a cancellation.
    if o.keys()
        .any(|k| k.starts_with("recurrence") || k.starts_with("excluded"))
    {
        return None;
    }
    let was = crate::codec::decode(&to_raw(old)).ok()?;
    let (before, suffix) = occurrence(old, &was, at)?;
    let (now, _) = occurrence(series, e, at)?;
    let after = json_object(&encode(&EVENT, Some(&to_raw(&now)), o).ok()?).ok()?;
    let patch = crate::write::changes(&before, &after);
    let (before, after) = (event_view(&before)?, event_view(&after)?);
    Some(json!({
        "id": suffix, "recurrenceId": at, "override": o, "patch": patch,
        "before": before, "after": after,
    }))
}

/// The unchanged occurrence of the series `e` (Google's `series`) at `at`,
/// as Google's instance event has it, and the suffix of its id: the
/// original start in UTC (`YYYYMMDDTHHMMSSZ`), or its day for an all-day
/// series (`YYYYMMDD`).
fn occurrence(series: &Map, e: &CalendarEvent, at: DateTime) -> Option<(Map, String)> {
    let mut one = e.clone();
    one.recurrence_rules.clear();
    one.excluded_recurrence_rules.clear();
    one.recurrence_overrides.clear();
    one.start = at;
    let mut t = series.clone();
    t.remove("recurrence");
    t.remove(INSTANCES);
    if !write_times(&mut t, &one).is_empty() {
        return None;
    }
    let suffix = if e.show_without_time {
        at.strftime("%Y%m%d").to_string()
    } else {
        let tz = TimeZone::get(e.time_zone.as_deref().unwrap_or(UTC_NAME)).ok()?;
        let utc = at.to_zoned(tz).ok()?.timestamp();
        utc.strftime("%Y%m%dT%H%M%SZ").to_string()
    };
    if let Some(id) = series.get("id").and_then(Value::as_str) {
        t.insert("id".into(), format!("{id}_{suffix}").into());
        t.insert("recurringEventId".into(), id.into());
    }
    t.insert("originalStartTime".into(), t.get("start")?.clone());
    Some((t, suffix))
}

/// The comparable view of an instance event body ([`INSTANCES`]' `before`
/// and `after`), without `uid`: an occurrence never changes it (it is the
/// series'), and an instance may lack the series' private `musubi.uid`.
pub(crate) fn event_view(raw: &Map) -> Option<Map> {
    let mut v = view(&EVENT, raw).ok()?;
    v.remove("uid");
    Some(v)
}

/// The changed occurrences of [`INSTANCES`] put back as overrides of the
/// series `e`: what the body writes, once the instances are patched.
fn with_instances(raw: &Raw, mut e: CalendarEvent) -> Result<CalendarEvent, String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        recurrence_id: DateTime,
        #[serde(rename = "override")]
        changed: PatchObject,
    }
    let Some(list) = json_object(raw).ok().and_then(|mut m| m.remove(INSTANCES)) else {
        return Ok(e);
    };
    let list: Vec<Entry> = serde_json::from_value(list).map_err(|e| format!("{INSTANCES}: {e}"))?;
    for i in list {
        e.recurrence_overrides.insert(i.recurrence_id, i.changed);
    }
    Ok(e)
}

/// An event body as `encode` reads it: Google's event, plus the changed
/// occurrences an update body carries in [`INSTANCES`].
fn decode_event(raw: &Raw) -> Result<CalendarEvent, String> {
    with_instances(raw, crate::codec::decode(raw)?)
}

/// `reminders`: Google keeps up to five popup or e-mail reminders before
/// the start, in whole minutes, and either the calendar's defaults or own ones.
fn write_reminders(raw: &mut Map, e: &CalendarEvent) -> Vec<String> {
    let old = raw
        .get("reminders")
        .and_then(|r| r.get("overrides"))
        .and_then(Value::as_array);
    // Decoding skips other methods (`sms`) and numbers alerts by position.
    if old
        .into_iter()
        .flatten()
        .any(|o| !matches!(o["method"].as_str(), Some("popup" | "email")))
    {
        return vec!["alerts".to_owned()];
    }
    let mut bad = Vec::new();
    let mut overrides = Vec::new();
    for (k, a) in &e.alerts {
        let method = match a.action {
            AlertAction::Display => "popup",
            AlertAction::Email => "email",
            _ => {
                bad.push(format!("alerts/{k}"));
                continue;
            }
        };
        match a.trigger {
            AlertTrigger::Offset {
                offset,
                relative_to: RelativeTo::Start,
            } if !offset.is_positive()
                && offset.subsec_nanos() == 0
                && offset.as_secs() % 60 == 0 =>
            {
                overrides.push(json!({ "method": method, "minutes": -offset.as_secs() / 60 }));
            }
            _ => bad.push(format!("alerts/{k}")),
        }
    }
    if overrides.len() > 5 || (e.use_default_alerts && !overrides.is_empty()) {
        bad.push("alerts".to_owned());
    }
    let mut r = json!({ "useDefault": e.use_default_alerts });
    if !overrides.is_empty() {
        r["overrides"] = overrides.into();
    }
    raw.insert("reminders".into(), r);
    bad
}

/// `attendees`, editing the entry of each e-mail in place.
fn write_attendees(raw: &mut Map, e: &CalendarEvent) -> Vec<String> {
    let old: Vec<Value> = raw
        .get("attendees")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut bad = Vec::new();
    let mut out = Vec::new();
    for (k, p) in &e.participants {
        let Some(email) = &p.email else {
            bad.push(format!("participants/{k}"));
            continue;
        };
        let status = match p.participation_status {
            ParticipationStatus::NeedsAction => "needsAction",
            ParticipationStatus::Accepted => "accepted",
            ParticipationStatus::Declined => "declined",
            ParticipationStatus::Tentative => "tentative",
            _ => {
                bad.push(format!("participants/{k}"));
                continue;
            }
        };
        let mut a = old
            .iter()
            .find(|a| {
                a["email"]
                    .as_str()
                    .is_some_and(|x| x.eq_ignore_ascii_case(email))
            })
            .cloned()
            .unwrap_or_else(|| json!({}));
        a["email"] = email.clone().into();
        a["responseStatus"] = status.into();
        opt(&mut a, "displayName", p.name.clone().map(Value::from));
        let optional = p.roles.get(&ParticipantRole::Optional) == Some(&true);
        opt(&mut a, "optional", optional.then_some(Value::Bool(true)));
        out.push(a);
    }
    if out.is_empty() {
        raw.remove("attendees");
    } else {
        raw.insert("attendees".into(), out.into());
    }
    bad
}

// ----------------------------------------------------------------- tasks

/// Google keeps only dates (`showWithoutTime`).
fn project_task(c: &CalendarTask) -> CalendarTask {
    let mut c = c.clone();
    c.show_without_time = true;
    // Set by the server: the id, the stamps, hiding of cleared tasks. The
    // `uid` stays a member (empty) so a create's patch decodes.
    c.uid.clear();
    (c.created, c.updated, c.sequence, c.hidden) = (None, None, 0, false);
    c
}

fn write_task(raw: &mut Map, t: &CalendarTask, changed: &BTreeSet<&str>, _: bool) -> Res<()> {
    let mut bad = Vec::new();
    for &k in changed {
        match k {
            "title" => {
                raw.insert("title".into(), t.title.clone().into());
            }
            "description" => text(raw, "notes", &t.description),
            "due" => match t.due {
                None => {
                    raw.remove("due");
                }
                Some(d) if d.time() == Time::midnight() => {
                    raw.insert("due".into(), format!("{}T00:00:00.000Z", d.date()).into());
                }
                Some(_) => bad.push(k.to_owned()),
            },
            "progress" => {
                let v = match t.progress {
                    TaskProgress::NeedsAction => "needsAction",
                    TaskProgress::Completed => "completed",
                    _ => {
                        bad.push(k.to_owned());
                        continue;
                    }
                };
                raw.insert("status".into(), v.into());
            }
            "progressUpdated" => match t.progress_updated {
                Some(at) => {
                    raw.insert("completed".into(), at.to_string().into());
                }
                None => {
                    raw.remove("completed");
                }
            },
            _ => bad.push(k.to_owned()),
        }
    }
    done(bad, "Google Tasks")
}

// -------------------------------------------------------------- contacts

/// People marks the primary entry itself (`metadata.primary`, output only):
/// `pref` is not stored.
fn project_contact(c: &ContactCard) -> ContactCard {
    let mut c = c.clone();
    // Set by the server (`resourceName`, `metadata.sources[].updateTime`).
    c.uid.clear();
    c.updated = None;
    c.emails.iter_mut().for_each(|e| e.pref = None);
    c.phones.iter_mut().for_each(|p| p.pref = None);
    c.addresses.iter_mut().for_each(|a| a.pref = None);
    c.links.iter_mut().for_each(|l| l.pref = None);
    // Each component has its own field, not a place in a list: they are put
    // in the order they decode in (stable, so repeated kinds keep theirs).
    if let Some(n) = &mut c.name {
        n.components.sort_by_key(|p| {
            NAME_FIELDS
                .iter()
                .position(|(k, _)| *k == p.kind)
                .unwrap_or(NAME_FIELDS.len())
        });
    }
    c
}

fn write_contact(raw: &mut Map, c: &ContactCard, changed: &BTreeSet<&str>, _: bool) -> Res<()> {
    let mut bad = Vec::new();
    let mut orgs = false;
    for &k in changed {
        match k {
            "name" => bad.extend(write_name(raw, c)),
            "nicknames" => {
                let items = c.nicknames.iter().map(|n| json!({ "value": n }));
                list(raw, "nicknames", items.collect(), Some("value"));
            }
            "organizations" | "titles" => orgs = true,
            "emails" => {
                let mut items = Vec::new();
                for (i, e) in c.emails.iter().enumerate() {
                    match google_type(&e.contexts, &[], e.label.as_deref()) {
                        Ok(t) => items.push(json!({ "value": e.address, "type": t })),
                        Err(()) => bad.push(format!("emails/{i}")),
                    }
                }
                list(raw, "emailAddresses", items, Some("value"));
            }
            "phones" => {
                let mut items = Vec::new();
                for (i, p) in c.phones.iter().enumerate() {
                    match google_type(&p.contexts, &p.features, p.label.as_deref()) {
                        Ok(t) => items.push(json!({ "value": p.number, "type": t })),
                        Err(()) => bad.push(format!("phones/{i}")),
                    }
                }
                list(raw, "phoneNumbers", items, Some("value"));
            }
            "addresses" => {
                let mut items = Vec::new();
                for (i, a) in c.addresses.iter().enumerate() {
                    match google_type(&a.contexts, &[], None) {
                        Ok(t) => items.push(json!({
                            "type": t,
                            "formattedValue": a.full,
                            "poBox": null,
                            "streetAddress": a.street,
                            "extendedAddress": null,
                            "city": a.locality,
                            "region": a.region,
                            "postalCode": a.postcode,
                            "country": a.country,
                        })),
                        Err(()) => bad.push(format!("addresses/{i}")),
                    }
                }
                list(raw, "addresses", items, None);
            }
            "links" => {
                let items = c
                    .links
                    .iter()
                    .map(|l| json!({ "value": l.uri, "type": l.label }));
                list(raw, "urls", items.collect(), Some("value"));
            }
            "notes" => {
                let items = c.notes.iter().map(|n| json!({ "value": n }));
                list(raw, "biographies", items.collect(), Some("value"));
            }
            "anniversaries" => {
                let mut items = Vec::new();
                for (i, a) in c.anniversaries.iter().enumerate() {
                    if a.kind != AnniversaryKind::Birth {
                        bad.push(format!("anniversaries/{i}"));
                        continue;
                    }
                    let mut date = json!({});
                    opt(&mut date, "year", a.date.year.map(Value::from));
                    opt(&mut date, "month", a.date.month.map(Value::from));
                    opt(&mut date, "day", a.date.day.map(Value::from));
                    items.push(json!({ "date": date }));
                }
                list(raw, "birthdays", items, None);
            }
            _ => bad.push(k.to_owned()),
        }
    }
    if orgs {
        let n = c.organizations.len().max(c.titles.len());
        let mut items = Vec::new();
        for i in 0..n {
            let org = c.organizations.get(i);
            if org.is_some_and(|o| o.units.len() > 1) {
                bad.push(format!("organizations/{i}"));
            }
            items.push(json!({
                "name": org.and_then(|o| o.name.clone()),
                "department": org.and_then(|o| o.units.first().cloned()),
                "title": c.titles.get(i),
            }));
        }
        list(raw, "organizations", items, None);
    }
    done(bad, "Google People")
}

/// The primary name (else the first) from `name`; other names stay.
fn write_name(raw: &mut Map, c: &ContactCard) -> Vec<String> {
    let mut names: Vec<Value> = raw
        .get("names")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(name) = &c.name else {
        raw.remove("names");
        return Vec::new();
    };
    let at = names
        .iter()
        .position(|n| n["metadata"]["primary"] == Value::Bool(true))
        .unwrap_or(0);
    if names.is_empty() {
        names.push(json!({}));
    }
    let n = &mut names[at];
    let mut bad = Vec::new();
    for (i, part) in name.components.iter().enumerate() {
        if matches!(
            part.kind,
            NameComponentKind::Surname2 | NameComponentKind::Generation
        ) {
            bad.push(format!("name/components/{i}"));
        }
    }
    for (kind, field) in NAME_FIELDS {
        let mut parts = name.components.iter().filter(|p| p.kind == kind);
        let first = parts.next().map(|p| Value::from(p.value.clone()));
        if parts.next().is_some() {
            bad.push("name/components".to_owned());
        }
        opt(n, field, first);
    }
    // shortcut: People derives `displayName` itself (output only); it is set
    // here so the body decodes to the patched name, and `unstructuredName`
    // carries it to Google. The response is the stored base, so Google's own
    // form wins after the write; refine if the two differ in practice.
    let full = name.full.clone().map(Value::from);
    opt(n, "displayName", full.clone());
    opt(n, "unstructuredName", full);
    raw.insert("names".into(), names.into());
    bad
}

/// Replaces the entries of a list field with `items`, each over the old
/// entry with the same `key` value (or at the same position), so the old
/// entry's other fields (`metadata`, `formattedType`, …) stay. `null` in an
/// item removes that field.
fn list(raw: &mut Map, field: &str, items: Vec<Value>, key: Option<&str>) {
    let old: Vec<Value> = raw
        .get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let out: Vec<Value> = items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let prev = match key {
                Some(k) => old.iter().find(|o| o.get(k) == item.get(k)),
                None => old.get(i),
            };
            let mut entry = prev.cloned().unwrap_or_else(|| json!({}));
            for (k, v) in item.as_object().into_iter().flatten() {
                opt(&mut entry, k, (!v.is_null()).then(|| v.clone()));
            }
            entry
        })
        .collect();
    if out.is_empty() {
        raw.remove(field);
    } else {
        raw.insert(field.into(), out.into());
    }
}

/// People `type` of an entry: the label, or `home`/`work` with `Mobile`,
/// `Fax` or `Pager` where Google has that type (the inverse of
/// `people::classify`).
fn google_type(contexts: &[String], features: &[String], label: Option<&str>) -> Result<Value, ()> {
    if let Some(l) = label {
        return if contexts.is_empty() && features.is_empty() {
            Ok(l.into())
        } else {
            Err(())
        };
    }
    let context = match contexts {
        [] => "",
        [c] if c == "private" => "home",
        [c] if c == "work" => "work",
        _ => return Err(()),
    };
    let feature = match features {
        [] => "",
        [f] if f == "cell" => "mobile",
        [f] if f == "fax" => "fax",
        [f] if f == "pager" => "pager",
        _ => return Err(()),
    };
    // Only Google's own types: `homeMobile` would be a custom label.
    Ok(match (context, feature) {
        ("", "") => Value::Null,
        (c, "") => c.into(),
        ("", f @ ("mobile" | "pager")) => f.into(),
        ("home", "fax") => "homeFax".into(),
        ("work", "fax") => "workFax".into(),
        ("work", "mobile") => "workMobile".into(),
        ("work", "pager") => "workPager".into(),
        _ => return Err(()),
    })
}
