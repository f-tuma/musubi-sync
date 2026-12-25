//! What a provider keeps of each field, per kind of item, derived from the
//! values it is shown ([`probes`]) rather than written down.
//!
//! A probe is a whole document: a plain item every provider stores as it
//! is, with one field set to a value a client may send (another attendee's
//! reply is not one: participants are sent as needs-action). An adapter runs
//! every probe of a kind through its codec's projection ([`derive`]): a
//! field whose every probe comes back unchanged is [`Fidelity::Exact`], one
//! whose every probe falls back to the plain item's value is
//! [`Fidelity::Missing`], anything else is [`Fidelity::Approximate`]. The
//! conformance suite writes the same probes to each provider, reads them
//! back and compares with [`kept`], so the table and the provider cannot
//! drift apart without a failing run.
//!
//! [`kept`] compares values, not their form: the keys of maps (locations,
//! alerts and participants by id), the order of list entries, the unit of a
//! duration and the order of the parts of a rule do not count.
//!
//! Members no probe sets are listed in [`UNPROBED`] with the reason: the
//! identity and stamps of an item, and members a client does not set on a
//! single item. Not part of the adapter contract v0.1, whose
//! [`crate::ProviderDescriptor::field_fidelity`] holds the event table.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::capability::Fidelity;
use crate::kind::EntityKind;

/// One document of a probe: `field` set on the plain item of its kind.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    /// The top-level member the probe is about.
    pub field: &'static str,
    /// The whole document, in the canonical JSON form.
    pub doc: Map<String, Value>,
}

/// How a probe's field came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kept {
    /// The value sent.
    Same,
    /// Another value.
    Changed,
    /// The plain item's value: the field was not stored.
    Gone,
    /// The write was refused because the provider cannot store the value:
    /// it is either [`Kept::Changed`] or [`Kept::Gone`].
    Refused,
}

/// Members of each kind no probe sets, with the reason. Every other member
/// of the canonical form has probes (checked by this module's tests).
pub const UNPROBED: &[(EntityKind, &str, &str)] = &[
    (EntityKind::Event, "uid", "the identity of the item"),
    (EntityKind::Event, "created", "set by the server"),
    (EntityKind::Event, "updated", "set by the server"),
    (EntityKind::Event, "sequence", "set by the server"),
    (
        EntityKind::Event,
        "recurrenceId",
        "names an occurrence, not a field of one",
    ),
    (
        EntityKind::Event,
        "recurrenceIdTimeZone",
        "names an occurrence, not a field of one",
    ),
    (
        EntityKind::Event,
        "timeZones",
        "definitions of custom zones; the zone in use is timeZone",
    ),
    (
        EntityKind::Event,
        "useDefaultAlerts",
        "Google's own switch for the calendar's reminders",
    ),
    (EntityKind::Task, "uid", "the identity of the item"),
    (EntityKind::Task, "created", "set by the server"),
    (EntityKind::Task, "updated", "set by the server"),
    (EntityKind::Task, "sequence", "set by the server"),
    (
        EntityKind::Task,
        "recurrenceId",
        "names an occurrence, not a field of one",
    ),
    (
        EntityKind::Task,
        "timeZones",
        "definitions of custom zones; the zone in use is timeZone",
    ),
    (
        EntityKind::Task,
        "hidden",
        "Google's own flag for a cleared task, set by the server",
    ),
    (EntityKind::Contact, "uid", "the identity of the item"),
    (EntityKind::Contact, "updated", "set by the server"),
];

/// The plain item of `kind`, labelled `label`: a title, or a contact's full
/// name. Every provider stores it as it is.
pub fn plain(kind: EntityKind, label: &str) -> Option<Map<String, Value>> {
    let uid = "fidelity@probe.musubi.test";
    let v = match kind {
        EntityKind::Event => json!({
            "uid": uid, "title": label, "start": "2027-03-01T09:00:00",
            "timeZone": "Europe/Prague", "duration": "PT1H",
        }),
        EntityKind::Task => json!({
            "uid": uid, "title": label, "showWithoutTime": true, "due": "2027-03-04T00:00:00",
        }),
        EntityKind::Contact => json!({ "uid": uid, "name": { "full": label } }),
        EntityKind::ContactGroup => return None,
    };
    v.as_object().cloned()
}

