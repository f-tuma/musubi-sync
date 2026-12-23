//! No new marker of an unfinished place in the Rust sources of `crates/`:
//! a problem is fixed in the change that finds it. What was there before is
//! listed here with the package that removes it, and the list only shrinks.

use std::fs;
use std::path::Path;

/// Per package of the backlog of 2026-12-22, the start of each marker it
/// removes, one entry per occurrence. A place that turns out to be a permanent
/// limit is reworded as a plain guarantee instead (S22). The file is not
/// named, so a marker may move with its code.
const ALLOWED: &[(&str, &[&str])] = &[
    (
        "S2",
        &["shortcut: a delta interrupted before its last page"],
    ),
    (
        "S3b",
        &[
            "shortcut: until that retry, and for an exception the read",
            "shortcut: our own earlier write of the instance, applied",
        ],
    ),
    (
        "S5",
        &[
            "shortcut: an EMAIL alarm needs an ATTENDEE recipient the",
            "shortcut: VALARMs are only added to an item without any;",
            "shortcut: an end in another zone than the start is not",
            "shortcut: DTSTART and DUE in different zones are not",
        ],
    ),
    (
        "S5b",
        &[
            "shortcut: an item of exceptions only (an invitation to",
            "shortcut: a VTIMEZONE is generated for creates only;",
            "shortcut: a series without COUNT or UNTIL (or one reaching",
            "shortcut: without the recurrence core (the dependency",
        ],
    ),
    (
        "S6",
        &["shortcut: `last` stays unknown (None), so ended series are"],
    ),
    (
        "S7",
        &[
            "shortcut: a fixed guard at ~10× the first measurement",
            "shortcut: the follow-up delta after a full read journals",
            "shortcut: the follow-up delta after a full read journals",
        ],
    ),
    (
        "S9",
        &[
            "shortcut: only a new attendee needs the channel; a change",
            "shortcut: the `PARTSTAT` of any attendee is written, the",
            "shortcut: adding or removing attendees is the organizer",
            "shortcut: the account's calendar-user-address-set (RFC",
        ],
    ),
    ("S17", &["shortcut: a label needs an Apple group"]),
    (
        "S21",
        &[
            "shortcut: per process and per AccountId, so two daemons or",
            "shortcut: a series update with instances is located by the",
        ],
    ),
    (
        "S22",
        &[
            "shortcut: lost on restart; the report fails again and",
            "shortcut: a change between this GET and the write is",
            "shortcut: no pipelining, the next page is requested only",
            "shortcut: in-process only; two engine processes on one",
            "shortcut: held by discovery, and by removal while it marks",
            "shortcut: People derives `displayName` itself (output",
            "shortcut: a change between this get and the delete is lost",
            "shortcut: a DATE value on a timed series stands for",
            "shortcut: a vCard is one component; a nested BEGIN (vCard",
            "shortcut: vCard 2.1 quoted-printable soft breaks and bare",
            "shortcut: one key form for every provider; K6 maps it to",
            "shortcut: no switch for the commit record in the next",
            "shortcut: 1 ms is the plan's unmeasured default; Z4 sets",
            "shortcut: a node that acknowledged more than 2^40",
            "shortcut: a non-UTF-8 path takes the plain read-only open,",
            "shortcut: series past this are left out until",
            "shortcut: SystemRandom fails only without an OS RNG, where",
            "shortcut: series whose index ends inside the window are",
            "shortcut: serve errors end the task silently; tests then",
            "shortcut: TZID and floating times are widened by 14 h",
            "shortcut: serve errors end the task silently; tests then",
            "shortcut: any day from the series start at its local time",
            "shortcut: a timeout detects LazyFS hanging (seen once in",
            "shortcut: busy-polls with a no-op waker; use a real",
        ],
    ),
    (
        "phase 4",
        &[
            "shortcut: the page's codec alone decides what is",
            "shortcut: the canonical JSON stands in for the provider",
        ],
    ),
];

/// Rust sources of the crates as `(path, text)`, without vendored code, whose
/// comments are upstream's.
fn sources(dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).expect("read a source directory") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if entry.file_type().expect("file type").is_dir() {
            if entry.file_name() != "vendor" {
                sources(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = fs::read_to_string(&path).expect("read a source file");
            out.push((path.display().to_string(), text));
        }
    }
}

/// The marker in the comment of `line`, up to the end of the line.
fn marker(line: &str) -> Option<&str> {
    let comment = &line[line.find("//").into_iter().chain(line.find("/*")).min()?..];
    let word = |w: &str| {
        comment.match_indices(w).map(|(i, _)| i).find(|&i| {
            let part = |c: char| c.is_alphanumeric() || c == '_';
            !comment[..i].ends_with(part) && !comment[i + w.len()..].starts_with(part)
        })
    };
    let lower = comment.to_ascii_lowercase();
    let at = [lower.find("shortcut:"), word("TODO"), word("FIXME")];
    Some(&comment[at.into_iter().flatten().min()?..])
}

/// What is wrong: markers beyond `allowed`, and entries of `allowed` whose
/// marker is gone.
fn problems(sources: &[(String, String)], allowed: &[(&str, &[&str])]) -> Vec<String> {
    let mut left: Vec<_> = allowed
        .iter()
        .flat_map(|(package, starts)| starts.iter().map(move |s| (*s, *package)))
        .collect();
    let mut out = Vec::new();
    for (path, text) in sources {
        for (n, line) in text.lines().enumerate() {
            let Some(found) = marker(line) else { continue };
            match left.iter().position(|(start, _)| found.starts_with(start)) {
                Some(i) => drop(left.remove(i)),
                None => out.push(format!("{path}:{}: fix it now: {found}", n + 1)),
            }
        }
    }
    out.extend(
        left.iter()
            .map(|(start, package)| format!("gone, delete its entry ({package}): {start}")),
    );
    out
}

#[test]
fn no_new_markers() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates");
    let mut found = Vec::new();
    sources(crates, &mut found);
    let problems = problems(&found, ALLOWED);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn new_repeated_and_removed_markers_are_reported() {
    // Put together here, so that this file holds no marker itself.
    let line = |word: &str, rest: &str| format!("let x = 1; {} {word}{rest}\n", "//");
    let check = |text: String| problems(&[("a.rs".into(), text)], &[("S1", &["shortcut: known"])]);

    let known = line("shortcut:", " known, upgrade later");
    assert_eq!(check(known.clone()), [""; 0]);
    for (word, rest) in [
        ("shortcut:", " new"),
        ("Shortcut:", " new"),
        ("TODO", " x"),
        ("FIXME", "(me): x"),
    ] {
        let out = check(known.clone() + &line(word, rest));
        assert_eq!(out, [format!("a.rs:2: fix it now: {word}{rest}")]);
    }
    assert_eq!(check(known.repeat(2)).len(), 1, "one entry, one marker");
    assert_eq!(
        check(line("VTODO", " is a component") + "const TODO: u8 = 1;\n"),
        ["gone, delete its entry (S1): shortcut: known"]
    );
}
