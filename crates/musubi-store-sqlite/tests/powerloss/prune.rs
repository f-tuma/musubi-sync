//! A key freed by pruning and taken again right before the power loss
//! (docs/plan/phase3.md 3.3).

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use musubi_model::store::{CmdKind, DeliveryState, OutcomeBody, Pos, SentBody};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::acceptlog::Acceptor;

use musubi_testkit::lazyfs::Lazy;

use super::{NOW, PL1, open, options, put, submit, tenant};

const KEY: &str = "pruned";

/// Settles the mutation of [`KEY`], prunes it past the window, accepts the
/// key again and waits for its `kill -9`. A no-op unless `MUSUBI_PL_PRUNE` is
/// set.
#[test]
#[ignore = "the child of powerloss"]
fn powerloss_prune_child() {
    let Ok(node) = std::env::var("MUSUBI_PL_PRUNE") else {
        return;
    };
    let node = Path::new(&node);
    let at: Timestamp = NOW.parse().unwrap();
    let mut o = options(node);
    o.clock = Arc::new(move || at + SignedDuration::from_hours(25));
    let control = SqliteControl::open(&node.join("control.db")).unwrap();
    let a = Acceptor::open(Arc::new(control), o).unwrap();
    let t = tenant(0);
    let (mutation, _) = put(&a, t, KEY).unwrap();
    let sent = SentBody {
        mutation,
        placement: PL1,
        at,
        write: None,
    };
    submit(&a, t, CmdKind::Sent, sent.encode().unwrap());
    let done = OutcomeBody {
        mutation,
        placement: PL1,
        state: DeliveryState::Synced,
        outcome: None,
    };
    submit(&a, t, CmdKind::Outcome, done.encode().unwrap());
    assert_eq!(a.prune().unwrap(), 1);
    let (again, new) = put(&a, t, KEY).unwrap();
    assert!(new && again > mutation);
    eprintln!("musubi-pl: again {}", again.0);
    loop {
        std::thread::park();
    }
}

/// The pruning is durable before the key is free: after the power loss the
/// node at `node` starts, and the key holds the second mutation only.
pub fn check_pruned_key(exe: &Path, lazy: &mut Lazy, node: &Path) {
    let mut child = Command::new(exe)
        .args([
            "prune::powerloss_prune_child",
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_PL_PRUNE", node)
        .env_remove("MUSUBI_CRASH_AT")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut seen = vec![];
    let again = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .find_map(|l| {
            let l = l.unwrap();
            let pos = l.strip_prefix("musubi-pl: again ").map(str::to_owned);
            seen.push(l);
            pos
        });
    child.kill().unwrap(); // SIGKILL
    child.wait().unwrap();
    let again = again.unwrap_or_else(|| panic!("the prune child ended: {}", seen.join("\n")));
    lazy.clear_cache();
    let a = open(node).unwrap_or_else(|e| panic!("the start after a pruned key: {e}"));
    let again = Pos(again.parse().unwrap());
    assert_eq!(put(&a, tenant(0), KEY).unwrap(), (again, false));
    a.close().unwrap();
}
