//! `Storage` behaviour of `SqliteStorage`: build flags, migration, the LRU,
//! hot backup and the WAL reset policy (plan 3.2).

mod common;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::*;
use jiff::tz::TimeZone;
use musubi_model::journal::ChangeTarget;
use musubi_model::store::RangeQuery;
use musubi_model::{EntityKind, Seq, Storage, StoreError, TenantId, TenantStore, TimeWindow};
use musubi_store_sqlite::SqliteStorage;
use rusqlite::Connection;

fn main_db(dir: &Path, t: TenantId) -> std::path::PathBuf {
    dir.join("tenants").join(t.to_string()).join("main.db")
}

fn all(limit: u32) -> RangeQuery {
    RangeQuery {
        window: TimeWindow::new(t(-24), t(24 * 400)).unwrap(),
        collections: None,
        kinds: vec![EntityKind::Event],
        done: None,
        zone: TimeZone::UTC,
        after: None,
        limit,
        ids_only: false,
    }
}

#[test]
fn sqlite_is_built_without_memstatus() {
    let c = Connection::open_in_memory().unwrap();
    let mut s = c.prepare("PRAGMA compile_options").unwrap();
    let opts: Vec<String> = s
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(opts.iter().any(|o| o == "DEFAULT_MEMSTATUS=0"), "{opts:?}");
}

/// Not in `PRAGMA compile_options`; Cargo gives this test the variable that
/// built the bundled SQLite.
#[test]
fn sqlite_is_built_with_fdatasync() {
    let flags = env!("LIBSQLITE3_FLAGS");
    assert!(flags.split(' ').any(|f| f == "-DHAVE_FDATASYNC"), "{flags}");
}

#[test]
fn older_file_migrates_and_newer_is_refused_untouched() {
    let d = TempDir::new();
    let s = SqliteStorage::new(d.path(), 4).unwrap();
    // Version 0: an empty file not made by `create_tenant`.
    let old = TenantId::from_u128(1);
    std::fs::create_dir_all(main_db(d.path(), old).parent().unwrap()).unwrap();
    Connection::open(main_db(d.path(), old)).unwrap();
    let mut tn = s.open(old).unwrap();
    let col = collection(&mut tn, "a");
    tn.apply_page(&page(col, vec![event("e", "1", 1)])).unwrap();
    assert_eq!(tn.stats().unwrap().items, 1);
    drop(tn);

    let new = TenantId::from_u128(2);
    s.create_tenant(new).unwrap();
    let path = main_db(d.path(), new);
    {
        let c = Connection::open(&path).unwrap();
        c.execute("UPDATE meta SET v = 99 WHERE k = 'schema'", [])
            .unwrap();
        c.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        s.open(new),
        Err(StoreError::SchemaTooNew {
            found: 99,
            supported: 9
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before, "file untouched");
    assert!(!path.with_extension("db-wal").exists());
}

#[test]
fn interrupted_creation_leaves_nothing_behind() {
    let d = TempDir::new();
    let tenants = d.path().join("tenants");
    // A crash before the rename: a half-built directory beside the tenants.
    let leftover = tenants.join(format!(".{TENANT}.123.new"));
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("main.db"), b"").unwrap();
    // An empty tenant directory (made by hand or by an older build).
    std::fs::create_dir(tenants.join(TENANT.to_string())).unwrap();

    let s = SqliteStorage::new(d.path(), 2).unwrap();
    assert!(!leftover.exists(), "leftover removed on start");
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    tn.apply_page(&page(col, vec![event("e", "1", 1)])).unwrap();
    assert!(matches!(
        s.create_tenant(TENANT),
        Err(StoreError::AlreadyExists)
    ));
    let names: Vec<_> = std::fs::read_dir(&tenants)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [TENANT.to_string()]);
}

/// Open descriptors of this process pointing at `path`.
fn fds(path: &Path) -> usize {
    let path = path.canonicalize().unwrap();
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter(|l| *l == path)
        .count()
}

