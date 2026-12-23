//! Dependency direction between workspace crates (docs/plan/phase1.md and
//! docs/plan/phase2.md, chapter 2; CONTRIBUTING.md). Runs in CI with `cargo test --workspace`.
//!
//! cargo-deny cannot express this: `[[bans.deny]] wrappers` treats dev-dependencies
//! like normal ones, and `[graph] exclude-dev` drops all dev-dependencies, so it
//! can neither allow `musubi-engine` → `musubi-store-sqlite` in tests nor forbid
//! `musubi-engine` → `musubi-google` there. This test reads `cargo metadata` instead.

use std::process::Command;

/// Internal crates each workspace crate may use in `[dependencies]` and
/// `[build-dependencies]`. Every workspace member must be listed.
const ALLOWED: &[(&str, &[&str])] = &[
    ("musubi-model", &[]),
    ("musubi-recurrence", &[]),
    ("musubi-store-sqlite", &["musubi-model"]),
    ("musubi-google", &["musubi-model"]),
    ("musubi-ical", &["musubi-model"]),
    ("musubi-dav", &["musubi-model", "musubi-ical"]),
    ("musubi-engine", &["musubi-model", "musubi-recurrence"]),
    (
        "musubi-syncd",
        &[
            "musubi-model",
            "musubi-recurrence",
            "musubi-store-sqlite",
            "musubi-google",
            "musubi-ical",
            "musubi-dav",
            "musubi-engine",
        ],
    ),
    ("musubi-testkit", &["musubi-model"]),
];

/// Internal crates a workspace crate must not use even in `[dev-dependencies]`,
/// directly or through the dependencies of a dev-dependency. The engine knows
/// only traits and canonical types: no adapter or codec, not even in tests.
const DEV_FORBIDDEN: &[(&str, &str)] = &[
    ("musubi-engine", "musubi-google"),
    ("musubi-engine", "musubi-dav"),
    ("musubi-engine", "musubi-ical"),
];

#[derive(Debug)]
struct Dep {
    name: String,
    /// `None` for normal, `Some("dev")`, `Some("build")`.
    kind: Option<String>,
}

fn violations(members: &[(String, Vec<Dep>)]) -> Vec<String> {
    let internal = |name: &str| ALLOWED.iter().any(|(n, _)| *n == name);
    let mut out = Vec::new();
    for (pkg, deps) in members {
        let Some((_, allowed)) = ALLOWED.iter().find(|(n, _)| n == pkg) else {
            out.push(format!("{pkg}: workspace member missing from ALLOWED"));
            continue;
        };
        for d in deps.iter().filter(|d| internal(&d.name)) {
            match d.kind.as_deref() {
                Some("dev") => {
                    for path in built_with(members, &d.name) {
                        let end = path.last().expect("a path has its start");
                        if DEV_FORBIDDEN.contains(&(pkg.as_str(), end)) {
                            out.push(format!(
                                "{pkg} -> {} (dev): forbidden even in tests",
                                path.join(" -> ")
                            ));
                        }
                    }
                }
                kind => {
                    if !allowed.contains(&d.name.as_str()) {
                        out.push(format!(
                            "{pkg} -> {} ({}): not allowed",
                            d.name,
                            kind.unwrap_or("normal")
                        ));
                    }
                }
            }
        }
    }
    out
}

/// The workspace crates built when `start` is a dependency: `start` and what
/// its normal and build dependencies reach, each with one shortest path from
/// `start`. The dev-dependencies of a dependency are not built.
fn built_with<'a>(members: &'a [(String, Vec<Dep>)], start: &'a str) -> Vec<Vec<&'a str>> {
    let mut paths = vec![vec![start]];
    let mut next = 0;
    while let Some(path) = paths.get(next).cloned() {
        next += 1;
        let deps = members
            .iter()
            .filter(|(name, _)| Some(&name.as_str()) == path.last())
            .flat_map(|(_, deps)| deps)
            .filter(|d| d.kind.as_deref() != Some("dev"));
        for d in deps {
            let known = paths.iter().any(|p| p.last() == Some(&d.name.as_str()));
            if !known && members.iter().any(|(name, _)| *name == d.name) {
                let mut longer = path.clone();
                longer.push(&d.name);
                paths.push(longer);
            }
        }
    }
    paths
}

