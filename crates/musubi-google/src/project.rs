//! What Google stores of a canonical document: [`CodecWrite::project`] of
//! the three Google codecs.
//!
//! Each projection is total: a value Google has no field for is dropped or
//! replaced by the nearest one it stores (a second location, a reminder at
//! a fixed instant, a task's due time), so `encode` writes whatever is
//! left. Next to the projected document comes the list of what was dropped
//! or changed, as JSON pointers into the document: `encode` refuses a patch
//! that sets one of them, so a single placement loses nothing silently
//! (`unsupported`), while a projection diffed against another has nothing
//! to refuse.
//!
//! Not listed, so `encode` leaves them out without a refusal, because no
//! client can set them or because the form alone changes. The engine's check
//! at accept, not this list, refuses the edit that sets one Google loses:
//!
//! - the members the server sets: stamps, `sequence`, ids, a task's
//!   `hidden`, the organizer (an organizer-only participant and the `owner`
//!   role), and `expectReply` (Google asks every attendee);
//! - keys of maps: participants by e-mail, alerts by position, the one
//!   location as `location`;
//! - `pref` of e-mails, phones, addresses and links (People marks the
//!   primary entry itself) and the order of name components;
//! - a floating time, kept as wall time in `Etc/UTC`, and the unit of a
//!   duration.
//!
//! [`CodecWrite::project`]: musubi_model::write::CodecWrite::project

use std::collections::BTreeMap;

use jiff::civil::{DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Unit};
use musubi_model::contact::{
    Address, Anniversary, AnniversaryKind, CardKind, NameComponent, PartialDate,
};
use musubi_model::event::{
    Alert, AlertAction, AlertTrigger, Duration, EventStatus, ParticipantRole, ParticipationStatus,
    PatchObject, Privacy, RelativeTo,
};
use musubi_model::patch::{self, Lost, Map};
use musubi_model::task::TaskProgress;
use musubi_model::{CalendarEvent, CalendarTask, ContactCard};
use serde_json::Value;

use crate::codec::UTC_NAME;
use crate::people::NAME_FIELDS;

/// Google keeps at most five reminders, each at most four weeks before.
const MAX_ALERTS: usize = 5;
const MAX_ALERT_MINUTES: i64 = 40_320;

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

// ---------------------------------------------------------------- events

/// What Google stores of an event, and the pointers of what it does not:
///
/// - one location (the first); no address to join online nor a link, which
///   Google makes itself;
/// - an all-day event on whole days from midnight, at least one, without a
///   zone; a timed one in an IANA zone (a custom zone's times are moved to
///   `Etc/UTC`, a time in a daylight-saving gap to the time it stands for);
/// - `confirmed` or `tentative` (cancelling a whole event is a delete; an
///   occurrence may be cancelled), `public` or `private`;
/// - up to five reminders in whole minutes before the start, at most four
///   weeks: one relative to the end, or at a fixed instant of a single
///   event, is counted from the start, seconds round to the earlier minute,
///   one after the start is dropped; own reminders rule out the calendar's
///   defaults;
/// - attendees with an e-mail address, required or optional, in one of
///   Google's four reply states (`delegated` reads as no reply);
/// - changed occurrences as far as an occurrence of their own stores them.
pub(crate) fn event(c: &CalendarEvent) -> (CalendarEvent, Lost) {
    let mut lost = Lost::default();
    let mut c = single(c, &mut lost);
    let series = c.clone();
    c.recurrence_overrides = std::mem::take(&mut c.recurrence_overrides)
        .into_iter()
        .filter_map(|(at, o)| {
            let field = format!("recurrenceOverrides/{at}");
            let excluded = o.get("excluded") == Some(&Value::Bool(true));
            if o.is_empty() || (excluded && o.len() == 1) {
                return Some((at, o));
            }
            if excluded {
                // Cancelled wins over what else the override says.
                lost.change(field);
                let only = PatchObject::from_iter([("excluded".to_owned(), true.into())]);
                return Some((at, only));
            }
            match occurrence(&series, at, &o) {
                Some((p, exact)) if !p.is_empty() => {
                    if !exact {
                        lost.change(field);
                    }
                    Some((at, p))
                }
                // Nothing of the change is stored: the occurrence is the series'.
                _ => {
                    lost.drop(field);
                    None
                }
            }
        })
        .collect();
    (c, lost)
}

/// Members an occurrence takes from its series, never from an override.
const SERIES_ONLY: &[&str] = &[
    "uid",
    "recurrenceId",
    "recurrenceIdTimeZone",
    "recurrenceRules",
    "excludedRecurrenceRules",
    "recurrenceOverrides",
    "timeZone",
    "timeZones",
    "showWithoutTime",
];

