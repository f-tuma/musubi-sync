//! A tenant whose `outbox.db` was lost is refused, its records stay in the
//! accept log, the other tenants go on, and the operator gets it back with
//! the original file or by accepting the loss.
#![allow(dead_code)]

include!("acceptlog/node.rs");
#[path = "common/mod.rs"]
mod common;

use common::{collection, event, page};
use musubi_model::control::{JobKind, JobSpec, Lane};
use musubi_model::{Storage, StoreError, TenantStore};
use musubi_store_sqlite::SqliteStorage;
use musubi_store_sqlite::acceptlog::Acceptor as Log;
use musubi_store_sqlite::outbox_loss::{LossError, accept_outbox_loss};
use musubi_testkit::store::downgrade_to_main_v3;

fn open_storage(dir: &Path) -> SqliteStorage {
    SqliteStorage::new(dir, 8).unwrap()
}

/// A node with a storage and the whole tenants A and B.
fn node(dir: &Path) -> (Node, SqliteStorage) {
    let n = Node::new(dir, &[]);
    let s = open_storage(dir);
    for t in [A, B] {
        s.create_tenant(t).unwrap();
        n.control.insert_tenant(t).unwrap();
    }
    (n, s)
}

/// The accept log of `n`, refusing the same tenants as `s`.
fn log(n: &Node, s: &SqliteStorage) -> Log {
    let mut o = n.options();
    o.lost = s.lost_outboxes();
    Acceptor::open(n.control.clone(), o).unwrap()
}

/// Moves the outbox of `t` with its WAL files away.
fn lose(n: &Node, t: TenantId, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in ["outbox.db", "outbox.db-wal", "outbox.db-shm"] {
        let from = n.outbox(t).with_file_name(f);
        if from.exists() {
            std::fs::rename(from, to.join(f)).unwrap();
        }
    }
}

fn put_back(n: &Node, t: TenantId, from: &Path) {
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), n.outbox(t).with_file_name(e.file_name())).unwrap();
    }
}

fn main_db(n: &Node, t: TenantId) -> PathBuf {
    n.outbox(t).with_file_name("main.db")
}

fn sql(db: &Path, sql: &str) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

fn number(db: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn refused(e: &StoreError) -> bool {
    matches!(e, StoreError::Corrupt(why) if why.contains("outbox.db"))
}

/// Refused at the start: no empty file appears, nothing is accepted, the
/// other tenant works and rotates without losing a record of the refused one;
/// the original file brings everything back.
#[test]
fn a_tenant_without_its_outbox_is_refused_and_the_original_brings_it_back() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    let a = log(&n, &s);
    let (a1, _) = put(&a, A, "a1", 1).unwrap();
    a.close().unwrap();
    drop(s);
    let away = d.path().join("away");
    lose(&n, A, &away);

    let s = open_storage(d.path());
    let a = log(&n, &s);
    assert!(refused(&s.open(A).err().unwrap()));
    assert!(s.backup(A, &d.path().join("copy")).is_err());
    let head = a.log().unwrap().acked();
    assert!(matches!(put(&a, A, "a2", 1), Err(AcceptLogError::Store(e)) if refused(&e)));
    assert_eq!(a.log().unwrap().acked(), head, "nothing reached the log");
    s.open(B).unwrap();
    for k in ["b1", "b2", "b3"] {
        assert!(put(&a, B, k, 1).unwrap().1);
    }
    applied(&a);
    assert!(n.segments()[0] <= a1.0, "the records of A are kept");
    assert!(!n.outbox(A).exists(), "no empty outbox was made");
    // Back under the running node: still refused until the restart.
    put_back(&n, A, &away);
    assert!(refused(&s.open(A).err().unwrap()));
    a.close().unwrap();
    drop(s);

    let s = open_storage(d.path());
    let a = log(&n, &s);
    s.open(A).unwrap();
    assert_eq!(put(&a, A, "a1", 1).unwrap(), (a1, false));
    assert!(put(&a, A, "a2", 1).unwrap().1);
    a.close().unwrap();
}

/// Lost under a running node: records accepted before stay in the log and the
/// applier goes on for the others; the original replays them.
#[test]
fn an_outbox_lost_under_a_running_node_stops_only_its_tenant() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    let a = log(&n, &s);
    put(&a, A, "a1", 1).unwrap();
    applied(&a);
    s.open(A).unwrap();
    let away = d.path().join("away");
    lose(&n, A, &away);
    assert!(refused(&s.open(A).err().unwrap()), "a cached tenant too");
    assert!(put(&a, A, "a2", 1).is_err());
    let (b, _) = put(&a, B, "b1", 1).unwrap();
    applied(&a);
    assert_eq!(n.meta(B).applied, b.0);
    a.close().unwrap();
    assert!(!n.outbox(A).exists());
}

