//! A key freed by pruning and taken again right before the power loss
//! (docs/plan/phase3.md 3.3), and a barrier repeated after a kill.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use musubi_model::store::{CmdKind, DeliveryState, OutcomeBody, Pos, SentBody};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::acceptlog::Acceptor;
use musubi_store_sqlite::outbox::{Outbox, OutboxStep};

use musubi_testkit::lazyfs::Lazy;

use rusqlite::config::DbConfig;

use super::{NOW, PL1, open, options, outbox, put, submit, tenant};

/// Delivered, and pruned by the accept log.
const KEY: &str = "pruned";
/// Failed for good, and pruned by `Maintain`.
const FAILED: &str = "failed";

/// Settles the mutations of [`KEY`] and [`FAILED`], prunes each past its
/// window, accepts the keys again and waits for its `kill -9`. A no-op unless `MUSUBI_PL_PRUNE` is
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
    let settle = |key: &str, state: DeliveryState| {
        let (mutation, _) = put(&a, t, key).unwrap();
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
            state,
            outcome: None,
        };
        submit(&a, t, CmdKind::Outcome, done.encode().unwrap());
        mutation
    };
    let again = |key: &str, old: Pos| {
        let (again, new) = put(&a, t, key).unwrap();
        assert!(new && again > old);
        again.0
    };
    let delivered = settle(KEY, DeliveryState::Synced);
    let failed = settle(FAILED, DeliveryState::Failed);
    assert_eq!(a.prune().unwrap(), 1);
    let delivered = again(KEY, delivered);
    // Its own commit is the last one of the outbox: nothing after it makes it
    // durable by chance.
    let before = Timestamp::now() + SignedDuration::from_secs(1);
    let step = OutboxStep::PruneEnded { before, limit: 10 };
    (a.outbox_writer())(t, step).unwrap();
    let failed = again(FAILED, failed);
    eprintln!("musubi-pl: again {delivered} {failed}");
    loop {
        std::thread::park();
    }
}

/// Both prunings are durable before the key is free: after the power loss the
/// node at `node` starts, and each key holds its second mutation only.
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
    let again: Vec<Pos> = again.split(' ').map(|p| Pos(p.parse().unwrap())).collect();
    assert_eq!(again.len(), 2);
    for (key, pos) in [KEY, FAILED].into_iter().zip(again) {
        assert_eq!(put(&a, tenant(0), key).unwrap(), (pos, false));
    }
    a.close().unwrap();
}

/// A barrier over values already there makes them durable: a process killed
/// between its write and its sync left them, which no sync stands for here.
pub fn check_repeated_barrier(lazy: &mut Lazy, node: &Path) {
    let t = tenant(1);
    let path = node.join("tenants").join(t.to_string()).join("outbox.db");
    let c = outbox(node, t);
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    c.pragma_update(None, "synchronous", "NORMAL").unwrap();
    for k in ["applied", "durable"] {
        c.execute(
            "INSERT INTO meta VALUES (?1, 7) ON CONFLICT(k) DO UPDATE SET v = 7",
            [k],
        )
        .unwrap();
    }
    drop(c);
    let mut o = Outbox::open(&path).unwrap();
    assert_eq!(o.durability_barrier(7).unwrap(), 7);
    drop(o);
    lazy.clear_cache();
    let m = Outbox::read_meta(&path).unwrap();
    assert_eq!((m.applied, m.durable), (7, 7), "the barrier did not sync");
}

/// A barrier that folds a large WAL into the file keeps what it made durable,
/// and so does the next one, whose frames start the WAL anew.
pub fn check_folded_wal(lazy: &mut Lazy, node: &Path) {
    let t = tenant(1);
    let path = node.join("tenants").join(t.to_string()).join("outbox.db");
    let wal = path.with_file_name("outbox.db-wal");
    let mut o = Outbox::open(&path).unwrap();
    let c = outbox(node, t);
    c.execute_batch(
        "CREATE TABLE fill(b); INSERT INTO fill VALUES (zeroblob(400000)); DROP TABLE fill;",
    )
    .unwrap();
    drop(c);
    assert!(std::fs::metadata(&wal).unwrap().len() > 400_000);
    for through in [8, 9] {
        assert_eq!(o.durability_barrier(through).unwrap(), through);
        if through == 8 {
            assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0, "not folded");
        }
        drop(o);
        lazy.clear_cache();
        let m = Outbox::read_meta(&path).unwrap();
        assert_eq!((m.applied, m.durable), (through, through));
        o = Outbox::open(&path).unwrap();
    }
}