#[test]
fn lru_closes_least_recently_used_tenant() {
    let d = TempDir::new();
    let s = SqliteStorage::new(d.path(), 2).unwrap();
    let ts: Vec<_> = (1..=3).map(TenantId::from_u128).collect();
    for t_ in &ts {
        s.create_tenant(*t_).unwrap();
    }
    let first = main_db(d.path(), ts[0]);
    drop(s.open(ts[0]).unwrap());
    assert!(fds(&first) > 0, "kept open by the LRU");
    drop(s.open(ts[1]).unwrap());
    drop(s.open(ts[2]).unwrap());
    // The checkpointer may hold a handle for one sweep.
    let deadline = Instant::now() + Duration::from_secs(2);
    while fds(&first) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fds(&first), 0, "evicted tenant's files are closed");
    assert!(fds(&main_db(d.path(), ts[2])) > 0);

    let start = Instant::now();
    let tn = s.open(ts[0]).unwrap();
    tn.stats().unwrap();
    // Measured, not enforced (target < 1 ms).
    println!("reopen of an evicted tenant: {:?}", start.elapsed());
}

/// An unused tenant holds no file, so no connection either; a handle keeps its
/// tenant open for as long as it lives, and the close loses nothing.
#[test]
fn an_idle_tenant_is_closed_and_a_held_one_is_not() {
    let d = TempDir::new();
    let s = SqliteStorage::with_tenant_idle(d.path(), 64, Duration::from_millis(50)).unwrap();
    let ts: Vec<_> = (1..=2).map(TenantId::from_u128).collect();
    for t_ in &ts {
        s.create_tenant(*t_).unwrap();
    }
    let mut held = s.open(ts[0]).unwrap();
    let mut idle = s.open(ts[1]).unwrap();
    let col = collection(&mut idle, "a");
    idle.apply_page(&page(col, vec![event("e", "1", 1)]))
        .unwrap();
    drop(idle);
    let files = main_db(d.path(), ts[1]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while fds(&files) > 0 {
        assert!(Instant::now() < deadline, "the idle tenant stays open");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        fds(&main_db(d.path(), ts[0])) > 0,
        "closed under its handle"
    );
    collection(&mut held, "a");
    assert_eq!(s.open(ts[1]).unwrap().stats().unwrap().items, 1);
}

#[test]
fn hot_backup_restores_the_snapshot() {
    let d = TempDir::new();
    let s = Arc::new(storage(d.path()));
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    for p in 0..20 {
        let items = (0..50)
            .map(|i| event(&format!("pre{p}-{i}"), "1", i))
            .collect();
        tn.apply_page(&page(col, items)).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                let items = (0..10)
                    .map(|i| event(&format!("w{n}-{i}"), "1", i))
                    .collect();
                tn.apply_page(&page(col, items)).unwrap();
                n += 1;
            }
            n
        })
    };
    let src = s.open(TENANT).unwrap();
    while src.stats().unwrap().head.0 < 1100 {
        std::thread::yield_now();
    }
    let out = TempDir::new();
    let started = src.stats().unwrap().head;
    let info = s.backup(TENANT, out.path()).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::Relaxed);
    let pages = writer.join().unwrap();
    let ended = src.stats().unwrap().head;
    assert!(
        started <= info.head && info.head < ended,
        "{started:?} {info:?} {ended:?} after {pages} pages"
    );
    // main.db first: the outbox copy is never behind its projection watermark.
    assert_eq!(
        info.files,
        [out.path().join("main.db"), out.path().join("outbox.db")]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&info.files[0])
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "created private, whatever the umask");
    }

    let restored_dir = TempDir::new();
    let dst = main_db(restored_dir.path(), TENANT);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::fs::copy(&info.files[0], &dst).unwrap();
    std::fs::copy(&info.files[1], dst.with_file_name("outbox.db")).unwrap();
    let r = SqliteStorage::new(restored_dir.path(), 2).unwrap();
    let restored = r.open(TENANT).unwrap();
    assert_eq!(restored.stats().unwrap().head, info.head);

    // changes: the source's journal up to the backup head.
    let want: Vec<_> = journal(&src, Seq(0))
        .into_iter()
        .filter(|c| c.seq <= info.head)
        .collect();
    let got = journal(&restored, Seq(0));
    assert_eq!(got, want);

    // range: the source's occurrences of entities existing at the backup head.
    let entities: HashSet<_> = want
        .iter()
        .filter_map(|c| match c.target {
            ChangeTarget::Entity(e) => Some(e),
            _ => None,
        })
        .collect();
    let view = |p: musubi_model::store::RangePage| {
        assert!(p.next.is_none());
        p.occurrences
            .into_iter()
            .map(|o| {
                (
                    o.entity,
                    o.start,
                    o.end,
                    o.canonical.map(|c| c.get().to_owned()),
                )
            })
            .collect::<Vec<_>>()
    };
    let want: Vec<_> = view(src.range(&all(100_000)).unwrap())
        .into_iter()
        .filter(|o| entities.contains(&o.0))
        .collect();
    assert!(!want.is_empty());
    assert_eq!(view(restored.range(&all(100_000)).unwrap()), want);
}

