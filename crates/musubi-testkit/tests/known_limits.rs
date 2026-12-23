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

/// The comments of a Rust source, line by line as `(line number, text)`. What
/// looks like a comment inside a string or character literal is none.
fn comments(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        // An identifier, taken whole: its last letter is no literal prefix.
        let word = rest
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let len = if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            block_comment(rest)
        } else if word > 0 {
            match &rest[..word] {
                "r" | "br" | "cr" => word + raw_string(&rest[word..]).unwrap_or(0),
                _ => word,
            }
        } else if c == '"' {
            1 + quoted(&rest[1..], '"')
        } else if c == '\'' {
            1 + char_literal(&rest[1..])
        } else {
            c.len_utf8()
        };
        if rest.starts_with("//") || rest.starts_with("/*") {
            let first = text[..at].matches('\n').count() + 1;
            let lines = rest[..len].lines().enumerate();
            out.extend(lines.map(|(n, l)| (first + n, l)));
        }
        at += len;
    }
    out
}

/// The length of the block comment `s` starts with; they nest.
fn block_comment(s: &str) -> usize {
    let (mut depth, mut at) = (0, 0);
    loop {
        let open = s[at..].starts_with("/*");
        if open || s[at..].starts_with("*/") {
            depth = if open { depth + 1 } else { depth - 1 };
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            let c = s[at..].chars().next().expect("a closed block comment");
            at += c.len_utf8();
        }
    }
}

/// The length of `s` up to and with the first `end` that is not escaped.
fn quoted(s: &str, end: char) -> usize {
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        if c == end {
            return i + c.len_utf8();
        }
        if c == '\\' {
            chars.next();
        }
    }
    panic!("a literal without its closing {end}");
}

/// The length of a raw string after its prefix: hashes, `"`, text, `"` and as
/// many hashes. `None` for anything else (a raw identifier, a name).
fn raw_string(s: &str) -> Option<usize> {
    let hashes = s.find(|c| c != '#')?;
    let text = s[hashes..].strip_prefix('"')?;
    let end = format!("\"{}", "#".repeat(hashes));
    let len = text.find(&end).expect("a closed raw string");
    Some(hashes + 1 + len + end.len())
}

/// The length of a character literal after its `'`, or 0 for a lifetime.
fn char_literal(s: &str) -> usize {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some('\\'), _) | (Some(_), Some('\'')) => quoted(s, '\''),
        _ => 0,
    }
}

/// The marker in a line of a comment, up to the end of the line: one of the
/// words in any case, `shortcut` only when it introduces a note.
fn marker(comment: &str) -> Option<&str> {
    let lower = comment.to_ascii_lowercase();
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let word = |w: &str, then: &[char]| {
        lower.match_indices(w).map(|(i, _)| i).find(|&i| {
            let after = &lower[i + w.len()..];
            !lower[..i].ends_with(part)
                && !after.starts_with(part)
                && (then.is_empty() || after.starts_with(then))
        })
    };
    let at = [
        word("shortcut", &[':', ',']),
        word("todo", &[]),
        word("fixme", &[]),
        word("hack", &[]),
    ];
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
        for (n, comment) in comments(text) {
            let Some(found) = marker(comment) else {
                continue;
            };
            match left.iter().position(|(start, _)| found.starts_with(start)) {
                Some(i) => drop(left.remove(i)),
                None => out.push(format!("{path}:{n}: fix it now: {found}")),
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

fn check(text: &str) -> Vec<String> {
    problems(
        &[("a.rs".into(), text.into())],
        &[("S1", &["shortcut: known"])],
    )
}

#[test]
fn new_repeated_and_removed_markers_are_reported() {
    let known = "let x = 1; // shortcut: known, upgrade later\n";
    assert_eq!(check(known), [""; 0]);
    assert_eq!(check(&known.repeat(2)).len(), 1, "one entry, one marker");
    assert_eq!(
        check("// VTODO is a component, hackney a cab, a shortcut a way\nconst TODO: u8 = 1;\n"),
        ["gone, delete its entry (S1): shortcut: known"]
    );
}

#[test]
fn every_form_of_a_marker_is_found() {
    for (text, found) in [
        ("// shortcut: new", "2: fix it now: shortcut: new"),
        (
            "/// Same Shortcut, and lost",
            "2: fix it now: Shortcut, and lost",
        ),
        ("//! TODO x", "2: fix it now: TODO x"),
        ("f(); // todo: x", "2: fix it now: todo: x"),
        ("// FIXME(me): x", "2: fix it now: FIXME(me): x"),
        ("// a HACK for x", "2: fix it now: HACK for x"),
        ("/* first\n   todo x */", "3: fix it now: todo x */"),
        ("/* a /* b */\n * hack */ f();", "3: fix it now: hack */"),
        // The literal before it ends where Rust ends it.
        (r#"f("\"", '"', '\'', 'x'); // todo"#, "2: fix it now: todo"),
        (
            r##"f(r"\", r#"""#, br"//"); // todo"##,
            "2: fix it now: todo",
        ),
        ("fn f<'a>(r#type: &'a u8) {} // todo", "2: fix it now: todo"),
    ] {
        let out = check(&format!("// shortcut: known\n{text}\n"));
        assert_eq!(out, [format!("a.rs:{found}")], "{text}");
    }
}

#[test]
fn a_literal_holds_no_comment() {
    for text in [
        r#"f("https://tasks.googleapis.com", "TODO list");"#,
        "f(\"PRODID:-//musubi//x\\r\\n\\\nUID:todo-1\");",
        r##"f(r#"a " // todo"#, br"/* hack", c"// fixme");"##,
        r#"f('"', "// todo", b'\'', "/* hack */");"#,
    ] {
        assert_eq!(check(&format!("// shortcut: known\n{text}\n")), [""; 0]);
    }
}
