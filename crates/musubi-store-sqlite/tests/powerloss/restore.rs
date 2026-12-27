//! The backup and restore of a node between two power losses (plan 3.5).

use std::path::Path;
use std::process::Command;

use musubi_store_sqlite::acceptlog::log_head;
use musubi_store_sqlite::{SqliteStorage, backup, datadir};

use super::{NOW, TENANTS};

/// `musubi-syncd backup` and `restore` (plan 3.5), a no-op unless
/// `MUSUBI_PL_RESTORE` is set. The first run backs the node up to `backup`
/// and moves it aside to `old`, keeping its log in the node. Then
/// [`datadir::restore`], the restore of `musubi-syncd`, fills the node from
/// the backup; a run after an interrupted one is the operator's rerun. The
/// power loss in between leaves of the backup only what it synced.
/// Prints `restored R` once it returns.
#[test]
#[ignore = "the child of powerloss"]
fn powerloss_restore_child() {
    let Ok(node) = std::env::var("MUSUBI_PL_RESTORE") else {
        return;
    };
    let node = Path::new(&node);
    let backup = node.with_file_name("backup");
    let log = node.join("accept-log");
    let sync = |d: &Path| std::fs::File::open(d).unwrap().sync_all().unwrap();
    let old = node.with_file_name("old");
    if !backup.exists() {
        let partial = node.with_file_name("backup.partial");
        if partial.exists() {
            std::fs::remove_dir_all(&partial).unwrap();
        }
        let storage = SqliteStorage::new(node, TENANTS as usize).unwrap();
        let copied = backup::copy(node, &storage, &backup).unwrap();
        let (_, head) = log_head(&log).unwrap().expect("the node's log");
        assert_eq!(copied.finish(head.0).unwrap(), TENANTS as usize);
    }
    if !old.exists() {
        std::fs::rename(node, &old).unwrap();
        sync(node.parent().unwrap());
    }
    if !node.exists() {
        std::fs::create_dir(node).unwrap();
        sync(node.parent().unwrap());
    }
    if old.join("accept-log").exists() {
        std::fs::rename(old.join("accept-log"), &log).unwrap();
        sync(&old);
        sync(node);
    }
    let done = datadir::restore(
        node,
        &node.join("musubi.lock"),
        &backup,
        &log,
        false,
        NOW.parse().unwrap(),
    )
    .unwrap();
    // Every round ends with everything applied: the restore loses no key.
    assert!(done.marker.lost.is_empty());
    println!("restored {}", done.marker.r.0);
}

/// Runs [`powerloss_restore_child`] to its end; returns `R`.
pub(super) fn rerun_restore(exe: &Path, node: &Path) -> u64 {
    let out = Command::new(exe)
        .args([
            "restore::powerloss_restore_child",
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_PL_RESTORE", node)
        .env_remove("MUSUBI_CRASH_AT")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the restore failed: {out:?}");
    stdout
        .lines()
        .find_map(|l| l.rsplit(" ... ").next()?.strip_prefix("restored "))
        .unwrap_or_else(|| panic!("no `restored` in {stdout}"))
        .parse()
        .unwrap()
}
