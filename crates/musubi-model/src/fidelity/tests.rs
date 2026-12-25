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
        derive(EntityKind::Event, |t: &CalendarEvent| (
            t.clone(),
            Lost::default()
        ))
        .expect("events")
    ));
    assert!(exact(
        derive(EntityKind::Task, |t: &CalendarTask| (
            t.clone(),
            Lost::default()
        ))
        .expect("tasks")
    ));
    assert!(exact(
        derive(EntityKind::Contact, |t: &ContactCard| (
            t.clone(),
            Lost::default()
        ))
        .expect("contacts")
    ));
}

/// A field, or a part of it, the projection names as lost is refused:
/// approximate, though the projection keeps the value.
#[test]
fn a_lost_part_is_refused() {
    let t = derive(EntityKind::Contact, |t: &ContactCard| {
        let mut lost = Lost::default();
        if t.name.as_ref().is_some_and(|n| !n.components.is_empty()) {
            lost.change("name/components/0");
        }
        (t.clone(), lost)
    })
    .expect("contacts");
    assert_eq!(t["name"], Fidelity::Approximate);
    assert!(
        t.iter().all(|(f, v)| f == "name" || *v == Fidelity::Exact),
        "{t:?}"
    );
}
