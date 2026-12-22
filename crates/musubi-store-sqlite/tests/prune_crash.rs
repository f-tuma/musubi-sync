//! `kill -9` of a prune ([`TenantStore::prune`]) with a step written and not
//! committed: the store opens with the steps before it whole and nothing of
//! this one, and the next prune does the rest.
//!
//! The test binary re-runs itself as the child (`prune_crash_child`, a no-op
//! unless `MUSUBI_PC_DIR` is set), which parks at the crash point until it is
//! killed.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use common::{TENANT, TempDir, all, collection, event, journal, keys, page, prune, storage};
use musubi_model::{Seq, Storage, StoreError, TenantStore};
use musubi_store_sqlite::SqliteStorage;
use rusqlite::types::Value;

const MARK: &str = "musubi-crashpoint: prune";

#[test]
fn prune_crash_child() {
    let Ok(dir) = std::env::var("MUSUBI_PC_DIR") else {
        return;
    };
    let s = SqliteStorage::new(Path::new(&dir), 8).unwrap();
    prune(&mut s.open(TENANT).unwrap(), all());
    panic!("the prune passed its crash point");
}

/// Every row of the tables a prune touches.
fn rows(dir: &Path) -> Vec<Vec<Vec<Value>>> {
    let c = rusqlite::Connection::open(dir.join(format!("tenants/{TENANT}/main.db"))).unwrap();
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    ["meta", "changes", "placements", "items", "entities", "raw"]
        .iter()
        .map(|t| {
            let mut st = c.prepare(&format!("SELECT * FROM {t} ORDER BY 1")).unwrap();
            let n = st.column_count();
            st.query_map([], |r| (0..n).map(|i| r.get(i)).collect())
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        })
        .collect()
}

#[test]
fn a_prune_killed_in_its_first_step_changes_nothing() {
    killed_at(1, false);
}

/// The journal is two steps (its entries, then its end), items are the third.
#[test]
fn a_prune_killed_later_keeps_its_whole_steps() {
    killed_at(3, true);
}

/// Kills a prune in its step `n`; `journal_gone`: the steps before it removed
/// the journal.
fn killed_at(n: u32, journal_gone: bool) {
    let d = TempDir::new();
    {
        let s = storage(d.path());
        let mut t = s.open(TENANT).unwrap();
        let col = collection(&mut t, "cal");
        t.apply_page(&page(col, vec![event("a", "1", 0), event("b", "1", 0)]))
            .unwrap();
        t.apply_page(&page(col, vec![event("a", "2", 0)])).unwrap();
        let mut rm = page(col, vec![]);
        rm.removals = keys(&["b"]);
        t.apply_page(&rm).unwrap();
    }
    let before = rows(d.path());

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "prune_crash_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_PC_DIR", d.path())
        .env("MUSUBI_CRASH_AT", format!("prune:{n}"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = BufReader::new(child.stderr.take().unwrap());
    let mut seen = Vec::new();
    let mut parked = false;
    for l in err.lines() {
        let l = l.unwrap();
        if l == MARK {
            parked = true;
            break;
        }
        seen.push(l);
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(parked, "the child ended: {seen:?}");

    let after = rows(d.path());
    if journal_gone {
        assert_ne!(after[0], before[0], "`meta` has the new oldest cursor");
        assert!(after[1].is_empty() && !before[1].is_empty());
        assert_eq!(after[2..], before[2..]);
    } else {
        assert_eq!(after, before);
    }
    let s = SqliteStorage::new(d.path(), 8).unwrap();
    let mut t = s.open(TENANT).unwrap();
    let head = t.head().unwrap();
    if !journal_gone {
        assert_eq!(journal(&t, Seq(0)).last().unwrap().seq, head);
    }
    let info = prune(&mut t, all());
    assert_eq!((info.tombstones, info.raw, info.oldest), (3, 2, head));
    assert!(matches!(
        t.changes(Seq(0), 10),
        Err(StoreError::CursorTooOld { oldest }) if oldest == head
    ));
}