/// The members each probe of `kind` sets on the plain item, in order. The
/// first member named is the probe's field; the others make the value
/// possible (a rule for an exclusion, a timed due for a zone).
fn sets(kind: EntityKind) -> Vec<(&'static str, Value)> {
    let weekly = json!(["FREQ=WEEKLY;BYDAY=MO;COUNT=5"]);
    let offset =
        |o: &str, to: &str| json!({ "@type": "OffsetTrigger", "offset": o, "relativeTo": to });
    match kind {
        EntityKind::Event => vec![
            (
                "title",
                json!({ "title": "Fidelity title: äöü, ; \\ \"q\"" }),
            ),
            (
                "description",
                json!({ "description": "Line one\nLine two, with ; and \\" }),
            ),
            (
                "locations",
                json!({ "locations": { "l1": { "name": "Room 1" } } }),
            ),
            (
                "locations",
                json!({ "locations": { "a": { "name": "Room A" }, "b": { "name": "Room B" } } }),
            ),
            ("start", json!({ "start": "2027-03-02T14:30:00" })),
            // In the gap of the spring change in Prague.
            ("start", json!({ "start": "2027-03-28T02:30:00" })),
            ("timeZone", json!({ "timeZone": "America/New_York" })),
            ("timeZone", json!({ "timeZone": null })),
            ("duration", json!({ "duration": "PT1H30M" })),
            ("duration", json!({ "duration": "P1DT2H" })),
            (
                "showWithoutTime",
                json!({
                    "showWithoutTime": true, "start": "2027-03-01T00:00:00", "timeZone": null,
                    "duration": "P1D",
                }),
            ),
            ("status", json!({ "status": "tentative" })),
            ("status", json!({ "status": "cancelled" })),
            ("freeBusyStatus", json!({ "freeBusyStatus": "free" })),
            ("privacy", json!({ "privacy": "private" })),
            ("privacy", json!({ "privacy": "secret" })),
            ("recurrenceRules", json!({ "recurrenceRules": weekly })),
            (
                "recurrenceRules",
                json!({ "recurrenceRules": ["FREQ=MONTHLY;BYMONTHDAY=1;UNTIL=20271231T235959Z"] }),
            ),
            (
                "excludedRecurrenceRules",
                json!({
                    "excludedRecurrenceRules": ["FREQ=MONTHLY;BYDAY=1MO"],
                    "recurrenceRules": ["FREQ=WEEKLY;BYDAY=MO;COUNT=10"],
                }),
            ),
            (
                "recurrenceOverrides",
                json!({
                    "recurrenceOverrides": { "2027-03-15T09:00:00": { "title": "Fidelity moved", "start": "2027-03-15T11:00:00" } },
                    "recurrenceRules": weekly,
                }),
            ),
            (
                "recurrenceOverrides",
                json!({
                    "recurrenceOverrides": { "2027-03-22T09:00:00": { "excluded": true } },
                    "recurrenceRules": weekly,
                }),
            ),
            (
                "participants",
                json!({ "participants": { "p": {
                "name": "Ann Attendee", "email": "ann@example.com", "roles": { "attendee": true },
                "participationStatus": "needs-action", "expectReply": true,
            } } }),
            ),
            (
                "participants",
                json!({ "participants": { "p": {
                "email": "bob@example.com", "roles": { "optional": true },
                "participationStatus": "needs-action",
            } } }),
            ),
            (
                "participants",
                json!({ "participants": { "p": {
                "email": "cid@example.com", "roles": { "attendee": true, "chair": true },
                "participationStatus": "needs-action",
            } } }),
            ),
            (
                "alerts",
                json!({ "alerts": { "a": { "trigger": offset("-PT15M", "start"), "action": "display" } } }),
            ),
            (
                "alerts",
                json!({ "alerts": { "a": { "trigger": offset("-PT1H", "start"), "action": "email" } } }),
            ),
            (
                "alerts",
                json!({ "alerts": { "a": { "trigger": offset("-PT10M", "end"), "action": "display" } } }),
            ),
            (
                "alerts",
                json!({ "alerts": { "a": { "trigger": { "@type": "AbsoluteTrigger", "when": "2027-03-01T07:00:00Z" }, "action": "display" } } }),
            ),
        ],
        EntityKind::Task => vec![
            (
                "title",
                json!({ "title": "Fidelity task: äöü, ; \\ \"q\"" }),
            ),
            (
                "description",
                json!({ "description": "Line one\nLine two, with ; and \\" }),
            ),
            ("due", json!({ "due": "2027-03-05T00:00:00" })),
            (
                "due",
                json!({ "due": "2027-03-05T17:00:00", "showWithoutTime": false, "timeZone": "Europe/Prague" }),
            ),
            (
                "start",
                json!({ "start": "2027-03-01T00:00:00", "due": "2027-03-05T00:00:00" }),
            ),
            (
                "timeZone",
                json!({ "timeZone": "Europe/Prague", "due": "2027-03-05T17:00:00", "showWithoutTime": false }),
            ),
            (
                "showWithoutTime",
                json!({ "showWithoutTime": false, "due": "2027-03-05T17:00:00", "timeZone": "Europe/Prague" }),
            ),
            ("estimatedDuration", json!({ "estimatedDuration": "PT2H" })),
            (
                "estimatedDuration",
                json!({ "estimatedDuration": "P2D", "start": "2027-03-01T00:00:00", "due": null }),
            ),
            ("progress", json!({ "progress": "in-process" })),
            ("progress", json!({ "progress": "completed" })),
            ("progress", json!({ "progress": "failed" })),
            ("progress", json!({ "progress": "cancelled" })),
            (
                "progressUpdated",
                json!({ "progressUpdated": "2027-03-02T10:00:00Z", "progress": "completed" }),
            ),
            ("percentComplete", json!({ "percentComplete": 40 })),
            ("priority", json!({ "priority": 1 })),
            ("priority", json!({ "priority": 5 })),
            (
                "relatedTo",
                json!({ "relatedTo": "parent@probe.musubi.test" }),
            ),
            (
                "recurrenceRules",
                json!({ "recurrenceRules": weekly, "due": "2027-03-01T00:00:00" }),
            ),
            (
                "recurrenceOverrides",
                json!({
                    "recurrenceOverrides": { "2027-03-08T00:00:00": { "title": "Fidelity moved" } },
                    "recurrenceRules": weekly, "due": "2027-03-01T00:00:00",
                }),
            ),
            (
                "alerts",
                json!({ "alerts": { "a": { "trigger": { "@type": "AbsoluteTrigger", "when": "2027-03-05T07:00:00Z" }, "action": "display" } } }),
            ),
            (
                "locations",
                json!({ "locations": { "l1": { "name": "Room 1" } } }),
            ),
            ("keywords", json!({ "keywords": ["home", "work"] })),
        ],
        EntityKind::Contact => vec![
            ("kind", json!({ "kind": "org" })),
            (
                "name",
                json!({ "name": { "full": "Fidelity Ann Lee", "components": [
                { "kind": "given", "value": "Ann" }, { "kind": "surname", "value": "Lee" },
            ] } }),
            ),
            (
                "name",
                json!({ "name": { "full": "Fidelity Dr Ann Lee Ruiz Jr", "components": [
                { "kind": "title", "value": "Dr" }, { "kind": "given", "value": "Ann" },
                { "kind": "surname", "value": "Lee" }, { "kind": "surname2", "value": "Ruiz" },
                { "kind": "generation", "value": "Jr" },
            ] } }),
            ),
            ("nicknames", json!({ "nicknames": ["Annie"] })),
            (
                "organizations",
                json!({ "organizations": [{ "name": "Acme", "units": ["Research"] }] }),
            ),
            (
                "organizations",
                json!({ "organizations": [{ "name": "Acme", "units": ["Research", "Lab"] }] }),
            ),
            ("titles", json!({ "titles": ["Engineer"] })),
            (
                "emails",
                json!({ "emails": [{ "address": "ann@example.com", "contexts": ["work"], "pref": 1 }] }),
            ),
            (
                "emails",
                json!({ "emails": [{ "address": "ann@example.org", "label": "club" }] }),
            ),
            (
                "phones",
                json!({ "phones": [{ "number": "+420123456789", "features": ["voice"], "contexts": ["work"] }] }),
            ),
            (
                "phones",
                json!({ "phones": [{ "number": "+420987654321", "features": ["cell"], "contexts": ["private"] }] }),
            ),
            (
                "addresses",
                json!({ "addresses": [{
                "street": "Main 1", "locality": "Brno", "postcode": "60200", "country": "Czechia",
                "contexts": ["private"],
            }] }),
            ),
            (
                "onlineServices",
                json!({ "onlineServices": [{ "uri": "xmpp:ann@example.com", "service": "XMPP" }] }),
            ),
            (
                "links",
                json!({ "links": [{ "uri": "https://example.com/ann" }] }),
            ),
            ("notes", json!({ "notes": ["One note"] })),
            ("notes", json!({ "notes": ["First note", "Second note"] })),
            (
                "anniversaries",
                json!({ "anniversaries": [{ "kind": "birth", "date": { "year": 1990, "month": 4, "day": 2 } }] }),
            ),
            (
                "anniversaries",
                json!({ "anniversaries": [{ "kind": "birth", "date": { "month": 4, "day": 2 } }] }),
            ),
            (
                "anniversaries",
                json!({ "anniversaries": [{ "kind": "wedding", "date": { "year": 2015, "month": 6, "day": 20 } }] }),
            ),
            (
                "photos",
                json!({ "photos": [{ "source": "uri", "uri": "https://example.com/ann.jpg" }] }),
            ),
        ],
        EntityKind::ContactGroup => Vec::new(),
    }
}