/// The override `o` of the occurrence at `at` of the projected `series`, as
/// far as Google stores it, and whether that is all of it. `None` when `o`
/// does not apply to an event.
fn occurrence(
    series: &CalendarEvent,
    at: DateTime,
    o: &PatchObject,
) -> Option<(PatchObject, bool)> {
    let mut plain = series.clone();
    plain.recurrence_rules.clear();
    plain.excluded_recurrence_rules.clear();
    plain.recurrence_overrides.clear();
    plain.start = at;
    plain.recurrence_id = Some(at);
    let mut doc = Value::Object(object(&plain));
    patch::apply(&mut doc, o).ok()?;
    let changed: CalendarEvent = serde_json::from_value(doc).ok()?;
    let mut lost = Lost::default();
    let (before, after) = (
        single(&plain, &mut Lost::default()),
        single(&changed, &mut lost),
    );
    let mut p = patch::diff(&object(&before), &object(&after));
    let own = p.len();
    p.retain(|k, _| !SERIES_ONLY.contains(&k.split('/').next().unwrap_or_default()));
    let exact = lost.is_empty() && p.len() == own;
    Some((p, exact))
}

/// [`event`] without the changed occurrences.
fn single(c: &CalendarEvent, lost: &mut Lost) -> CalendarEvent {
    let mut c = c.clone();
    // Set by the server.
    (c.created, c.updated, c.sequence) = (None, None, 0);
    if !std::mem::take(&mut c.virtual_locations).is_empty() {
        lost.drop("virtualLocations");
    }
    if !std::mem::take(&mut c.links).is_empty() {
        lost.drop("links");
    }
    if c.locations.len() > 1 {
        lost.change("locations".to_owned());
    }
    c.locations = std::mem::take(&mut c.locations)
        .into_values()
        .take(1)
        .map(|l| ("location".to_owned(), l))
        .collect();
    times(&mut c, lost);
    if c.status == EventStatus::Cancelled && c.recurrence_id.is_none() {
        c.status = EventStatus::Confirmed;
        lost.change("status".to_owned());
    }
    if c.privacy == Privacy::Secret {
        c.privacy = Privacy::Private;
        lost.change("privacy".to_owned());
    }
    alerts(&mut c, lost);
    participants(&mut c, lost);
    c
}

/// Start, zone and length as Google keeps them; override keys move along.
/// The occurrence an exception is of stays the one it is, whatever the
/// exception's own date form.
fn times(c: &mut CalendarEvent, lost: &mut Lost) {
    let moved = |c: &mut CalendarEvent, f: &dyn Fn(DateTime) -> DateTime| {
        c.start = f(c.start);
        c.recurrence_overrides = std::mem::take(&mut c.recurrence_overrides)
            .into_iter()
            .map(|(at, mut o)| {
                if let Some(s) = o.get("start").and_then(|s| s.as_str()?.parse().ok()) {
                    o.insert("start".into(), f(s).to_string().into());
                }
                (f(at), o)
            })
            .collect();
    };
    let custom = std::mem::take(&mut c.time_zones);
    if c.show_without_time {
        if c.time_zone.take().is_some() {
            lost.change("timeZone".to_owned());
        }
        if c.start.time() != Time::midnight() {
            lost.change("start".to_owned());
        }
        let end = c.start.checked_add(c.duration.0).unwrap_or(c.start);
        moved(c, &|at| at.date().to_datetime(Time::midnight()));
        let whole = c.start.date().until((Unit::Day, end.date()));
        let mut days = whole.map_or(0, |s| s.get_days());
        if end.time() != Time::midnight() {
            days += 1;
        }
        let exact = Span::new().days(days.max(1));
        let same = c
            .start
            .checked_add(exact)
            .is_ok_and(|e| e == end && days >= 1);
        if !same {
            lost.change("duration".to_owned());
        }
        c.duration = Duration(exact);
        if !custom.is_empty() {
            lost.change("timeZones".to_owned());
        }
        return;
    }
    let name = c.time_zone.clone().unwrap_or_else(|| UTC_NAME.to_owned());
    let tz = match TimeZone::get(&name) {
        Ok(tz) => {
            if !custom.is_empty() {
                lost.change("timeZones".to_owned());
            }
            tz
        }
        Err(_) => {
            // A custom zone: the same instants in UTC, as far as its rule is
            // known; else the wall time.
            lost.change("timeZone".to_owned());
            if let Some(src) = custom.get(&name).and_then(|p| TimeZone::posix(p).ok()) {
                let utc = |at: DateTime| {
                    at.to_zoned(src.clone())
                        .map_or(at, |z| z.with_time_zone(TimeZone::UTC).datetime())
                };
                moved(c, &utc);
                c.recurrence_id = c.recurrence_id.map(utc);
            }
            c.recurrence_id_time_zone = c
                .recurrence_id_time_zone
                .take()
                .map(|_| UTC_NAME.to_owned());
            c.time_zone = Some(UTC_NAME.to_owned());
            TimeZone::UTC
        }
    };
    c.time_zone.get_or_insert(name);
    // A time the zone skips stands for the one after the gap.
    let real = |at: DateTime| at.to_zoned(tz.clone()).map_or(at, |z| z.datetime());
    for at in c
        .recurrence_overrides
        .keys()
        .filter(|at| real(**at) != **at)
    {
        lost.change(format!("recurrenceOverrides/{at}"));
    }
    c.recurrence_overrides = std::mem::take(&mut c.recurrence_overrides)
        .into_iter()
        .map(|(at, o)| (real(at), o))
        .collect();
    let Ok(begin) = c.start.to_zoned(tz.clone()) else {
        return;
    };
    if begin.datetime() != c.start {
        lost.change("start".to_owned());
        c.start = begin.datetime();
    }
    match begin
        .checked_add(c.duration.0)
        .and_then(|end| begin.until((Unit::Hour, &end)))
    {
        Ok(span) if !span.is_negative() => c.duration = Duration(span),
        _ => {
            lost.change("duration".to_owned());
            c.duration = Duration(Span::new());
        }
    }
}

