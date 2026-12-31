//! What an iCalendar object stores of a canonical event or task:
//! [`CodecWrite::project`] of [`IcalCodec`](super::IcalCodec).
//!
//! The result is the form [`super::decode`] reads back, so `encode` writes
//! any projection: one `LOCATION`, alerts keyed by the position of their
//! `VALARM`, participants keyed by their lowercase address, one role each,
//! lengths counted between the two instants, overrides as the top-level
//! members an exception component changes. Next to it comes the list of
//! what was dropped or changed in value, as JSON pointers: `encode` refuses
//! a patch that sets one of them. Not listed, and so accepted without a
//! refusal: `useDefaultAlerts` and a task's `hidden` (Google's own, no
//! iCalendar property), keys of maps, and the unit of a length.
//!
//! [`CodecWrite::project`]: musubi_model::write::CodecWrite::project

use musubi_model::series::{Occurrences, occurrences_of};
use std::collections::BTreeMap;

use calcard::icalendar::{ICalendar, ICalendarComponentType, ICalendarProperty};
use jiff::civil::{DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Unit};
use musubi_model::event::{
    Alert, AlertAction, Duration, EventStatus, Link, Location, Participant, ParticipantRole,
    ParticipationStatus, PatchObject, RecurrenceRule, VirtualLocation, by_position,
};
use musubi_model::patch::{self, Lost, Map};
use musubi_model::task::TaskProgress;
use musubi_model::{CalendarEvent, CalendarTask};
use serde_json::Value;

use super::{NOT_PATCHED, uri};
use crate::patch::{parameter_text, stored_text};

/// One step of a JSON pointer.
fn step(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn object<T: serde::Serialize>(t: &T) -> Map {
    match serde_json::to_value(t) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Rules as an `RRULE` line reads back: calcard's order and spelling of the
/// parts. Text that is no rule value (a line break, a blank) is dropped.
fn rules(rules: &mut Vec<RecurrenceRule>, field: &str, lost: &mut Lost) {
    let before = rules.len();
    rules.retain(|r| {
        !r.0.is_empty()
            && r.0
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"=;,:+-".contains(&c))
    });
    if rules.len() != before {
        lost.change(field);
    }
    for r in rules {
        let body = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nRRULE:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            r.0
        );
        let read = ICalendar::parse(&body).ok().and_then(|cal| {
            let c = cal
                .components
                .iter()
                .find(|c| c.component_type == ICalendarComponentType::VEvent)?;
            super::rules(c, &ICalendarProperty::Rrule).pop()
        });
        if let Some(read) = read {
            *r = read;
        }
    }
}

/// The one `LOCATION`, under the key it is read with.
fn locations(l: &mut BTreeMap<String, Location>, lost: &mut Lost) {
    let mut named = std::mem::take(l)
        .into_values()
        .filter(|l| !l.name.is_empty());
    l.extend(named.next().map(|l| ("location".to_owned(), l)));
    if named.next().is_some() {
        lost.change("locations".to_owned());
    }
}

/// `CONFERENCE` lines in the order of the ids, each address once.
fn conferences(l: &mut BTreeMap<String, VirtualLocation>, lost: &mut Lost) {
    let mut all: Vec<_> = std::mem::take(l).into_iter().collect();
    all.sort_by(|a, b| alert_order(&a.0).cmp(&alert_order(&b.0)));
    let given = all.len();
    let mut seen = Vec::new();
    for (_, v) in all {
        if uri(&v.uri) && !seen.contains(&v.uri) {
            seen.push(v.uri);
        }
    }
    if seen.len() != given {
        lost.change("virtualLocations");
    }
    *l = by_position(seen, VirtualLocation::new);
}

/// The one `URL`: the first link by id that is an address.
fn link(l: &mut BTreeMap<String, Link>, lost: &mut Lost) {
    let mut all: Vec<_> = std::mem::take(l).into_iter().collect();
    all.sort_by(|a, b| alert_order(&a.0).cmp(&alert_order(&b.0)));
    if all.len() > 1 || all.iter().any(|(_, v)| !uri(&v.href)) {
        lost.change("links");
    }
    let first = all.into_iter().map(|(_, v)| v.href).find(|h| uri(h));
    *l = by_position(first, Link::new);
}

/// The order of alert keys: numbers by value (the decoder's keys are
/// positions, and `10` comes after `9`), then any other key.
pub(super) fn alert_order(key: &str) -> (bool, u64, &str) {
    match key.parse::<u64>() {
        Ok(n) => (false, n, ""),
        Err(_) => (true, 0, key),
    }
}