/// The probes of `kind`, each on the plain item labelled `label(i)` (the
/// probe of the label itself keeps its own value). Empty for a kind
/// without probes (contact groups).
pub fn probes(kind: EntityKind, label: impl Fn(usize) -> String) -> Vec<Probe> {
    sets(kind)
        .into_iter()
        .enumerate()
        .filter_map(|(i, (field, set))| {
            let mut doc = plain(kind, &label(i))?;
            for (k, v) in set.as_object()? {
                doc.insert(k.clone(), v.clone());
            }
            Some(Probe { field, doc })
        })
        .collect()
}

/// The value of `field` in `doc` as [`kept`] compares it.
fn value(doc: &Map<String, Value>, field: &str) -> Value {
    let v = doc.get(field).cloned().unwrap_or(Value::Null);
    let v = match field {
        // Keyed by an id of the document's own.
        "locations" | "alerts" | "participants" => match v {
            Value::Object(m) => Value::Array(m.into_values().collect()),
            v => v,
        },
        "recurrenceRules" | "excludedRecurrenceRules" => match v {
            Value::Array(rules) => Value::Array(
                rules
                    .into_iter()
                    .map(|r| {
                        let mut parts: Vec<&str> =
                            r.as_str().unwrap_or_default().split(';').collect();
                        parts.sort_unstable();
                        Value::from(parts.join(";"))
                    })
                    .collect(),
            ),
            v => v,
        },
        _ => v,
    };
    normal(v)
}