/// Seconds from the start to the end of the projected event.
fn length(c: &CalendarEvent) -> Option<i64> {
    let d = c.duration.0;
    if c.show_without_time {
        return Some(i64::from(d.get_days()) * 86_400);
    }
    d.total(Unit::Second).ok().map(|s| s as i64)
}

fn alerts(c: &mut CalendarEvent, lost: &mut Lost) {
    let length = length(c);
    let once = c.recurrence_rules.is_empty() && c.recurrence_overrides.is_empty();
    let begin = c
        .time_zone
        .as_deref()
        .filter(|_| once && !c.show_without_time)
        .and_then(|z| TimeZone::get(z).ok())
        .and_then(|tz| c.start.to_zoned(tz).ok())
        .map(|z| z.timestamp());
    let mut kept = Vec::new();
    // Numbers by value: the decoder's keys are positions, and `10` comes
    // after `9`.
    let mut all: Vec<(String, Alert)> = std::mem::take(&mut c.alerts).into_iter().collect();
    all.sort_by_key(|(k, _)| (k.parse::<u64>().is_err(), k.parse::<u64>().unwrap_or(0)));
    for (k, a) in all {
        let field = format!("alerts/{}", step(&k));
        let from_start = match a.trigger {
            AlertTrigger::Offset {
                offset,
                relative_to: RelativeTo::Start,
            } => Some(offset),
            AlertTrigger::Offset {
                offset,
                relative_to: RelativeTo::End,
            } => length.and_then(|l| offset.checked_add(SignedDuration::from_secs(l))),
            AlertTrigger::Absolute { when } => begin.map(|b| when.duration_since(b)),
            _ => None,
        };
        // Google reminds before the start or at it, never after.
        let (Some(offset), true) = (
            from_start.filter(|o| !o.is_positive()),
            matches!(a.action, AlertAction::Display | AlertAction::Email),
        ) else {
            lost.drop(field);
            continue;
        };
        // Whole minutes before the start, rounded to the earlier one.
        let before = -offset.as_secs();
        let minutes =
            (before.div_euclid(60) + i64::from(before.rem_euclid(60) != 0)).min(MAX_ALERT_MINUTES);
        let trigger = AlertTrigger::Offset {
            offset: SignedDuration::from_mins(-minutes),
            relative_to: RelativeTo::Start,
        };
        if kept.len() == MAX_ALERTS {
            lost.drop(field);
            continue;
        }
        if trigger != a.trigger {
            lost.change(field);
        }
        {
            let mut alert = Alert::new(trigger);
            alert.action = a.action;
            kept.push(alert);
        }
    }
    if c.use_default_alerts && !kept.is_empty() {
        c.use_default_alerts = false;
        lost.change("useDefaultAlerts".to_owned());
    }
    c.alerts = kept
        .into_iter()
        .enumerate()
        .map(|(i, a)| ((i + 1).to_string(), a))
        .collect();
}

