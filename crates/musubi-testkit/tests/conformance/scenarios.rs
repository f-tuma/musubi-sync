//! The scenario files, and the part of one that a target can hold.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use musubi_testkit::conformance::{Kind, Object, Scenario, Step};

use super::{TABLE, TARGETS};

pub fn scenarios() -> Vec<Scenario> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("conformance dir")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).expect("read");
            let s = Scenario::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            assert_eq!(
                Some(s.name.as_str()),
                p.file_stem().and_then(|n| n.to_str()),
                "{}: name must match the file name",
                p.display()
            );
            s
        })
        .collect()
}

/// The scenario over the kinds a target serves: `put`s of other kinds and
/// every later use of their refs dropped, `copies` expanded. `None` when
/// the target serves none of the scenario's kinds.
pub fn restrict(s: &Scenario, kinds: &[Kind]) -> Option<Scenario> {
    let served: Vec<Kind> = s
        .kinds
        .iter()
        .copied()
        .filter(|k| kinds.contains(k))
        .collect();
    if served.is_empty() {
        return None;
    }
    let mut dropped = BTreeSet::new();
    let mut steps = Vec::new();
    for step in s.steps.iter().cloned() {
        match step {
            Step::Put {
                reference, object, ..
            } if !kinds.contains(&object.kind()) => {
                dropped.insert(reference);
            }
            Step::Put {
                reference,
                collection,
                mut object,
                copies,
            } => {
                if let Object::Group { members, .. } = &mut object {
                    members.retain(|m| !dropped.contains(m));
                }
                let Some(n) = copies else {
                    steps.push(Step::Put {
                        reference,
                        collection,
                        object,
                        copies: None,
                    });
                    continue;
                };
                for i in 1..=n {
                    let mut o = object.clone();
                    *o.label_mut() = format!("{} {i}", o.label());
                    steps.push(Step::Put {
                        reference: format!("{reference}.{i}"),
                        collection: collection.clone(),
                        object: o,
                        copies: None,
                    });
                }
            }
            Step::Delete { reference } if dropped.contains(&reference) => {}
            Step::Expect(mut e) => {
                e.window_first.retain(|r| !dropped.contains(r));
                if e.raw_contains
                    .as_ref()
                    .is_some_and(|r| dropped.contains(&r.reference))
                {
                    e.raw_contains = None;
                }
                e.missing.retain(|k| kinds.contains(k));
                steps.push(Step::Expect(e));
            }
            other => steps.push(other),
        }
    }
    Some(Scenario {
        kinds: served,
        steps,
        ..s.clone()
    })
}

/// Why the CalDAV targets skip `rsvp_*` and `organizer_*` scenarios: the
/// reasons the run prints, word for word (scenario, reason).
pub const RSVP_SKIPS: &[(&str, &str)] = &[
    (
        "organizer_invite",
        "the node discovers no RFC 6638 scheduling on CalDAV (plan 5.5), so a new attendee is \
         refused with no_scheduling_channel; organizer_invite_unscheduled covers that",
    ),
    (
        "rsvp_own_reply",
        "the node knows no own address on CalDAV yet (S9), so it cannot tell the own attendee \
         and refuses the reply as not_own_attendee",
    ),
];

/// Every skip of an `rsvp_*` or `organizer_*` scenario prints its reason:
/// the scenario's `skip` names one for each `s` cell of [`TABLE`](super::TABLE), and it
/// is the one [`RSVP_SKIPS`] gives.
#[test]
fn rsvp_and_organizer_skips_print_their_reason() {
    let mut seen = 0;
    for s in scenarios() {
        if !(s.name.starts_with("rsvp_") || s.name.starts_with("organizer_")) {
            continue;
        }
        seen += 1;
        let row = TABLE
            .iter()
            .find(|(n, _)| *n == s.name)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("{} is not in TABLE", s.name));
        let skipped: BTreeSet<&str> = TARGETS
            .iter()
            .zip(row.chars())
            .filter(|(_, c)| *c == 's')
            .map(|(t, _)| *t)
            .collect();
        let named: BTreeSet<&str> = s.skip.keys().map(String::as_str).collect();
        assert_eq!(named, skipped, "{}: skip reasons for the `s` cells", s.name);
        let want = RSVP_SKIPS
            .iter()
            .find(|(n, _)| *n == s.name)
            .map(|(_, r)| *r);
        for (t, why) in &s.skip {
            assert_eq!(Some(why.as_str()), want, "{} @ {t}", s.name);
        }
        if skipped.is_empty() {
            assert!(want.is_none(), "{} skips nowhere", s.name);
        }
    }
    assert_eq!(seen, 7, "rsvp_* and organizer_* scenarios");
}
