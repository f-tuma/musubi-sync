//! The scenario files, and the part of one that a target can hold.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use musubi_testkit::conformance::{Kind, Object, Scenario, Step};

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