/// No organizer-only participant and no `Owner` role (the server sets the
/// organizer); the rest keyed by e-mail.
fn participants(c: &mut CalendarEvent, lost: &mut Lost) {
    let mut out = BTreeMap::new();
    for (k, mut p) in std::mem::take(&mut c.participants) {
        let field = format!("participants/{}", step(&k));
        p.roles.retain(|r, on| *on && *r != ParticipantRole::Owner);
        if p.roles.is_empty() {
            continue;
        }
        let Some(email) = p.email.clone() else {
            lost.drop(field);
            continue;
        };
        let optional = p.roles.contains_key(&ParticipantRole::Optional);
        let plain = p
            .roles
            .keys()
            .all(|r| matches!(r, ParticipantRole::Attendee | ParticipantRole::Optional));
        // Google's `optional` attendee is one role, not two.
        let role = match optional {
            true => ParticipantRole::Optional,
            false => ParticipantRole::Attendee,
        };
        p.roles = BTreeMap::from([(role, true)]);
        let known = matches!(
            p.participation_status,
            ParticipationStatus::NeedsAction
                | ParticipationStatus::Accepted
                | ParticipationStatus::Declined
                | ParticipationStatus::Tentative
        );
        if !known {
            p.participation_status = ParticipationStatus::NeedsAction;
            lost.change(format!("{field}/participationStatus"));
        }
        if !plain {
            lost.change(format!("{field}/roles"));
        }
        p.expect_reply = false;
        out.insert(email, p);
    }
    c.participants = out;
}

// ----------------------------------------------------------------- tasks

/// What Google Tasks stores of a task: title, notes, a due date, done or
/// not with the time it was done. Everything else is dropped: a start, the
/// time of day and zone of `due`, a length, other states of progress, a
/// priority, the parent (Google moves a task under its parent by a call of
/// its own), rules, alerts, locations, links and keywords.
pub(crate) fn task(c: &CalendarTask) -> (CalendarTask, Lost) {
    let mut lost = Lost::default();
    let mut c = c.clone();
    // Google keeps only dates.
    c.show_without_time = true;
    // Set by the server: the id, the stamps, hiding of cleared tasks. The
    // `uid` stays a member (empty) so a create's patch decodes.
    c.uid.clear();
    (c.created, c.updated, c.sequence, c.hidden) = (None, None, 0, false);
    if let Some(due) = c.due.filter(|d| d.time() != Time::midnight()) {
        c.due = Some(due.date().to_datetime(Time::midnight()));
        lost.change("due");
    }
    let mut drop = |gone: bool, field: &str| {
        if gone {
            lost.drop(field);
        }
    };
    drop(c.recurrence_id.take().is_some(), "recurrenceId");
    drop(c.start.take().is_some(), "start");
    drop(c.time_zone.take().is_some(), "timeZone");
    drop(!std::mem::take(&mut c.time_zones).is_empty(), "timeZones");
    drop(c.estimated_duration.take().is_some(), "estimatedDuration");
    drop(c.percent_complete.take().is_some(), "percentComplete");
    drop(std::mem::take(&mut c.priority) != 0, "priority");
    drop(c.related_to.take().is_some(), "relatedTo");
    drop(
        !std::mem::take(&mut c.recurrence_rules).is_empty(),
        "recurrenceRules",
    );
    drop(
        !std::mem::take(&mut c.recurrence_overrides).is_empty(),
        "recurrenceOverrides",
    );
    drop(!std::mem::take(&mut c.alerts).is_empty(), "alerts");
    drop(!std::mem::take(&mut c.locations).is_empty(), "locations");
    drop(!std::mem::take(&mut c.links).is_empty(), "links");
    drop(!std::mem::take(&mut c.keywords).is_empty(), "keywords");
    // Google keeps the time a task was done, not of other progress.
    let done = c.progress == TaskProgress::Completed;
    drop(
        !done && c.progress_updated.take().is_some(),
        "progressUpdated",
    );
    if !matches!(
        c.progress,
        TaskProgress::NeedsAction | TaskProgress::Completed
    ) {
        c.progress = TaskProgress::NeedsAction;
        lost.change("progress");
    }
    (c, lost)
}

// -------------------------------------------------------------- contacts

/// The nearest types Google has for an entry with `contexts` and
/// `features`: the first of each, then the context alone, then none.
fn typed(contexts: &mut Vec<String>, features: &mut Vec<String>) -> bool {
    let known = |c: &[String], f: &[String]| crate::encode::google_type(c, f, None).is_ok();
    if known(contexts, features) {
        return true;
    }
    contexts.truncate(1);
    features.truncate(1);
    if !known(contexts, features) {
        features.clear();
    }
    if !known(contexts, features) {
        contexts.clear();
    }
    false
}