/// An earlier version left an empty outbox in place of the lost one: the
/// tenant is refused, unless the log still has the record to replay.
#[test]
fn an_empty_outbox_in_place_of_a_lost_one_is_refused() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    let a = log(&n, &s);
    let (a1, _) = put(&a, A, "a1", 1).unwrap();
    put(&a, B, "b1", 1).unwrap();
    applied(&a);
    a.close().unwrap();
    assert!(n.segments()[0] > a1.0, "a1 left the log");
    sql(
        &main_db(&n, A),
        &format!("UPDATE meta SET v = {} WHERE k = 'projected'", a1.0),
    );
    lose(&n, A, &d.path().join("away"));
    Outbox::create(&n.outbox(A)).unwrap();
    drop(s);

    let s = open_storage(d.path());
    let a = log(&n, &s);
    assert!(refused(&s.open(A).err().unwrap()));
    assert!(put(&a, B, "b2", 1).unwrap().1);
    a.close().unwrap();
    drop(s);

    let done = accept(&n, A).unwrap();
    assert!(done.aside[0].exists(), "the empty file is kept");
    let s = open_storage(d.path());
    let a = log(&n, &s);
    s.open(A).unwrap();
    a.close().unwrap();
}

const FILES: [&str; 3] = ["outbox.db", "outbox.db-wal", "outbox.db-shm"];

/// The files of the tenant's directory with their content, by name.
fn files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    entries
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read(e.path()).unwrap())
        })
        .collect()
}

/// Every combination of the outbox's three files left. With `outbox.db` the
/// tenant has its change, from the log if its WAL is gone. Without it the
/// tenant is refused, not created anew, not backed up, nothing of it is
/// changed, and accepting the loss keeps what was left under another name.
#[test]
fn every_combination_of_the_outbox_files() {
    for left in 0..8 {
        let kept: Vec<&str> = (0..3)
            .filter(|i| left & (1 << i) != 0)
            .map(|i| FILES[i])
            .collect();
        let d = TempDir::new().unwrap();
        let (n, s) = node(d.path());
        let a = log(&n, &s);
        let (a1, _) = put(&a, A, "a1", 1).unwrap();
        a.close().unwrap();
        drop(s);
        let dir = n.dir.join("tenants").join(A.to_string());
        for f in FILES {
            assert!(dir.join(f).exists(), "{f} stays after a close");
            if !kept.contains(&f) {
                std::fs::remove_file(dir.join(f)).unwrap();
            }
        }
        let before = files(&dir);

        let s = open_storage(d.path());
        if kept.contains(&"outbox.db") {
            let a = log(&n, &s);
            s.open(A).unwrap();
            assert_eq!(put(&a, A, "a1", 1).unwrap(), (a1, false), "{kept:?}");
            assert_eq!(n.meta(A).applied, a1.0, "{kept:?}");
            a.close().unwrap();
            continue;
        }
        assert!(refused(&s.open(A).err().unwrap()), "{kept:?}");
        assert!(refused(&s.check_outbox(A).unwrap_err()), "{kept:?}");
        assert!(matches!(s.create_tenant(A), Err(StoreError::AlreadyExists)));
        let copy = d.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        assert!(refused(&s.backup(A, &copy).unwrap_err()), "{kept:?}");
        let a = log(&n, &s);
        assert!(put(&a, A, "a2", 1).is_err(), "{kept:?}");
        a.close().unwrap();
        drop(s);
        assert!(files(&dir) == before, "{kept:?}: the files changed");

        let done = accept(&n, A).unwrap();
        assert_eq!(done.aside.len(), kept.len(), "{kept:?}");
        for (f, to) in kept.iter().zip(&done.aside) {
            assert!(std::fs::read(to).unwrap() == before[*f], "{f} is kept");
        }
        assert_eq!(n.meta(A).applied, done.r.0, "{kept:?}");
        assert_eq!(n.meta(A).restored_at_pos, done.r.0, "{kept:?}");
        let s = open_storage(d.path());
        let a = log(&n, &s);
        s.open(A).unwrap();
        assert!(put(&a, A, "a2", 1).unwrap().1);
        a.close().unwrap();
        // Removing the tenant is asked for by name and takes all of it.
        s.delete_tenant(A).unwrap();
        assert!(!dir.exists());
    }
}