/// Over the hard limit a page triggers a bounded TRUNCATE. With a reader
/// holding an old snapshot the reset fails and backs off; once the reader is
/// gone the next eligible page resets the WAL.
#[test]
fn wal_reset_fails_backs_off_and_recovers() {
    let d = TempDir::new();
    let s = storage(d.path());
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    tn.apply_page(&page(col, vec![event("seed", "1", 1)]))
        .unwrap();

    let mut reader = Connection::open(main_db(d.path(), TENANT)).unwrap();
    let snapshot = reader.transaction().unwrap();
    let _: i64 = snapshot
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .unwrap();

    let mut n = 0;
    let mut write = |tn: &mut musubi_store_sqlite::SqliteTenant| {
        let items = (0..16)
            .map(|i| big(&format!("b{n}-{i}"), 64 << 10))
            .collect();
        tn.apply_page(&page(col, items)).unwrap();
        n += 1;
    };
    while tn.stats().unwrap().reset_failures == 0 {
        write(&mut tn);
        assert!(
            tn.stats().unwrap().wal_bytes < 512 << 20,
            "no reset attempt"
        );
    }
    let st = tn.stats().unwrap();
    assert!(st.wal_bytes >= 64 << 20);
    assert_eq!(st.truncates, 0);
    // Backoff: the next page (well under +32 MB, within 1 s) does not retry.
    write(&mut tn);
    assert_eq!(tn.stats().unwrap().reset_failures, 1);

    drop(snapshot);
    drop(reader);
    std::thread::sleep(Duration::from_millis(1100));
    // Without the reader the background PASSIVE has caught up and the WAL
    // restarts small, so one page must take it past the limit again. A
    // background PASSIVE running longer than the reset's 10 ms drain still
    // fails the reset like a reader would, hence the retries.
    for _ in 0..3 {
        let items = (0..70)
            .map(|i| big(&format!("r{n}-{i}"), 1 << 20))
            .collect();
        tn.apply_page(&page(col, items)).unwrap();
        n += 1;
        if tn.stats().unwrap().truncates > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1100));
    }
    let st = tn.stats().unwrap();
    assert_eq!(st.truncates, 1, "{st:?}");
    assert!(st.truncate_max > Duration::ZERO);
    assert!(st.wal_bytes < 8 << 20, "{st:?}");
    assert!(st.wal_max_bytes >= 64 << 20);
    println!("{st:?}");
}