/// What Google People stores of a contact: a person (no other kind) with
/// one name of five parts, each at most once (repeated ones are joined;
/// a second surname and a generation have no field), organizations with
/// one department, entries with one of Google's types or a label, one note
/// (several are joined) and one birthday. Other anniversaries, online
/// services and photos (uploaded by a call of their own) are dropped.
pub(crate) fn contact(c: &ContactCard) -> (ContactCard, Lost) {
    let mut lost = Lost::default();
    let mut c = c.clone();
    // Set by the server (`resourceName`, `metadata.sources[].updateTime`).
    c.uid.clear();
    c.updated = None;
    if c.kind != CardKind::Individual {
        c.kind = CardKind::Individual;
        lost.change("kind".to_owned());
    }
    if let Some(n) = &mut c.name {
        let mut parts = Vec::new();
        let mut exact = true;
        // Each component has its own field, not a place in a list: they are
        // put in the order they decode in.
        for (kind, _) in NAME_FIELDS {
            let values: Vec<&str> = n
                .components
                .iter()
                .filter(|p| p.kind == kind && !p.value.is_empty())
                .map(|p| p.value.as_str())
                .collect();
            exact &= values.len() <= 1;
            if !values.is_empty() {
                parts.push(NameComponent::new(kind, values.join(" ")));
            }
        }
        exact &= n
            .components
            .iter()
            .all(|p| !p.value.is_empty() && NAME_FIELDS.iter().any(|(k, _)| *k == p.kind));
        if !exact {
            lost.change("name/components".to_owned());
        }
        n.components = parts;
    }
    let mut organizations = Vec::new();
    for (i, mut o) in std::mem::take(&mut c.organizations).into_iter().enumerate() {
        let named = o.name.as_ref().is_some_and(|n| !n.is_empty());
        if o.units.len() > 1 || !(named || o.units.len() == 1) {
            lost.change(format!("organizations/{i}"));
        }
        o.units.truncate(1);
        // An entry without a name and a department reads as none.
        if named || !o.units.is_empty() {
            organizations.push(o);
        }
    }
    c.organizations = organizations;
    // People marks the primary entry itself (`metadata.primary`, output
    // only): `pref` is not stored.
    for (i, e) in c.emails.iter_mut().enumerate() {
        e.pref = None;
        let mut none = Vec::new();
        let plain = match e.label.is_some() {
            true => std::mem::take(&mut e.contexts).is_empty(),
            false => typed(&mut e.contexts, &mut none),
        };
        if !plain {
            lost.change(format!("emails/{i}"));
        }
    }
    for (i, p) in c.phones.iter_mut().enumerate() {
        p.pref = None;
        let plain = match p.label.is_some() {
            true => {
                std::mem::take(&mut p.contexts).is_empty()
                    & std::mem::take(&mut p.features).is_empty()
            }
            false => typed(&mut p.contexts, &mut p.features),
        };
        if !plain {
            lost.change(format!("phones/{i}"));
        }
    }
    for (i, a) in c.addresses.iter_mut().enumerate() {
        a.pref = None;
        if !typed(&mut a.contexts, &mut Vec::new()) {
            lost.change(format!("addresses/{i}"));
        }
    }
    // An address without any part reads as none.
    c.addresses.retain(|a| *a != Address::default());
    c.links.iter_mut().for_each(|l| l.pref = None);
    // An empty text is no entry.
    for list in [&mut c.nicknames, &mut c.titles, &mut c.notes] {
        list.retain(|t| !t.is_empty());
    }
    // `biographies` and `birthdays` hold one entry per contact (People API
    // `updateContact`: singletons for contact sources). The same birthday
    // twice reads as one.
    if c.notes.len() > 1 {
        c.notes = vec![c.notes.join("\n")];
        lost.change("notes".to_owned());
    }
    let mut birthday: Option<Anniversary> = None;
    for (i, a) in std::mem::take(&mut c.anniversaries).into_iter().enumerate() {
        let known = a.kind == AnniversaryKind::Birth && a.date != PartialDate::default();
        match &birthday {
            Some(first) if known && *first == a => {}
            None if known => birthday = Some(a),
            _ => lost.drop(format!("anniversaries/{i}")),
        }
    }
    c.anniversaries = birthday.into_iter().collect();
    if !std::mem::take(&mut c.online_services).is_empty() {
        lost.drop("onlineServices");
    }
    if !std::mem::take(&mut c.photos).is_empty() {
        lost.drop("photos");
    }
    (c, lost)
}