fn workspace_members() -> Vec<(String, Vec<Dep>)> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let members = meta["workspace_members"].as_array().unwrap();
    meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| members.contains(&p["id"]))
        .map(|p| {
            let deps = p["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| Dep {
                    name: d["name"].as_str().unwrap().to_owned(),
                    kind: d["kind"].as_str().map(str::to_owned),
                })
                .collect();
            (p["name"].as_str().unwrap().to_owned(), deps)
        })
        .collect()
}

#[test]
fn workspace_respects_dependency_direction() {
    let members = workspace_members();
    assert_eq!(
        members.len(),
        ALLOWED.len(),
        "every crate under crates/ is a workspace member and listed in ALLOWED"
    );
    let v = violations(&members);
    assert!(
        v.is_empty(),
        "dependency direction violated (see CONTRIBUTING.md):\n{}",
        v.join("\n")
    );
}

#[test]
fn injected_violations_are_detected() {
    let dep = |name: &str, kind: Option<&str>| Dep {
        name: name.into(),
        kind: kind.map(Into::into),
    };
    let members = vec![
        (
            "musubi-engine".to_owned(),
            vec![
                dep("musubi-model", None),
                dep("musubi-store-sqlite", None),
                dep("musubi-store-sqlite", Some("dev")),
                dep("musubi-testkit", Some("dev")),
                dep("musubi-google", Some("dev")),
                dep("musubi-dav", Some("dev")),
                dep("musubi-ical", None),
                dep("serde", None),
            ],
        ),
        (
            "musubi-model".to_owned(),
            vec![dep("musubi-testkit", Some("build"))],
        ),
        (
            "musubi-ical".to_owned(),
            vec![dep("musubi-model", None), dep("musubi-dav", None)],
        ),
        ("musubi-new".to_owned(), vec![]),
    ];
    assert_eq!(
        violations(&members),
        [
            "musubi-engine -> musubi-store-sqlite (normal): not allowed",
            "musubi-engine -> musubi-google (dev): forbidden even in tests",
            "musubi-engine -> musubi-dav (dev): forbidden even in tests",
            "musubi-engine -> musubi-ical (normal): not allowed",
            "musubi-model -> musubi-testkit (build): not allowed",
            "musubi-ical -> musubi-dav (normal): not allowed",
            "musubi-new: workspace member missing from ALLOWED",
        ]
    );
}

#[test]
fn a_dev_dependency_is_followed_to_the_crates_it_builds() {
    let dep = |name: &str, kind: Option<&str>| Dep {
        name: name.into(),
        kind: kind.map(Into::into),
    };
    let members = vec![
        (
            "musubi-engine".to_owned(),
            vec![
                dep("musubi-testkit", Some("dev")),
                dep("musubi-syncd", Some("dev")),
            ],
        ),
        (
            "musubi-syncd".to_owned(),
            vec![
                dep("musubi-engine", None),
                dep("musubi-google", None),
                dep("musubi-dav", Some("build")),
            ],
        ),
        ("musubi-google".to_owned(), vec![]),
        ("musubi-dav".to_owned(), vec![dep("musubi-ical", None)]),
        ("musubi-ical".to_owned(), vec![]),
        // Its own tests may use an adapter: that is not built for the engine.
        (
            "musubi-testkit".to_owned(),
            vec![dep("musubi-google", Some("dev"))],
        ),
    ];
    assert_eq!(
        violations(&members),
        [
            "musubi-engine -> musubi-syncd -> musubi-google (dev): forbidden even in tests",
            "musubi-engine -> musubi-syncd -> musubi-dav (dev): forbidden even in tests",
            "musubi-engine -> musubi-syncd -> musubi-dav -> musubi-ical (dev): forbidden even in tests",
        ]
    );
}