/// docs/plan/phase2.md 4.1 and 12.4: a phase-1 tenant file (version 1) with
/// data migrates to the last version on open and keeps its data; its live
/// task is marked for re-decode.
#[test]
fn phase1_tenant_file_migrates_to_last_version() {
    use musubi_model::EntityKind;
    use musubi_model::store::{Include, Occurrences};
    let d = TempDir::new();
    let col;
    {
        let s = storage(d.path());
        let mut tn = s.open(TENANT).unwrap();
        col = collection(&mut tn, "a");
        let mut task = item("t", "1", Occurrences::default());
        task.kind = EntityKind::Task;
        tn.apply_page(&page(col, vec![event("e", "1", 1), task]))
            .unwrap();
    }
    // Back to the phase-1 schema: version 1 had none of the columns or indexes.
    {
        let c = Connection::open(main_db(d.path(), TENANT)).unwrap();
        c.execute_batch(TO_V3).unwrap();
        c.execute_batch(
            "DROP INDEX entities_kind;
             ALTER TABLE collections DROP COLUMN push_resource;
             DROP INDEX occurrences_kind_time;
             DROP INDEX occurrences_kind_long;
             ALTER TABLE occurrences DROP COLUMN done;
             ALTER TABLE occurrences DROP COLUMN kind;
             UPDATE meta SET v = 1 WHERE k = 'schema';",
        )
        .unwrap();
    }
    let mut before = tables(&main_db(d.path(), TENANT));
    // v3 marks the live task stale.
    for (t, cols, rows) in &mut before {
        if t == "items" {
            let kind = cols.iter().position(|c| c == "kind").unwrap();
            let version = cols.iter().position(|c| c == "schema_version").unwrap();
            for r in rows
                .iter_mut()
                .filter(|r| r[kind] == "task".to_owned().into())
            {
                r[version] = 0.into();
            }
        }
    }
    let s = SqliteStorage::new(d.path(), 4).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    assert_eq!(
        before,
        tables(&main_db(d.path(), TENANT))
            .into_iter()
            .map(|(t, mut cols, mut rows)| {
                // The columns v2 to v8 add, with their value after the migration.
                let added: Vec<(&str, rusqlite::types::Value)> = match t.as_str() {
                    "collections" => vec![("push_resource", rusqlite::types::Value::Null)],
                    "occurrences" => vec![("done", 0.into()), ("kind", "event".to_owned().into())],
                    "items" => vec![
                        ("provisional", 0.into()),
                        ("versions", rusqlite::types::Value::Null),
                        ("check_at", rusqlite::types::Value::Null),
                    ],
                    "placements" => vec![("delivered_hash", rusqlite::types::Value::Null)],
                    _ => Vec::new(),
                };
                for (col, value) in added {
                    let i = cols.iter().position(|c| c == col).unwrap();
                    cols.remove(i);
                    for r in &mut rows {
                        assert_eq!(r.remove(i), value);
                    }
                }
                (t, cols, rows)
            })
            .collect::<Vec<_>>(),
        "migration keeps every row"
    );
    let schema: u32 = Connection::open(main_db(d.path(), TENANT))
        .unwrap()
        .query_row("SELECT v FROM meta WHERE k = 'schema'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(schema, 9);
    assert_eq!(tn.stats().unwrap().items, 2);
    assert_eq!(tn.range(&all(10)).unwrap().occurrences.len(), 1);
    let tasks = tn
        .list_entities(EntityKind::Task, &[col], None, 10, Include::default())
        .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tn.collections().unwrap()[0].push_resource, None);
    tn.set_push_resource(col, "res").unwrap();
    assert_eq!(
        tn.collections().unwrap()[0].push_resource.as_deref(),
        Some("res")
    );
}

/// Takes a `MAIN_V9` file back to `MAIN_V3`. Keep in step with
/// `musubi_testkit::store::downgrade_to_main_v3`, which this crate cannot use.
const TO_V3: &str = "DROP TABLE refused_deliveries;
     DROP TABLE pending_exceptions;
     DROP TABLE settled_deliveries;
     DROP INDEX items_check;
     ALTER TABLE items DROP COLUMN check_at;
     ALTER TABLE items DROP COLUMN versions;
     DROP TABLE conflict_mutations;
     DROP TABLE conflicts;
     ALTER TABLE items DROP COLUMN provisional;
     ALTER TABLE placements DROP COLUMN delivered_hash;
     DELETE FROM meta WHERE k = 'projected';
     UPDATE meta SET v = 3 WHERE k = 'schema';";

