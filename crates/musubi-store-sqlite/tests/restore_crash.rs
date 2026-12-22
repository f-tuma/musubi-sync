//! `kill -9` of `musubi-syncd restore` (`datadir::restore`, plan 3.5) at each
//! of its crash points, then the rerun the start error asks for; and of a
//! backup, which must not leave anything a restore accepts under its name.
//!
//! The test binary re-runs itself as the child (`restore_crash_child`, a
//! no-op unless `MUSUBI_RC_DATA` is set), which parks at the crash point
//! named by `MUSUBI_CRASH_AT` until it is killed. The rerun must finish with
//! the marker and lost keys of a restore that was never interrupted, and
//! keep a log set aside by `discard_log`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::Timestamp;
use musubi_model::store::{Cmd, CmdKind};
use musubi_model::{ControlStore, Storage as _, TenantId};
use musubi_store_sqlite::acceptlog::{AcceptLog, Options, RESTORE_GAP};
use musubi_store_sqlite::backup::{self, BackupError};
use musubi_store_sqlite::datadir::{self, RestoreError, Restored, StartRefused};
use musubi_store_sqlite::outbox::{IdemHit, Outbox};
use musubi_store_sqlite::{SqliteControl, SqliteStorage};

const T: TenantId = TenantId::from_u128(0xA);
const KEYS: [&str; 3] = ["k0", "k1", "k2"];
const POINTS: [&str; 4] = [
    "restore-flagged",
    "restore-marked",
    "restore-tenant",
    "restore-control",
];

/// The data directory `dir/node` with the tenant `T`.
fn node(dir: &Path) -> SqliteStorage {
    let node = dir.join("node");
    let storage = SqliteStorage::new(&node, 1).unwrap();
    storage.create_tenant(T).unwrap();
    SqliteControl::open(&node.join("control.db"))
        .unwrap()
        .insert_tenant(T)
        .unwrap();
    storage
}

/// Backs `dir/node` up to `dir/backup`, taken at log head `head`.
fn back_up(dir: &Path, storage: &SqliteStorage, head: u64) -> Result<usize, BackupError> {
    backup::copy(&dir.join("node"), storage, &dir.join("backup"))?.finish(head)
}

/// A backup of `T` (`backup_log_head` = `head`) in `dir/backup`, and
/// in `dir/data` a log holding an `Accept` of every key at positions 1-3.
fn setup(dir: &Path, head: u64) {
    back_up(dir, &node(dir), head).unwrap();
    let (log, _) = AcceptLog::open(Options::new(dir.join("data/accept-log"), 7)).unwrap();
    for k in KEYS {
        accept(&log, k);
    }
    log.close().unwrap();
}

fn accept(log: &AcceptLog, k: &str) {
    let cmd = Cmd {
        tenant: T,
        kind: CmdKind::Accept {
            idem_key: k.into(),
            request_hash: [0; 32],
        },
        body: k.as_bytes().to_vec(),
    };
    log.submit(cmd).unwrap().wait().unwrap();
}

fn restore(dir: &Path, discard: bool) -> Result<Restored, RestoreError> {
    let data = dir.join("data");
    datadir::restore(
        &data,
        &data.join("musubi.lock"),
        &dir.join("backup"),
        &data.join("accept-log"),
        discard,
        Timestamp::now(),
    )
}

#[test]
fn restore_crash_child() {
    let Ok(dir) = std::env::var("MUSUBI_RC_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    if std::env::var("MUSUBI_RC_BACKUP").is_ok() {
        let storage = SqliteStorage::new(&dir.join("node"), 1).unwrap();
        back_up(dir, &storage, 0).unwrap();
    } else {
        restore(dir, std::env::var("MUSUBI_RC_DISCARD").is_ok()).unwrap();
    }
    panic!("the child passed its crash point");
}

/// Kills a restore of `dir` parked at `point`.
fn interrupt(dir: &Path, point: &str, discard: bool) {
    kill_at(dir, point, discard.then_some("MUSUBI_RC_DISCARD"));
    let data = dir.join("data");
    let e = datadir::check_start(&data, &data.join("accept-log")).err();
    assert!(
        matches!(e, Some(StartRefused::RestoreInterrupted(_))),
        "{point}: {e:?}"
    );
}

/// Kills the child working on `dir`, with `flag` in its environment, parked
/// at `point`.
fn kill_at(dir: &Path, point: &str, flag: Option<&str>) {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "restore_crash_child",
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("MUSUBI_RC_DIR", dir)
    .env("MUSUBI_CRASH_AT", point)
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    if let Some(flag) = flag {
        c.env(flag, "1");
    }
    let mut child = c.spawn().unwrap();
    let err = BufReader::new(child.stderr.take().unwrap());
    let want = format!("musubi-crashpoint: {point}");
    let mut seen = Vec::new();
    for l in err.lines() {
        let l = l.unwrap();
        if l == want {
            break;
        }
        seen.push(l);
    }
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "{point}: the child ended: {seen:?}");
}