/// A tenant from before phase 3 gets its first outbox only without a rest of
/// one, and a backup makes none for it either.
#[test]
fn a_rest_of_an_outbox_is_a_lost_one_for_an_old_tenant_too() {
    for rest in ["outbox.db-wal", "outbox.db-shm"] {
        let d = TempDir::new().unwrap();
        let (n, s) = node(d.path());
        lose(&n, A, &d.path().join("away"));
        drop(s);
        downgrade_to_main_v3(&main_db(&n, A));
        std::fs::write(n.outbox(A).with_file_name(rest), "").unwrap();
        let s = open_storage(d.path());
        let copy = d.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        assert!(refused(&s.backup(A, &copy).unwrap_err()), "{rest}");
        assert!(refused(&s.open(A).err().unwrap()), "{rest}");
        assert!(!n.outbox(A).exists(), "{rest}");
        drop(s);
        assert_eq!(accept(&n, A).unwrap().aside.len(), 1, "{rest}");
        open_storage(d.path()).open(A).unwrap();
    }
}

/// Every combination of the three files of `main.db` without the file: the
/// tenant does not open, no new file appears and what is left stays.
#[test]
fn a_lost_main_db_is_never_created_anew() {
    for left in 0..4 {
        let d = TempDir::new().unwrap();
        let (n, s) = node(d.path());
        let main = main_db(&n, A);
        std::fs::remove_file(&main).unwrap();
        for (i, f) in ["main.db-wal", "main.db-shm"].iter().enumerate() {
            if left & (1 << i) != 0 {
                std::fs::write(main.with_file_name(f), "rest").unwrap();
            }
        }
        let before = files(main.parent().unwrap());
        assert!(matches!(s.open(A), Err(StoreError::NotFound)), "{left}");
        assert!(matches!(s.create_tenant(A), Err(StoreError::AlreadyExists)));
        let copy = d.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        assert!(s.backup(A, &copy).is_err());
        assert!(accept(&n, A).is_err(), "{left}");
        drop(s);
        let s = open_storage(d.path());
        assert!(matches!(s.open(A), Err(StoreError::NotFound)), "{left}");
        assert!(files(main.parent().unwrap()) == before, "{left}");
    }
}

fn accept(n: &Node, t: TenantId) -> Result<musubi_store_sqlite::outbox_loss::Loss, LossError> {
    let now = "2026-11-29T12:00:00Z".parse().unwrap();
    accept_outbox_loss(&n.control, &n.dir.join("tenants"), &n.log, t, now)
}

/// The operator command: only for a tenant that lost its outbox; then its
/// lost keys are refused as lost, new ones work, and every collection is read
/// again from the start, by jobs that wait for no backoff.
#[test]
fn accepting_the_loss_reopens_the_tenant_and_reads_everything_again() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    let mut t = s.open(A).unwrap();
    let col = collection(&mut t, "cal");
    t.apply_page(&page(col, vec![event("e", "v1", 1)])).unwrap();
    drop(t);
    let a = log(&n, &s);
    let (a1, _) = put(&a, A, "a1", 1).unwrap();
    a.close().unwrap();
    drop(s);
    assert!(matches!(accept(&n, A), Err(LossError::NotLost(A))));
    assert!(matches!(accept(&n, C), Err(LossError::UnknownTenant(C))));

    let main = main_db(&n, A);
    sql(
        &main,
        &format!(
            "UPDATE meta SET v = {} WHERE k = 'projected';
             UPDATE placements SET delivery = 'pending';",
            a1.0
        ),
    );
    lose(&n, A, &d.path().join("away"));
    // Both tenants have a job that failed five times and waits past `accept`.
    let later = "2026-11-29T13:00:00Z".parse().unwrap();
    for tenant in [A, B] {
        let job = JobSpec {
            tenant,
            lane: Lane::Sync,
            kind: JobKind::ExtendIndex,
            priority: 0,
            due: later,
            dedup: None,
        };
        n.control.enqueue(&job).unwrap();
    }
    let control = d.path().join("control.db");
    sql(&control, "UPDATE jobs SET attempts = 5");
    let done = accept(&n, A).unwrap();
    let due = "2026-11-29T12:00:00Z".parse().unwrap();
    let jobs = n.control.lease_due(Lane::Sync, due, 9, LEASE).unwrap();
    let jobs: Vec<_> = jobs.iter().map(|j| (j.spec.tenant, j.attempts)).collect();
    assert_eq!(jobs, [(A, 0)], "due at once, without the failures");
    let jobs = n.control.lease_due(Lane::Sync, later, 9, LEASE).unwrap();
    let jobs: Vec<_> = jobs.iter().map(|j| (j.spec.tenant, j.attempts)).collect();
    assert_eq!(jobs, [(B, 5)], "the other tenant's job is as it was");
    assert_eq!((done.keys, done.placements, done.collections), (1, 1, 1));
    assert!(matches!(accept(&n, A), Err(LossError::NotLost(A))));
    let unread = "SELECT count(*) FROM collections WHERE cursor IS NULL AND read_complete = 0";
    assert_eq!(number(&main, unread), 1);
    let waiting = "SELECT count(*) FROM placements WHERE delivery <> 'synced'";
    assert_eq!(number(&main, waiting), 0);

    let s = open_storage(d.path());
    let a = log(&n, &s);
    // The same version at the provider replaces what is stored all the same.
    let mut t = s.open(A).unwrap();
    let head = t.head().unwrap();
    t.apply_page(&page(col, vec![event("e", "v1", 2)])).unwrap();
    assert!(t.head().unwrap() > head, "taken over although unchanged");
    assert!(matches!(
        put(&a, A, "a1", 1),
        Err(AcceptLogError::LostInRestore { .. })
    ));
    let (a2, new) = put(&a, A, "a2", 1).unwrap();
    assert!(new && a2 > a1);
    a.close().unwrap();
}