/// `v` without its form: list entries in one order, durations as seconds,
/// an empty or default member as none.
fn normal(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let m: Map<String, Value> = m
                .into_iter()
                .map(|(k, v)| (k, normal(v)))
                .filter(|(_, v)| !v.is_null())
                .collect();
            if m.is_empty() {
                Value::Null
            } else {
                Value::Object(m)
            }
        }
        Value::Array(a) => {
            let mut a: Vec<Value> = a.into_iter().map(normal).filter(|v| !v.is_null()).collect();
            a.sort_by_key(Value::to_string);
            if a.is_empty() {
                Value::Null
            } else {
                Value::Array(a)
            }
        }
        Value::String(s) if s.is_empty() => Value::Null,
        Value::String(s) => match seconds(&s) {
            Some(n) => json!(n),
            None => Value::String(s),
        },
        Value::Bool(false) => Value::Null,
        v => v,
    }
}

/// An ISO 8601 duration in seconds, a day counted as 24 hours.
fn seconds(s: &str) -> Option<i64> {
    let body = s.strip_prefix('-').unwrap_or(s);
    if !body.starts_with('P') {
        return None;
    }
    let span: jiff::Span = s.parse().ok()?;
    let n = span
        .total((
            jiff::Unit::Second,
            jiff::SpanRelativeTo::days_are_24_hours(),
        ))
        .ok()?;
    Some(n as i64)
}