/// `VALARM`s by position. A new `EMAIL` alarm would need a recipient the
/// alert does not carry: it is shown instead.
fn alerts(a: &mut BTreeMap<String, Alert>, lost: &mut Lost) {
    let mut all: Vec<(String, Alert)> = std::mem::take(a).into_iter().collect();
    all.sort_by(|a, b| alert_order(&a.0).cmp(&alert_order(&b.0)));
    *a = all
        .into_iter()
        .enumerate()
        .map(|(i, (k, mut alert))| {
            if alert.action != AlertAction::Display {
                alert.action = AlertAction::Display;
                lost.change(format!("alerts/{}/action", step(&k)));
            }
            (format!("{}", i + 1), alert)
        })
        .collect();
}

/// The zone of an item's times as it is written: an IANA name, or a custom
/// zone (`/<TZID>`) whose rule is known, in the form its VTIMEZONE reads
/// back in. Any other custom zone has no VTIMEZONE to write: its times are
/// kept as floating wall times.
fn zones(zone: &mut Option<String>, custom: &mut BTreeMap<String, String>, lost: &mut Lost) {
    let rule = zone.as_ref().and_then(|z| custom.remove(z));
    custom.clear();
    let Some(name) = zone.clone().filter(|z| z.starts_with('/')) else {
        return;
    };
    match rule.as_deref().and_then(crate::tz::Posix::parse) {
        Some(p) if name.len() > 1 => {
            custom.insert(name, p.text());
        }
        _ => {
            *zone = None;
            lost.change("timeZone");
        }
    }
}

/// The zone `name` of an item with the custom zones `custom`.
fn zone(name: Option<&str>, custom: &BTreeMap<String, String>) -> Option<TimeZone> {
    let name = name?;
    match custom.get(name) {
        Some(posix) => TimeZone::posix(posix).ok(),
        None => TimeZone::get(name).ok(),
    }
}

/// The length from `start` as a DTEND reads back: days between dates, else
/// hours between the two instants (wall times when the zone is unknown).
fn length(start: DateTime, d: Span, date: bool, tz: Option<&TimeZone>) -> Option<Span> {
    let s = if date {
        let end = start.checked_add(d).ok()?;
        Span::new().days(start.date().until((Unit::Day, end.date())).ok()?.get_days())
    } else if let Some(tz) = tz {
        let begin = start.to_zoned(tz.clone()).ok()?;
        begin
            .until((Unit::Hour, &begin.checked_add(d).ok()?))
            .ok()?
    } else {
        start.until((Unit::Hour, start.checked_add(d).ok()?)).ok()?
    };
    Some(if s.is_negative() { Span::new() } else { s })
}

/// One `ATTENDEE` per address and the `ORGANIZER`. What is held in another
/// form is named by its own pointer (`…/name`, `…/roles`), so a reply of a
/// participant whose name nobody edits is no loss.
fn participants(c: &mut CalendarEvent, lost: &mut Lost) {
    let mut out: BTreeMap<String, Participant> = BTreeMap::new();
    let mut owner = false;
    for (k, mut p) in std::mem::take(&mut c.participants) {
        let field = format!("participants/{}", step(&k));
        p.roles.retain(|_, on| *on);
        if let Some(given) = p.name.take() {
            let held = parameter_text(&given, false);
            if held != given {
                lost.change(format!("{field}/name"));
            }
            p.name = Some(held).filter(|n| !n.is_empty());
        }
        p.email = p.email.take().filter(|e| !e.is_empty());
        // Without an address the key is the calendar address (a URI).
        let key = match &p.email {
            Some(e) => e.to_ascii_lowercase(),
            None if k.contains(':') && !k.to_ascii_lowercase().starts_with("mailto:") => k,
            None => {
                lost.drop(field);
                continue;
            }
        };
        let owns = p.roles.remove(&ParticipantRole::Owner).is_some();
        // One `ROLE` per line.
        let role = [
            ParticipantRole::Chair,
            ParticipantRole::Optional,
            ParticipantRole::Informational,
            ParticipantRole::Attendee,
        ]
        .into_iter()
        .find(|r| p.roles.contains_key(r));
        // `CHAIR` and `OPT-PARTICIPANT` say `attendee` too, `NON-PARTICIPANT`
        // says the opposite (RFC 5545, 3.2.16).
        let attends = matches!(
            role,
            Some(ParticipantRole::Chair | ParticipantRole::Optional)
        );
        let said = |r: &ParticipantRole| {
            Some(r) == role.as_ref() || attends && *r == ParticipantRole::Attendee
        };
        let mut exact = p.roles.keys().all(said);
        p.roles = role.into_iter().map(|r| (r, true)).collect();
        if owns && !owner {
            owner = true;
            p.roles.insert(ParticipantRole::Owner, true);
            if role.is_none() {
                // An organizer without an ATTENDEE line has no reply to give.
                p.participation_status = ParticipationStatus::Accepted;
                p.expect_reply = false;
            }
        } else if owns {
            exact = false;
        }
        if p.roles.is_empty() {
            lost.drop(field);
            continue;
        }
        if !exact {
            lost.change(format!("{field}/roles"));
        }
        if out.contains_key(&key) {
            lost.drop(field);
            continue;
        }
        out.insert(key, p);
    }
    c.participants = out;
}

