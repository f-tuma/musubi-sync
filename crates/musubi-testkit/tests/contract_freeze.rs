//! Freeze of the adapter contract (docs/plan/phase2.md, chapter 3.8;
//! docs/plan/phase3.md, chapter 6; docs/plan/phase4.md, chapter 7).
//!
//! `docs/contract/v0.md` carries two SHA-256 per contract module of
//! `musubi-model`: of v0.1, closed for good, and of the module today. Any
//! change to a module's code fails this test until the same PR updates `v0.md`:
//! an additive change records a v0.x entry, a breaking one starts `v1.md`.
//!
//! What v0.2 adds stands between `// contract v0.2: begin` and
//! `// contract v0.2: end`, each on a line of its own. Without those parts a
//! module is v0.1 to the byte: only the hash of today may ever change. That an
//! addition asks nothing of a v0.1 adapter is `contract_additive.rs`.
//!
//! Normalised text, so documentation alone does not count as a change: the
//! module up to its trailing `#[cfg(test)]` block, without lines that are only
//! a comment (`//`, `///`, `//!`), without blank lines, each line trimmed at the
//! end, joined by `\n`.

use std::collections::BTreeMap;
use std::path::Path;

use sha2::{Digest, Sha256};

/// The contract modules of chapter 3.8 and the write module of v0.1,
/// relative to the workspace root.
const MODULES: &[&str] = &[
    "crates/musubi-model/src/provider.rs",
    "crates/musubi-model/src/capability.rs",
    "crates/musubi-model/src/remote.rs",
    "crates/musubi-model/src/kind.rs",
    "crates/musubi-model/src/error.rs",
    "crates/musubi-model/src/id.rs",
    "crates/musubi-model/src/time.rs",
    "crates/musubi-model/src/event.rs",
    "crates/musubi-model/src/task.rs",
    "crates/musubi-model/src/contact.rs",
    "crates/musubi-model/src/write.rs",
];

const DOC: &str = "docs/contract/v0.md";

/// SHA-256 of the lines `<module> <hash>` of the closed v0.1.
const V01: &str = "abe9bbe9a4476a0175934d0669f5fd6d9f29d3bf65fc51652206dffa5a297652";

fn normalise(src: &str) -> String {
    src.lines()
        .take_while(|l| !l.starts_with("#[cfg(test)]"))
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The module without what v0.2 adds.
fn v01(src: &str) -> String {
    const BEGIN: &str = "// contract v0.2: begin";
    const END: &str = "// contract v0.2: end";
    let mut inside = false;
    let mut out = String::new();
    for (n, line) in src.lines().enumerate() {
        match line.trim() {
            BEGIN => assert!(!std::mem::replace(&mut inside, true), "line {}", n + 1),
            END => assert!(std::mem::replace(&mut inside, false), "line {}", n + 1),
            _ if inside => {}
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    assert!(!inside, "an addition without its end");
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hashes of a module: of v0.1 and of today.
type Hashes = (String, String);

/// Rows `| \`path\` | \`v0.1\` | \`today\` |` of the hash table in `v0.md`.
fn recorded(doc: &str) -> BTreeMap<String, Hashes> {
    doc.lines()
        .filter_map(|l| {
            let cells: Vec<_> = l.split('|').map(|c| c.trim().trim_matches('`')).collect();
            match cells.as_slice() {
                ["", path, frozen, today, ""] if path.ends_with(".rs") => Some((
                    (*path).to_owned(),
                    ((*frozen).to_owned(), (*today).to_owned()),
                )),
                _ => None,
            }
        })
        .collect()
}

fn hash(src: &str) -> String {
    hex(&Sha256::digest(normalise(src)))
}

#[test]
fn contract_modules_match_v0() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join(DOC)).expect("read docs/contract/v0.md");
    let recorded = recorded(&doc);
    let actual: BTreeMap<String, Hashes> = MODULES
        .iter()
        .map(|m| {
            let src = std::fs::read_to_string(root.join(m)).unwrap_or_else(|e| panic!("{m}: {e}"));
            ((*m).to_owned(), (hash(&v01(&src)), hash(&src)))
        })
        .collect();
    let frozen = |m: &BTreeMap<String, Hashes>| -> BTreeMap<String, String> {
        m.iter().map(|(m, h)| (m.clone(), h.0.clone())).collect()
    };
    assert_eq!(
        frozen(&recorded),
        frozen(&actual),
        "v0.1 is closed: put an addition between the v0.2 marks, and start v1.md for anything else"
    );
    let table: String = actual
        .iter()
        .map(|(m, h)| format!("| `{m}` | `{}` | `{}` |\n", h.0, h.1))
        .collect();
    assert_eq!(
        recorded, actual,
        "the contract changed: record it in {DOC} (chapter 6) and replace the hash table with:\n{table}"
    );
}

/// The recorded v0.1 is the one phase 3 closed: these are the hashes of
/// `v0.md` as it stood then (the last column of the table may move, this may not).
#[test]
fn v01_is_the_closed_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join(DOC)).expect("read docs/contract/v0.md");
    let all: String = recorded(&doc)
        .iter()
        .map(|(m, h)| format!("{m} {}\n", h.0))
        .collect();
    assert_eq!(hex(&Sha256::digest(all)), V01);
}

#[test]
fn additions_are_cut_out_whole() {
    let old = "pub struct A {\n    pub a: u8,\n}\n";
    let new = "pub struct A {\n    pub a: u8,\n    // contract v0.2: begin\n    pub b: u8,\n    // contract v0.2: end\n}\n";
    assert_eq!(v01(new), old);
    assert_ne!(hash(new), hash(old));
    // An addition outside the marks is a change of v0.1.
    assert_ne!(
        v01("pub struct A {\n    pub a: u8,\n    pub b: u8,\n}\n"),
        old
    );
}

#[test]
fn normalise_ignores_comments_blank_lines_and_tests() {
    let a = "//! module\npub struct A; // kept\n\n/// doc\npub fn f() {}  \n#[cfg(test)]\nmod tests {}\n";
    let b = "pub struct A; // kept\npub fn f() {}";
    assert_eq!(normalise(a), b);
    assert_ne!(normalise("pub struct A;"), normalise("pub struct B;"));
}