/// docs/plan/phase3.md K1: a `MAIN_V3` tenant file with data migrates to
/// `MAIN_V9` on open and keeps every row; a version-10 file is refused and
/// stays byte-identical.
#[test]
fn main_v3_file_migrates_to_v9_and_v10_is_refused_untouched() {
    let d = TempDir::new();
    let path = main_db(d.path(), TENANT);
    {
        let s = storage(d.path());
        let mut tn = s.open(TENANT).unwrap();
        let col = collection(&mut tn, "a");
        tn.apply_page(&page(col, vec![event("e", "1", 1), event("f", "2", 2)]))
            .unwrap();
    }
    let v4 = tables(&path);
    Connection::open(&path)
        .unwrap()
        .execute_batch(TO_V3)
        .unwrap();
    let one = |q: &str| -> rusqlite::types::Value {
        Connection::open(&path)
            .unwrap()
            .query_row(q, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(one("SELECT v FROM meta WHERE k = 'schema'"), 3.into());
    {
        let s = SqliteStorage::new(d.path(), 4).unwrap();
        let tn = s.open(TENANT).unwrap();
        assert_eq!(tn.stats().unwrap().items, 2);
    }
    assert_eq!(tables(&path), v4, "migration keeps every row");
    assert_eq!(one("SELECT v FROM meta WHERE k = 'schema'"), 9.into());
    assert_eq!(one("SELECT v FROM meta WHERE k = 'projected'"), 0.into());
    assert_eq!(one("SELECT count(*) FROM conflicts"), 0.into());
    assert_eq!(one("SELECT count(*) FROM conflict_mutations"), 0.into());
    assert_eq!(one("SELECT count(*) FROM settled_deliveries"), 0.into());
    assert_eq!(one("SELECT count(*) FROM pending_exceptions"), 0.into());
    assert_eq!(one("SELECT count(*) FROM refused_deliveries"), 0.into());

    {
        let c = Connection::open(&path).unwrap();
        c.execute("UPDATE meta SET v = 10 WHERE k = 'schema'", [])
            .unwrap();
        c.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let s = SqliteStorage::new(d.path(), 4).unwrap();
    assert!(matches!(
        s.open(TENANT),
        Err(StoreError::SchemaTooNew {
            found: 10,
            supported: 9
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before, "file untouched");
    assert!(!path.with_extension("db-wal").exists());
}

/// Every column and row (sorted) of the tenant data tables.
type Table = (String, Vec<String>, Vec<Vec<rusqlite::types::Value>>);
fn tables(path: &Path) -> Vec<Table> {
    let c = Connection::open(path).unwrap();
    let names = [
        "collections",
        "raw",
        "entities",
        "items",
        "placements",
        "occurrences",
        "changes",
    ];
    names
        .iter()
        .map(|t| {
            let mut q = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let cols: Vec<String> = q.column_names().map(str::to_owned).collect();
            let mut rows: Vec<Vec<rusqlite::types::Value>> = q
                .query_map([], |r| (0..cols.len()).map(|i| r.get(i)).collect())
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
            assert!(!rows.is_empty(), "{t} has data");
            (t.to_string(), cols, rows)
        })
        .collect()
}

/// A deletion that failed after the rename is finished by the next call: the
/// files are gone when it returns `Ok`.
#[test]
fn delete_tenant_removes_what_an_earlier_call_left() {
    let d = tempfile::tempdir().unwrap();
    let s = SqliteStorage::new(d.path(), 4).unwrap();
    let t = TenantId::from_u128(1);
    let other = TenantId::from_u128(2);
    for t in [t, other] {
        s.create_tenant(t).unwrap();
    }
    let tenants = d.path().join("tenants");
    let left = tenants.join(format!(".{t}.1.new"));
    std::fs::rename(tenants.join(t.to_string()), &left).unwrap();

    s.delete_tenant(t).unwrap();
    assert!(!left.exists());
    assert!(tenants.join(other.to_string()).exists());
    assert!(matches!(s.delete_tenant(t), Err(StoreError::NotFound)));
}