/// What a VEVENT stores of an event, and the pointers of what it does not.
pub(super) fn event(c: &CalendarEvent) -> (CalendarEvent, Lost) {
    let mut lost = Lost::default();
    let mut c = event_part(c, &mut lost);
    rules(&mut c.recurrence_rules, "recurrenceRules", &mut lost);
    rules(
        &mut c.excluded_recurrence_rules,
        "excludedRecurrenceRules",
        &mut lost,
    );
    let base = c.clone();
    let form = Form {
        date: c.show_without_time,
        cancelled: super::Item::cancelled(&base),
    };
    let rules = !(c.recurrence_rules.is_empty() && c.excluded_recurrence_rules.is_empty());
    let own = own_key(c.recurrence_id, rules, &c.recurrence_overrides);
    c.recurrence_overrides = overrides(&mut c.recurrence_overrides, form, &mut lost, |at, o| {
        let mut plain = base.clone();
        plain.recurrence_rules.clear();
        plain.excluded_recurrence_rules.clear();
        plain.recurrence_overrides.clear();
        plain.start = at;
        let before = object(&plain);
        let mut doc = Value::Object(before.clone());
        patch::apply(&mut doc, o).ok()?;
        let changed: CalendarEvent = serde_json::from_value(doc).ok()?;
        let mut dropped = Lost::default();
        let after = event_part(&changed, &mut dropped);
        if after.status == EventStatus::Cancelled && Some(at) != own {
            return Some((excluded(), true));
        }
        Some((super::diff(&before, &object(&after)), dropped.is_empty()))
    });
    (some_occurrences(c), lost)
}

/// The key of the item's own occurrence where it is one of some occurrences:
/// an override there that cancels it cancels its component in place, which
/// keeps its members.
fn own_key(
    rid: Option<DateTime>,
    rules: bool,
    overrides: &BTreeMap<DateTime, PatchObject>,
) -> Option<DateTime> {
    let shape = occurrences_of(rid.is_some(), rules, !overrides.is_empty());
    rid.filter(|_| shape == Occurrences::Some)
}

fn excluded() -> PatchObject {
    PatchObject::from_iter([("excluded".to_owned(), true.into())])
}

/// What the series says of all its overrides.
struct Form {
    /// It is keyed by dates.
    date: bool,
    /// It is cancelled, and every occurrence with it.
    cancelled: bool,
}

/// The overrides as a decode gives them: an excluded or added date as it is,
/// a changed occurrence through `changed` (its patch in the read form, and
/// whether that is all of it), keyed at midnight for dates. An added date of
/// a cancelled series is excluded: its component, if it has one, can only be
/// a cancelled one.
fn overrides(
    all: &mut BTreeMap<DateTime, PatchObject>,
    form: Form,
    lost: &mut Lost,
    changed: impl Fn(DateTime, &PatchObject) -> Option<(PatchObject, bool)>,
) -> BTreeMap<DateTime, PatchObject> {
    let mut out = BTreeMap::new();
    for (key, o) in std::mem::take(all) {
        let field = format!("recurrenceOverrides/{key}");
        let at = match form.date {
            true => key.date().to_datetime(Time::midnight()),
            false => key,
        };
        let gone = o.get("excluded") == Some(&Value::Bool(true));
        let p = if o.is_empty() {
            match form.cancelled {
                true => excluded(),
                false => o,
            }
        } else if gone {
            if o.len() > 1 {
                lost.change(field.clone());
            }
            excluded()
        } else {
            match changed(at, &o) {
                Some((mut p, exact)) => {
                    p.retain(|k, _| !NOT_PATCHED.contains(&k.as_str()));
                    if !exact {
                        lost.change(field.clone());
                    }
                    p
                }
                None => {
                    lost.drop(field);
                    continue;
                }
            }
        };
        if out.insert(at, p).is_some() || at != key {
            lost.change(field);
        }
    }
    out
}