/// `doc` in the canonical form of `T`: members filled with their defaults.
fn canonical<T>(doc: &Map<String, Value>) -> Option<Map<String, Value>>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let t: T = serde_json::from_value(Value::Object(doc.clone())).ok()?;
    object(&t)
}

fn object<T: serde::Serialize>(t: &T) -> Option<Map<String, Value>> {
    match serde_json::to_value(t).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// How `got` holds the field of `probe`, compared in the canonical form of
/// `T`: the value sent, the value of the plain item labelled `label` (the
/// one the probe was made from), or another. `None` when the probe or the
/// plain item is no document of `T`.
pub fn kept<T>(probe: &Probe, label: &str, kind: EntityKind, got: &T) -> Option<Kept>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let sent = canonical::<T>(&probe.doc)?;
    let plain = canonical::<T>(&plain(kind, label)?)?;
    let got = value(&object(got)?, probe.field);
    Some(if got == value(&sent, probe.field) {
        Kept::Same
    } else if got == value(&plain, probe.field) {
        Kept::Gone
    } else {
        Kept::Changed
    })
}

/// The fidelity of each field from how its probes came back: exact when
/// every one was the same, missing when every one was gone, approximate
/// otherwise (a refused one counts as changed).
pub fn fold(seen: impl IntoIterator<Item = (&'static str, Kept)>) -> BTreeMap<String, Fidelity> {
    let mut all: BTreeMap<String, Vec<Kept>> = BTreeMap::new();
    for (field, k) in seen {
        all.entry(field.to_owned()).or_default().push(k);
    }
    all.into_iter()
        .map(|(field, ks)| {
            let f = if ks.iter().all(|k| *k == Kept::Same) {
                Fidelity::Exact
            } else if ks.iter().all(|k| *k == Kept::Gone) {
                Fidelity::Missing
            } else {
                Fidelity::Approximate
            };
            (field, f)
        })
        .collect()
}

/// Whether probes that came back as `seen` agree with a field declared
/// `declared`: what [`fold`] gives for one of the ways the refused ones
/// could have been kept (gone or changed).
pub fn agrees(declared: Fidelity, seen: &[Kept]) -> bool {
    let all = |f: fn(&Kept) -> bool| seen.iter().all(f);
    match declared {
        Fidelity::Exact => all(|k| *k == Kept::Same),
        Fidelity::Missing => all(|k| matches!(k, Kept::Gone | Kept::Refused)),
        Fidelity::Approximate => !all(|k| *k == Kept::Same) && !all(|k| *k == Kept::Gone),
    }
}

/// The label of the plain item of probe `i` in [`projected`].
pub fn label(i: usize) -> String {
    format!("Fidelity probe {i}")
}

/// Each probe of `kind` (labelled by [`label`]) with how `project`, a
/// codec's projection, gives it back. `Err` names a probe that is no
/// document of `T`, or a plain item `project` does not keep as it is
/// (members in [`UNPROBED`] aside).
pub fn projected<T>(
    kind: EntityKind,
    project: impl Fn(&T) -> T,
) -> Result<Vec<(Probe, Kept)>, String>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let read = |doc: &Map<String, Value>| -> Option<T> {
        serde_json::from_value(Value::Object(doc.clone())).ok()
    };
    let mut out = Vec::new();
    for (i, probe) in probes(kind, label).into_iter().enumerate() {
        let plain = plain(kind, &label(i)).ok_or("no plain item")?;
        let t = read(&plain).ok_or_else(|| format!("{kind:?}: the plain item does not read"))?;
        let (Some(before), Some(after)) = (object(&t), object(&project(&t))) else {
            return Err(format!("{kind:?}: the plain item does not serialise"));
        };
        let probed = |f: &&String| !UNPROBED.iter().any(|(k, u, _)| *k == kind && u == f);
        let lost = before
            .keys()
            .chain(after.keys())
            .filter(probed)
            .find(|f| value(&before, f) != value(&after, f));
        if let Some(f) = lost {
            return Err(format!("{kind:?}: the plain item loses {f}: {after:?}"));
        }
        let t = read(&probe.doc)
            .ok_or_else(|| format!("{kind:?}: probe {i} ({}) does not read", probe.field))?;
        let k = kept(&probe, &label(i), kind, &project(&t))
            .ok_or_else(|| format!("{kind:?}: probe {i} ({}) does not compare", probe.field))?;
        out.push((probe, k));
    }
    Ok(out)
}

