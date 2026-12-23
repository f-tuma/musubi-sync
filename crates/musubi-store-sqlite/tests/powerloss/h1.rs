//! H1 (docs/plan/phase3.md chapter 9): a kill between `write` and
//! `fdatasync`, a restart, and the client's repeats. The power loss itself
//! needs a device: `H1=1 scripts/powerloss/dm-log-writes.sh`.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use musubi_model::TenantId;

use super::{env, open, put, setup};

/// H1 of `scripts/powerloss/dm-log-writes.sh`, a no-op unless
/// `MUSUBI_PL_REPEAT=<file>` is set: the client after the kill. The file is
/// the killed [`powerloss_child`]'s output; every key it tried without an
/// answer is repeated with the same key on the node at `MUSUBI_PL_DIR`, as
/// `powerloss` does after a `kill` round, and each answer is printed as
/// `acked`, with a line `repeat <tenant> <key> new|duplicate` (`duplicate`:
/// the start found it in the tail). Then `musubi-pl: repeated N` on stderr, and the child waits for
/// its `kill -9` (the power loss), so nothing after the answers syncs.
#[test]
#[ignore = "a step of scripts/powerloss/dm-log-writes.sh"]
fn powerloss_repeat_child() {
    let Ok(file) = std::env::var("MUSUBI_PL_REPEAT") else {
        return;
    };
    let mut tried: Vec<(TenantId, String)> = vec![];
    let mut got: HashSet<(TenantId, String)> = HashSet::new();
    for l in std::fs::read_to_string(file).unwrap().lines() {
        let v: Vec<&str> = l.rsplit(" ... ").next().unwrap().split(' ').collect();
        match v[..] {
            ["try", t, k] => tried.push((t.parse().unwrap(), k.into())),
            ["acked", t, k, _] => {
                got.insert((t.parse().unwrap(), k.into()));
            }
            _ => {}
        }
    }
    tried.retain(|tk| !got.contains(tk));
    // A kill after `write` leaves at least the written batch unanswered.
    assert!(!tried.is_empty(), "nothing to repeat");
    let a = open(Path::new(&env("MUSUBI_PL_DIR"))).unwrap();
    for (t, key) in &tried {
        let (pos, new) = put(&a, *t, key).unwrap();
        println!("acked {t} {key} {}", pos.0);
        println!("repeat {t} {key} {}", if new { "new" } else { "duplicate" });
    }
    eprintln!("musubi-pl: repeated {}", tried.len());
    loop {
        std::thread::park();
    }
}

/// Runs the test `child` of this binary with its output in `out` until it
/// prints a line starting with `stop` to stderr, then kills it.
fn kill_at(child: &str, stop: &str, out: &Path, env: &[(&str, &Path)]) {
    let mut c = Command::new(std::env::current_exe().unwrap())
        .args([
            child,
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .envs(env.iter().copied())
        .env("MUSUBI_PL_ROUND", "0")
        .stdout(File::create(out).unwrap())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut before = vec![];
    let mut err = BufReader::new(c.stderr.take().unwrap()).lines();
    let stopped = err.by_ref().map(Result::unwrap).any(|l| {
        let stop = l.starts_with(stop);
        before.push(l);
        stop
    });
    c.kill().unwrap(); // SIGKILL
    c.wait().unwrap();
    assert!(stopped, "{child} ended before `{stop}`: {before:#?}");
}

/// What `dm-log-writes.sh` needs of its two children to test H1 at all: at
/// whichever write the kill lands, the start finds an unanswered accept in
/// the tail and answers its repeat from there.
#[test]
fn a_kill_after_any_write_leaves_an_accept_to_repeat() {
    for at in 41..=60 {
        let d = tempfile::tempdir().unwrap();
        let node = d.path().join("node");
        setup(&node);
        let (first, second) = (d.path().join("first"), d.path().join("second"));
        let point = format!("acceptlog-after-write:{at}");
        kill_at(
            "powerloss_child",
            "musubi-crashpoint: ",
            &first,
            &[
                ("MUSUBI_PL_DIR", &node),
                ("MUSUBI_PL_ACCEPTS_ONLY", Path::new("1")),
                ("MUSUBI_CRASH_AT", Path::new(&point)),
            ],
        );
        kill_at(
            "h1::powerloss_repeat_child",
            "musubi-pl: repeated ",
            &second,
            &[("MUSUBI_PL_DIR", &node), ("MUSUBI_PL_REPEAT", &first)],
        );
        let out = std::fs::read_to_string(&second).unwrap();
        assert!(
            out.lines()
                .any(|l| l.starts_with("repeat ") && l.ends_with(" duplicate")),
            "{point}: no repeat found its key in the tail: {out}"
        );
    }
}
