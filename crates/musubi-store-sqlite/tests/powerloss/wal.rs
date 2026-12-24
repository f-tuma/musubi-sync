//! A commit of `main.db` that returned survives a power loss at that instant:
//! `WAL=1 scripts/powerloss/dm-log-writes.sh`. LazyFS cannot show it: there
//! `fdatasync` always stores the whole file, its size included.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use musubi_model::{Storage, TenantStore};
use musubi_store_sqlite::SqliteStorage;

#[path = "../common/mod.rs"]
mod common;
use common::{TENANT, collection, event, page};

/// Commits in each of the child's two halves.
const HALF: u64 = 40;

/// Creates a tenant at `MUSUBI_PL_WAL_DIR` and writes one item per commit,
/// each followed by the mark `c<items>` on the device-mapper target
/// `MUSUBI_PL_MARK`. A no-op without them. In the first half the WAL grows and
/// is written ahead, in the second it starts over all the time.
#[test]
#[ignore = "a step of scripts/powerloss/dm-log-writes.sh"]
fn powerloss_wal_child() {
    let (Ok(dir), Ok(target)) = (
        std::env::var("MUSUBI_PL_WAL_DIR"),
        std::env::var("MUSUBI_PL_MARK"),
    ) else {
        return;
    };
    let dir = Path::new(&dir);
    let mut n = 0;
    for after in [Duration::from_secs(600), Duration::from_millis(50)] {
        let s = SqliteStorage::with_checkpoint_after(dir, 1, after).unwrap();
        if n == 0 {
            s.create_tenant(TENANT).unwrap();
        }
        let mut tn = s.open(TENANT).unwrap();
        let col = collection(&mut tn, "a");
        let ran = tn.passive_checkpoints();
        for _ in 0..HALF {
            n += 1;
            let item = event(&format!("e{n}"), "1", 1);
            tn.apply_page(&page(col, vec![item])).unwrap();
            let mark = Command::new("dmsetup")
                .args(["message", &target, "0", "mark", &format!("c{n}")])
                .status()
                .unwrap();
            assert!(mark.success(), "dmsetup: {mark}");
        }
        let ran = tn.passive_checkpoints() - ran;
        if ran == 0 {
            // The script runs on ext4, XFS and btrfs; only btrfs gains nothing.
            let fs = Command::new("stat")
                .args(["-f", "-c", "%T"])
                .arg(dir)
                .output();
            let btrfs = String::from_utf8(fs.unwrap().stdout).unwrap().trim() == "btrfs";
            let wal = dir.join(format!("tenants/{TENANT}/main.db-wal"));
            let len = wal.metadata().unwrap().len();
            assert_eq!(len.is_power_of_two(), !btrfs, "WAL of {len} bytes");
        }
        println!("powerloss-wal: commits={n} checkpoints={ran}");
        assert_eq!(ran > 0, after < Duration::from_secs(1), "{ran} checkpoints");
    }
}

/// `MUSUBI_PL_WAL_CHECK=<dir>` holds the state at the mark after commit
/// `MUSUBI_PL_WAL_COMMITS`: the tenant opens and has every item up to it.
#[test]
#[ignore = "a step of scripts/powerloss/dm-log-writes.sh"]
fn powerloss_wal_step() {
    let Ok(dir) = std::env::var("MUSUBI_PL_WAL_CHECK") else {
        return;
    };
    let commits: u64 = super::env("MUSUBI_PL_WAL_COMMITS").parse().unwrap();
    let s = SqliteStorage::new(Path::new(&dir), 1).unwrap();
    let tn = s.open(TENANT).unwrap();
    assert_eq!(tn.stats().unwrap().items, commits, "commits lost");
    drop(tn);
    let db = Path::new(&dir).join(format!("tenants/{TENANT}/main.db"));
    let check: String = rusqlite::Connection::open(db)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}