/// The fidelity of each field of `kind` under `project` ([`projected`]).
pub fn derive<T>(
    kind: EntityKind,
    project: impl Fn(&T) -> T,
) -> Result<BTreeMap<String, Fidelity>, String>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    Ok(fold(
        projected(kind, project)?
            .into_iter()
            .map(|(p, k)| (p.field, k)),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::{CalendarEvent, CalendarTask, ContactCard};

    /// Every member a full document of the kind serialises, the members of
    /// a default one included.
    fn members<T: serde::Serialize + serde::de::DeserializeOwned>(
        kind: EntityKind,
    ) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        for p in probes(kind, |i| format!("p{i}")) {
            let t: T = serde_json::from_value(Value::Object(p.doc.clone()))
                .unwrap_or_else(|e| panic!("{kind:?} {}: {e}", p.field));
            if let Value::Object(m) = serde_json::to_value(&t).expect("serialises") {
                all.extend(m.into_iter().map(|(k, _)| k));
            }
        }
        all
    }

    fn check<T: serde::Serialize + serde::de::DeserializeOwned>(kind: EntityKind, all: &[&str]) {
        let probed: BTreeSet<&str> = sets(kind).iter().map(|(f, _)| *f).collect();
        let unprobed: BTreeSet<&str> = UNPROBED
            .iter()
            .filter(|(k, ..)| *k == kind)
            .map(|(_, f, _)| *f)
            .collect();
        assert!(
            probed.is_disjoint(&unprobed),
            "{kind:?}: probed and unprobed"
        );
        let named: BTreeSet<&str> = probed.union(&unprobed).copied().collect();
        let want: BTreeSet<&str> = all.iter().copied().collect();
        assert_eq!(named, want, "{kind:?}: every member is probed or listed");
        for m in members::<T>(kind) {
            assert!(
                want.contains(m.as_str()),
                "{kind:?}: {m} is neither probed nor listed"
            );
        }
    }

    /// Every member of each canonical form has probes or a reason in
    /// [`UNPROBED`]; a member added to a form fails here until it has one.
    #[test]
    fn every_member_is_probed_or_listed() {
        check::<CalendarEvent>(
            EntityKind::Event,
            &[
                "uid",
                "recurrenceId",
                "recurrenceIdTimeZone",
                "title",
                "description",
                "locations",
                "start",
                "timeZone",
                "timeZones",
                "duration",
                "showWithoutTime",
                "status",
                "freeBusyStatus",
                "privacy",
                "recurrenceRules",
                "excludedRecurrenceRules",
                "recurrenceOverrides",
                "participants",
                "alerts",
                "useDefaultAlerts",
                "created",
                "updated",
                "sequence",
            ],
        );
        check::<CalendarTask>(
            EntityKind::Task,
            &[
                "uid",
                "recurrenceId",
                "title",
                "description",
                "start",
                "due",
                "timeZone",
                "timeZones",
                "showWithoutTime",
                "estimatedDuration",
                "progress",
                "progressUpdated",
                "percentComplete",
                "hidden",
                "priority",
                "relatedTo",
                "recurrenceRules",
                "recurrenceOverrides",
                "alerts",
                "locations",
                "keywords",
                "created",
                "updated",
                "sequence",
            ],
        );
        check::<ContactCard>(
            EntityKind::Contact,
            &[
                "uid",
                "kind",
                "name",
                "nicknames",
                "organizations",
                "titles",
                "emails",
                "phones",
                "addresses",
                "onlineServices",
                "links",
                "notes",
                "anniversaries",
                "photos",
                "updated",
            ],
        );
    }

    #[test]
    fn the_form_of_a_value_does_not_count() {
        let p = &probes(EntityKind::Event, |_| "x".into())[2];
        assert_eq!(p.field, "locations");
        let mut got: CalendarEvent =
            serde_json::from_value(Value::Object(p.doc.clone())).expect("reads");
        let named =
            |n: &str| serde_json::from_value(json!({ "location": { "name": n } })).expect("reads");
        got.locations = named("Room 1");
        assert_eq!(kept(p, "x", EntityKind::Event, &got), Some(Kept::Same));
        got.locations = named("Room 2");
        assert_eq!(kept(p, "x", EntityKind::Event, &got), Some(Kept::Changed));
        got.locations.clear();
        assert_eq!(kept(p, "x", EntityKind::Event, &got), Some(Kept::Gone));
        assert_eq!(normal(json!("PT90M")), normal(json!("PT1H30M")));
        assert_eq!(normal(json!("P1D")), normal(json!("PT24H")));
        assert_eq!(
            normal(json!([{ "uri": "a", "pref": null, "label": "" }])),
            json!([{ "uri": "a" }])
        );
    }

    #[test]
    fn a_field_is_exact_missing_or_approximate_by_its_probes() {
        let t = fold([
            ("a", Kept::Same),
            ("a", Kept::Same),
            ("b", Kept::Gone),
            ("b", Kept::Gone),
            ("c", Kept::Same),
            ("c", Kept::Gone),
            ("d", Kept::Changed),
        ]);
        assert_eq!(t["a"], Fidelity::Exact);
        assert_eq!(t["b"], Fidelity::Missing);
        assert_eq!(t["c"], Fidelity::Approximate);
        assert_eq!(t["d"], Fidelity::Approximate);
        use Kept::{Changed, Gone, Refused, Same};
        assert!(agrees(Fidelity::Exact, &[Same, Same]));
        assert!(!agrees(Fidelity::Exact, &[Same, Refused]));
        assert!(agrees(Fidelity::Missing, &[Gone, Refused]));
        assert!(!agrees(Fidelity::Missing, &[Gone, Same]));
        assert!(agrees(Fidelity::Approximate, &[Refused, Refused]));
        assert!(agrees(Fidelity::Approximate, &[Same, Gone]));
        assert!(agrees(Fidelity::Approximate, &[Changed]));
        assert!(!agrees(Fidelity::Approximate, &[Same, Same]));
        assert!(!agrees(Fidelity::Approximate, &[Gone]));
    }

    #[test]
    fn the_identity_keeps_every_field() {
        let exact = |t: BTreeMap<String, Fidelity>| t.values().all(|f| *f == Fidelity::Exact);
        assert!(exact(
            derive(EntityKind::Event, CalendarEvent::clone).expect("events")
        ));
        assert!(exact(
            derive(EntityKind::Task, CalendarTask::clone).expect("tasks")
        ));
        assert!(exact(
            derive(EntityKind::Contact, ContactCard::clone).expect("contacts")
        ));
    }
}