/// Killed after `control.db` was copied and just before the rename, a backup
/// does not have its name; the first one is refused under any name. Once the
/// leftover is deleted the next run makes a backup that restores.
#[test]
fn a_killed_backup_does_not_get_its_name() {
    for point in ["backup", "backup-recorded"] {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let storage = node(dir);
        kill_at(dir, point, Some("MUSUBI_RC_BACKUP"));
        let (to, partial) = (dir.join("backup"), dir.join("backup.partial"));
        assert!(!to.exists(), "{point}");
        std::fs::create_dir(dir.join("data")).unwrap();
        if point == "backup" {
            std::fs::rename(&partial, &to).unwrap();
            let e = restore(dir, false).unwrap_err();
            assert!(
                matches!(e, RestoreError::Backup(BackupError::NoRecord(_))),
                "{e}"
            );
            std::fs::rename(&to, &partial).unwrap();
        }
        let e = back_up(dir, &storage, 0).unwrap_err();
        assert!(matches!(e, BackupError::PartialExists(_)), "{point}: {e}");
        std::fs::remove_dir_all(&partial).unwrap();
        back_up(dir, &storage, 0).unwrap();
        assert_eq!(restore(dir, false).unwrap().tenants, 1, "{point}");
        started(dir);
    }
}

/// The keys the restore marked lost in `T`'s outbox.
fn lost_in_outbox(dir: &Path) -> HashSet<String> {
    let o = Outbox::open(&dir.join(format!("data/tenants/{T}/outbox.db"))).unwrap();
    KEYS.iter()
        .filter(|k| matches!(o.idem_lookup(k).unwrap(), Some(IdemHit::Lost { .. })))
        .map(|k| k.to_string())
        .collect()
}

fn started(dir: &Path) {
    let data = dir.join("data");
    datadir::check_start(&data, &data.join("accept-log")).unwrap();
}

#[test]
fn a_rerun_after_each_crash_point_finishes_the_restore() {
    let all: HashSet<String> = KEYS.iter().map(|k| k.to_string()).collect();
    for point in POINTS {
        let d = tempfile::tempdir().unwrap();
        setup(d.path(), 0);
        interrupt(d.path(), point, false);
        let done = restore(d.path(), false).unwrap();
        assert_eq!(done.marker.r.0, 3, "{point}");
        let lost: HashSet<String> = done.marker.lost[&T]
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(lost, all, "{point}: lost keys");
        assert_eq!(lost_in_outbox(d.path()), all, "{point}: lost in the outbox");
        started(d.path());
    }
}

#[test]
fn a_rerun_keeps_a_discarded_log() {
    for point in POINTS {
        let d = tempfile::tempdir().unwrap();
        // The log (head 3) is behind the backup: set aside.
        setup(d.path(), 100);
        interrupt(d.path(), point, true);
        let done = restore(d.path(), true).unwrap();
        assert_eq!(done.marker.r.0, 100 + RESTORE_GAP, "{point}");
        let aside: Vec<PathBuf> = std::fs::read_dir(d.path().join("data"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("accept-log.discarded-")
            })
            .collect();
        assert_eq!(aside.len(), 1, "{point}: {aside:?}");
        // Only the first crash point comes before the log is set aside.
        assert_eq!(
            done.marker.discarded.is_some(),
            point == "restore-flagged",
            "{point}"
        );
        assert!(lost_in_outbox(d.path()).is_empty(), "{point}");
        started(d.path());
    }
}

/// A node that ignores the flag (a binary from before it) started on the
/// directory of an interrupted restore and accepted a write: the rerun
/// refuses and deletes nothing.
#[test]
fn a_rerun_after_a_node_accepted_writes_deletes_nothing() {
    let d = tempfile::tempdir().unwrap();
    setup(d.path(), 0);
    interrupt(d.path(), "restore-control", false);
    let data = d.path().join("data");
    let (log, _) = AcceptLog::open(Options::new(data.join("accept-log"), 7)).unwrap();
    accept(&log, "k3");
    log.close().unwrap();
    let before = tree(&data);
    let e = restore(d.path(), false).unwrap_err();
    assert!(
        matches!(
            e,
            RestoreError::LogChanged {
                r: 3,
                log_id: 7,
                found: Some((7, 4)),
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(tree(&data), before, "nothing deleted");
    assert!(data.join("control.db").exists() && data.join(format!("tenants/{T}")).exists());
}

/// Every path under `dir`.
fn tree(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(tree(&p));
        }
        out.push(p);
    }
    out.sort();
    out
}