/// [`event`] of one component: without the overrides.
fn event_part(c: &CalendarEvent, lost: &mut Lost) -> CalendarEvent {
    let mut c = c.clone();
    // Google only.
    c.use_default_alerts = false;
    locations(&mut c.locations, lost);
    conferences(&mut c.virtual_locations, lost);
    link(&mut c.links, lost);
    alerts(&mut c.alerts, lost);
    participants(&mut c, lost);
    if c.show_without_time {
        if c.time_zone.take().is_some() {
            lost.change("timeZone".to_owned());
        }
        if c.start.time() != Time::midnight() {
            c.start = c.start.date().to_datetime(Time::midnight());
            lost.change("start".to_owned());
        }
    }
    zones(&mut c.time_zone, &mut c.time_zones, lost);
    let tz = zone(c.time_zone.as_deref(), &c.time_zones);
    match length(c.start, c.duration.0, c.show_without_time, tz.as_ref()) {
        Some(s) => {
            let whole = !c.show_without_time
                || c.start.checked_add(c.duration.0).ok() == c.start.checked_add(s).ok();
            if !whole {
                lost.change("duration".to_owned());
            }
            c.duration = Duration(s);
        }
        None => lost.change("duration".to_owned()),
    }
    c
}

/// What a VTODO stores of a task, and the pointers of what it does not.
pub(super) fn task(c: &CalendarTask) -> (CalendarTask, Lost) {
    let mut lost = Lost::default();
    let mut c = c.clone();
    // Google only.
    c.hidden = false;
    locations(&mut c.locations, &mut lost);
    link(&mut c.links, &mut lost);
    alerts(&mut c.alerts, &mut lost);
    if c.start.or(c.due).is_none() {
        // The zone and the date form are those of the task's times.
        if c.time_zone.take().is_some() {
            lost.change("timeZone".to_owned());
        }
        c.show_without_time = false;
    }
    if c.show_without_time {
        if c.time_zone.take().is_some() {
            lost.change("timeZone".to_owned());
        }
        for (t, field) in [(&mut c.start, "start"), (&mut c.due, "due")] {
            if let Some(at) = t.filter(|at| at.time() != Time::midnight()) {
                *t = Some(at.date().to_datetime(Time::midnight()));
                lost.change(field.to_owned());
            }
        }
    }
    zones(&mut c.time_zone, &mut c.time_zones, &mut lost);
    if c.percent_complete.is_some_and(|p| p > 100) {
        c.percent_complete = Some(100);
        lost.change("percentComplete".to_owned());
    }
    if c.priority > 9 {
        c.priority = 0;
        lost.change("priority".to_owned());
    }
    c.keywords = std::mem::take(&mut c.keywords)
        .into_iter()
        .map(|k| stored_text(k.trim()))
        .filter(|k| !k.is_empty())
        .collect();
    c.related_to = c.related_to.take().filter(|r| !r.is_empty());
    rules(&mut c.recurrence_rules, "recurrenceRules", &mut lost);
    let base = c.clone();
    let form = Form {
        date: c.show_without_time,
        cancelled: super::Item::cancelled(&base),
    };
    let own = own_key(
        c.recurrence_id,
        !c.recurrence_rules.is_empty(),
        &c.recurrence_overrides,
    );
    c.recurrence_overrides = overrides(&mut c.recurrence_overrides, form, &mut lost, |at, o| {
        let mut plain = base.clone();
        plain.recurrence_rules.clear();
        plain.recurrence_overrides.clear();
        // An override starts at its key unless the patch says otherwise.
        plain.start = plain.start.map(|_| at);
        let before = object(&plain);
        let mut doc = Value::Object(before.clone());
        patch::apply(&mut doc, o).ok()?;
        let changed: CalendarTask = serde_json::from_value(doc).ok()?;
        if changed.progress == TaskProgress::Cancelled && Some(at) != own {
            return Some((excluded(), true));
        }
        Some((super::diff(&before, &object(&changed)), true))
    });
    (some_occurrences(c), lost)
}