/// Losses accepted within one second each keep what was left under a name of
/// their own.
#[test]
fn a_second_loss_in_the_same_second_keeps_the_first_rest() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    log(&n, &s).close().unwrap();
    drop(s);
    let mut kept = Vec::new();
    for i in 0u8..3 {
        std::fs::remove_file(n.outbox(A)).unwrap();
        for f in ["outbox.db-wal", "outbox.db-shm"] {
            std::fs::write(n.outbox(A).with_file_name(f), [i; 9]).unwrap();
        }
        let aside = accept(&n, A).unwrap().aside;
        assert_eq!(aside.len(), 2);
        kept.extend(aside.into_iter().map(|p| (p, [i; 9])));
        for (p, bytes) in &kept {
            assert_eq!(std::fs::read(p).unwrap(), bytes, "{}", p.display());
        }
    }
}

/// A log that ends before what the tenant holds cannot give a position.
#[test]
fn a_loss_with_the_log_behind_the_tenant_is_not_accepted() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    log(&n, &s).close().unwrap();
    drop(s);
    sql(
        &main_db(&n, A),
        "UPDATE meta SET v = 99 WHERE k = 'projected'",
    );
    lose(&n, A, &d.path().join("away"));
    assert!(matches!(
        accept(&n, A),
        Err(LossError::LogBehindTenant { projected: 99, .. })
    ));
    assert!(!n.outbox(A).exists());
}

/// A tenant from before phase 3 never had an outbox: it gets its first one.
#[test]
fn a_tenant_from_before_the_outbox_gets_its_first_one() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    drop(s);
    downgrade_to_main_v3(&main_db(&n, A));
    lose(&n, A, &d.path().join("away"));
    let s = open_storage(d.path());
    let a = log(&n, &s);
    s.open(A).unwrap();
    assert!(put(&a, A, "a1", 1).unwrap().1);
    a.close().unwrap();
}

/// A creation, a deletion and a first outbox cut short leave nothing behind
/// and no tenant refused.
#[test]
fn interrupted_creation_and_deletion_are_cleared() {
    let d = TempDir::new().unwrap();
    let (n, s) = node(d.path());
    drop(s);
    let tenants = n.dir.join("tenants");
    // main.db alone in a directory not renamed into place yet.
    let half = tenants.join(format!(".{C}.1.new"));
    std::fs::create_dir(&half).unwrap();
    std::fs::copy(main_db(&n, A), half.join("main.db")).unwrap();
    let part = n.outbox(A).with_file_name("outbox.db.1.0.new");
    std::fs::write(&part, b"half").unwrap();
    n.control.insert_tenant(C).unwrap();

    let s = open_storage(d.path());
    assert!(!half.exists() && !part.exists());
    let a = log(&n, &s);
    s.create_tenant(C).unwrap();
    s.open(C).unwrap();
    assert!(put(&a, C, "c1", 1).unwrap().1);
    applied(&a);
    n.control.delete_tenant(C).unwrap();
    s.delete_tenant(C).unwrap();
    assert!(!tenants.join(C.to_string()).exists());
    assert!(matches!(s.open(C), Err(StoreError::NotFound)));
    a.close().unwrap();
}

const C: TenantId = TenantId::from_u128(0xC);
const LEASE: std::time::Duration = std::time::Duration::from_secs(7200);