/// An item of some occurrences only (a recurrence id in the item's zone, no
/// rule) in the form its body decodes to: the earliest live occurrence is
/// the base and every other one an override of it. An override at the
/// base's own key patches the first occurrence alone and is folded into
/// the base; a cancelled occurrence beside the base becomes an excluded
/// one. Nothing is lost: the occurrences stay as they are. With every
/// occurrence cancelled the earliest is the base, and the base excluded at
/// its own key is the base cancelled. Where the earliest is one the item
/// holds as excluded its members are not known and the item stays: a write
/// of it is refused, as its body would not read back as it.
fn some_occurrences<T>(c: T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned + super::Item,
{
    let m = object(&c);
    let rid = m.get("recurrenceId").and_then(Value::as_str);
    let Some(first) = rid.and_then(|r| r.parse::<DateTime>().ok()) else {
        return c;
    };
    let rules = m.get("recurrenceRules").and_then(Value::as_array);
    if rules.is_some_and(|r| !r.is_empty()) || m.get("recurrenceIdTimeZone") != m.get("timeZone") {
        return c;
    }
    let all: BTreeMap<DateTime, Map> = m
        .get("recurrenceOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_object()?.clone())))
        .collect();
    let gone = |o: &Map| {
        let mut full = o.clone();
        for k in ["uid", "recurrenceId", "recurrenceIdTimeZone"] {
            if let Some(v) = m.get(k) {
                full.insert(k.to_owned(), v.clone());
            }
        }
        serde_json::from_value::<T>(Value::Object(full)).is_ok_and(|t| t.cancelled())
    };
    let dropped = |o: &Map| o.get("excluded") == Some(&Value::Bool(true));
    let plain: Map = m
        .iter()
        .filter(|(k, _)| !NOT_PATCHED.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let at_key = |base: &Map, at: DateTime| {
        let mut m = base.clone();
        if m.contains_key("start") {
            m.insert("start".into(), stamp(at));
        }
        Value::Object(m)
    };
    // Each occurrence: its members, unless excluded, and whether it is live.
    let mut occurrences: BTreeMap<DateTime, (Option<Map>, bool)> = BTreeMap::new();
    for (&at, o) in all
        .iter()
        .chain((!all.contains_key(&first)).then_some((&first, &Map::new())))
    {
        // The base cancelled in place keeps its members.
        if dropped(o) && at != first {
            occurrences.insert(at, (None, false));
            continue;
        }
        let mut v = match at == first {
            true => Value::Object(plain.clone()),
            false => at_key(&plain, at),
        };
        let (member, value) = T::CANCELLED;
        match dropped(o) {
            true => drop(
                v.as_object_mut()
                    .map(|v| v.insert(member.into(), value.into())),
            ),
            false if patch::apply(&mut v, o).is_err() => return c,
            false => {}
        }
        let Value::Object(v) = v else {
            return c;
        };
        let live = !gone(&v);
        occurrences.insert(at, (Some(v), live));
    }
    let live = occurrences.iter().find(|(_, (_, live))| *live);
    let Some((&base_at, (Some(base), _))) = live.or(occurrences.iter().next()) else {
        return c;
    };
    if base_at == first && !all.contains_key(&first) {
        return c;
    }
    let mut out: Map = m
        .iter()
        .filter(|(k, _)| NOT_PATCHED.contains(&k.as_str()) && *k != "recurrenceOverrides")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.insert("recurrenceId".into(), stamp(base_at));
    out.extend(base.clone());
    let mut overrides = Map::new();
    for (at, o) in occurrences.iter().filter(|(at, _)| **at != base_at) {
        let p = match o {
            (_, false) | (None, _) => excluded(),
            (Some(o), true) => match at_key(base, *at) {
                Value::Object(b) => super::diff(&b, o),
                _ => return c,
            },
        };
        let Value::String(k) = stamp(*at) else {
            return c;
        };
        overrides.insert(k, serde_json::to_value(p).unwrap_or_default());
    }
    if !overrides.is_empty() {
        out.insert("recurrenceOverrides".into(), Value::Object(overrides));
    }
    serde_json::from_value(Value::Object(out)).unwrap_or(c)
}

/// A wall time as JSON.
fn stamp(at: DateTime) -> Value {
    serde_json::to_value(at).unwrap_or_default()
}
