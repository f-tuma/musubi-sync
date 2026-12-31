//! SQLite implementation of `musubi_model::store::{Storage, TenantStore}` and
//! `musubi_model::control::ControlStore` (docs/plan/phase1.md, chapter 3).
//!
//! Only `musubi-syncd` and tests may depend on this crate.
//!
//! Layout under the data directory (plan 3.1):
//!
//! ```text
//! control.db                        SqliteControl
//! tenants/<tenant_id>/main.db       SqliteTenant (+ -wal, -shm)
//! tenants/<tenant_id>/outbox.db     [`outbox`], backed up after main.db
//! accept-log/                       the shared accept log, see [`acceptlog`] (phase 3)
//! ```
//!
//! Phase-0 conditions kept here (plan 3.2): `busy_timeout` is the first pragma
//! of every connection; writes run in `BEGIN IMMEDIATE` on a writer connection
//! separate from the readers; `main.db` commits with `synchronous=FULL` (what
//! a client saw survives a power loss), `control.db` with `FULL` except the
//! job lease (`lease_due`, plan 3.1); WAL checkpoints are run by the store
//! itself (see [`storage`]); `changes.seq` is `AUTOINCREMENT`.

pub mod acceptlog;
pub mod backup;
mod control;
#[cfg(feature = "crash-points")]
pub mod crash;
pub mod datadir;
mod exceptions;
mod faults;
mod lockfile;
mod lost;
pub mod outbox;
pub mod outbox_loss;
mod prune;
mod schema;
mod storage;
mod tenant;
mod wakers;
mod wal;

use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::error::StoreError;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use control::SqliteControl;
pub use lockfile::LockFile;
pub use lost::LostOutboxes;
pub use storage::{SqliteStorage, SqliteTenant};
pub use wal::gains_from_ahead;

/// How long a statement waits for a lock before `Busy`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Internal error: lets `?` convert SQLite, JSON and I/O errors. Converted to
/// [`StoreError`] at the trait boundary.
#[derive(Debug)]
struct Error(StoreError);

type Result<T, E = Error> = std::result::Result<T, E>;

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        Error(e)
    }
}

impl From<Error> for StoreError {
    fn from(e: Error) -> Self {
        e.0
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error(match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => StoreError::Busy,
            _ => StoreError::Backend(Box::new(e)),
        })
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error(StoreError::Io(e))
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        corrupt(e)
    }
}

fn corrupt(e: impl std::fmt::Display) -> Error {
    Error(StoreError::Corrupt(e.to_string()))
}

/// Opens a connection: `busy_timeout` first, so that switching to WAL already
/// waits on a lock instead of failing, then WAL and the tuning from the
/// phase-0 report (32 MB page cache, 256 MB mmap). `journal_size_limit` cuts the
/// WAL back to 4 MB after a reset. `autocheckpoint` is in pages: tenant files
/// pass 65536 (256 MB), only a fuse behind the store's own checkpointer;
/// control.db, which has no checkpointer, keeps SQLite's default 1000.
///
/// A missing file is an error: an empty one in its place would hide the loss.
/// [`connect_new`] is for the callers that create theirs.
fn connect(path: &Path, synchronous: &str, autocheckpoint: u32) -> Result<Connection> {
    let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
    let c = Connection::open_with_flags(path, flags)?;
    configure(c, synchronous, autocheckpoint)
}

/// [`connect`] that creates a missing file, unless [`left_behind`] says that
/// it was lost.
fn connect_new(path: &Path, synchronous: &str, autocheckpoint: u32) -> Result<Connection> {
    refuse_left_behind(path)?;
    configure(Connection::open(path)?, synchronous, autocheckpoint)
}

/// The size a longer WAL is cut to when it starts over.
pub(crate) const WAL_KEPT_BYTES: u64 = 4 << 20;

fn configure(c: Connection, synchronous: &str, autocheckpoint: u32) -> Result<Connection> {
    c.busy_timeout(BUSY_TIMEOUT)?;
    // To the last step: the switch of a new file commits after the row with the
    // new mode, and `execute_batch` and `query_row` stop at the row.
    let mode = c
        .prepare("PRAGMA journal_mode=WAL")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if mode != ["wal"] {
        return Err(corrupt(format!("journal mode {mode:?} instead of WAL")));
    }
    c.execute_batch(&format!(
        "PRAGMA synchronous={synchronous}; PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-32768; PRAGMA mmap_size=268435456;
         PRAGMA journal_size_limit={WAL_KEPT_BYTES}; PRAGMA wal_autocheckpoint={autocheckpoint};"
    ))?;
    c.set_prepared_statement_cache_capacity(64);
    Ok(c)
}

/// `db` with `suffix` (`-wal`, `-shm`) at its name.
fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

/// Which of `-wal` and `-shm` are there without their database `db`: it was
/// lost. SQLite would replay such a WAL into any new file of that name.
fn left_behind(db: &Path) -> std::io::Result<Vec<&'static str>> {
    let mut left = Vec::new();
    for suffix in ["-wal", "-shm"] {
        if beside(db, suffix).try_exists()? {
            left.push(suffix);
        }
    }
    // `db` last: one created and opened meanwhile has its own.
    if !left.is_empty() && db.try_exists()? {
        left.clear();
    }
    Ok(left)
}

/// `Corrupt` when a new `db` would take over the WAL of a lost one.
fn refuse_left_behind(db: &Path) -> Result<()> {
    match left_behind(db)?.first() {
        None => Ok(()),
        Some(suffix) => Err(corrupt(format!(
            "{} is missing, but its {suffix} is there: the file was lost",
            db.display()
        ))),
    }
}

/// Moves the whole WAL into the database file, synced, and closes `c`.
/// Commits under `synchronous=NORMAL` do not sync the WAL, and `close` does
/// not report a checkpoint that failed, so a checkpoint another connection
/// blocks is [`StoreError::Busy`]. The file is complete without its `-wal`,
/// which is removed.
fn checkpoint_close(c: Connection) -> Result<()> {
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    let busy: i64 = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(Error(StoreError::Busy));
    }
    c.close().map_err(|(_, e)| e)?;
    Ok(())
}

/// Syncs the entries of directory `dir`.
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// Timestamps are stored as microseconds since the Unix epoch.
fn us(t: Timestamp) -> i64 {
    t.as_microsecond()
}

fn ts(v: i64) -> Result<Timestamp> {
    Timestamp::from_microsecond(v).map_err(corrupt)
}

fn opt_ts(v: Option<i64>) -> Result<Option<Timestamp>> {
    v.map(ts).transpose()
}

/// A unit-variant serde enum (`snake_case`) as its text name.
fn enum_text<T: Serialize>(v: &T) -> Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(corrupt(format!("not a unit variant: {other}"))),
    }
}

fn parse_enum<T: DeserializeOwned>(s: String) -> Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(s))?)
}

#[cfg(test)]
mod tests {
    use musubi_model::store::Pos;

    use super::*;

    /// Only `connect_new` makes a file.
    #[test]
    fn connect_refuses_a_missing_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("outbox.db");
        connect(&path, "NORMAL", 1000).unwrap_err();
        assert!(!path.exists());
        drop(connect_new(&path, "NORMAL", 1000).unwrap());
        connect(&path, "NORMAL", 1000).unwrap();
    }

    /// SQLite answers `wal` before it commits the switch: a full disk at that
    /// commit must not leave a file in rollback mode behind an `Ok`.
    #[test]
    fn a_failed_switch_to_wal_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let mut c = Connection::open(d.path().join("main.db")).unwrap();
        c.commit_hook(Some(|| true)).unwrap();
        let e = configure(c, "NORMAL", 1000).unwrap_err();
        assert!(matches!(e.0, StoreError::Backend(_)), "{:?}", e.0);
    }

    /// An outbox closes without writing its file, the next one to open it finds
    /// the commit in the `-wal`, and `checkpoint_close` still leaves one file.
    #[test]
    fn a_closed_outbox_keeps_its_wal() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("outbox.db");
        let wal = path.with_extension("db-wal");
        outbox::Outbox::create(&path).unwrap();
        let file = std::fs::read(&path).unwrap();
        let mut o = outbox::Outbox::open(&path).unwrap();
        o.durability_barrier(0).unwrap();
        o.durability_barrier(7).unwrap();
        drop(o);
        assert_eq!(std::fs::read(&path).unwrap(), file, "no checkpoint");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        let mut o = outbox::Outbox::open(&path).unwrap();
        assert_eq!(o.durability_barrier(7).unwrap(), 7);
        drop(o);
        outbox::Outbox::mark_restored(&path, Pos(9), &[], Pos(1), Timestamp::UNIX_EPOCH).unwrap();
        assert!(!wal.exists());
        assert_eq!(outbox::Outbox::read_meta(&path).unwrap().applied, 9);
    }

    /// Over an outbox whose file is gone but whose WAL is not, a new one is
    /// refused: SQLite would replay the old frames into it.
    #[test]
    fn a_new_file_does_not_take_over_the_wal_of_a_lost_one() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("outbox.db");
        outbox::Outbox::create(&path).unwrap();
        let mut o = outbox::Outbox::open(&path).unwrap();
        o.durability_barrier(7).unwrap();
        drop(o);
        std::fs::remove_file(&path).unwrap();
        let files = || {
            let read = |s| std::fs::read(beside(&path, s)).ok();
            (path.exists(), read("-wal"), read("-shm"))
        };
        let before = files();
        assert!(before.1.is_some() && before.2.is_some());
        let restored = |new: &Path| {
            outbox::Outbox::mark_restored(new, Pos(3), &[], Pos(1), Timestamp::UNIX_EPOCH).map(drop)
        };
        for gone in ["", "-shm", "-wal"] {
            if !gone.is_empty() {
                std::fs::write(beside(&path, "-shm"), "").unwrap();
                std::fs::write(beside(&path, "-wal"), before.1.as_ref().unwrap()).unwrap();
                std::fs::remove_file(beside(&path, gone)).unwrap();
            }
            let before = files();
            let e = outbox::Outbox::create_with(&path, restored).unwrap_err();
            assert!(matches!(e, StoreError::Corrupt(_)), "without {gone}: {e}");
            let e = connect_new(&path, "NORMAL", 1000).unwrap_err().0;
            assert!(matches!(e, StoreError::Corrupt(_)), "without {gone}: {e}");
            assert!(files() == before, "without {gone}: nothing changed");
        }
        std::fs::remove_file(beside(&path, "-shm")).unwrap();
        outbox::Outbox::create_with(&path, restored).unwrap();
        let m = outbox::Outbox::read_meta(&path).unwrap();
        assert_eq!((m.applied, m.restored_at_pos), (3, 3));
    }

    /// A barrier folds a large WAL into the file, unless a reader holds it,
    /// which it does not wait for; a small one stays.
    #[test]
    fn a_barrier_bounds_the_wal_left_behind() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("outbox.db");
        let wal = || std::fs::metadata(beside(&path, "-wal")).unwrap().len();
        outbox::Outbox::create(&path).unwrap();
        let mut o = outbox::Outbox::open(&path).unwrap();
        o.durability_barrier(1).unwrap();
        let small = wal();
        assert!(small > 0 && small < 100_000, "{small}");
        let c = connect(&path, "NORMAL", 1000).unwrap();
        c.execute_batch(
            "CREATE TABLE fill(b); INSERT INTO fill VALUES (zeroblob(400000)); DROP TABLE fill;",
        )
        .unwrap();
        c.execute_batch("BEGIN").unwrap();
        c.query_row("SELECT count(*) FROM meta", [], |_| Ok(()))
            .unwrap();
        let large = wal();
        assert!(large > 400_000);
        let start = std::time::Instant::now();
        assert_eq!(o.durability_barrier(2).unwrap(), 2);
        assert!(start.elapsed() < BUSY_TIMEOUT, "waited for the reader");
        assert!(wal() >= large);
        c.execute_batch("COMMIT").unwrap();
        assert_eq!(o.durability_barrier(2).unwrap(), 2);
        assert_eq!(wal(), 0);
        assert_eq!(outbox::Outbox::read_meta(&path).unwrap().durable, 2);
        // The WAL of a file lost while it is open is all that is left of it.
        c.execute_batch(
            "CREATE TABLE fill(b); INSERT INTO fill VALUES (zeroblob(400000)); DROP TABLE fill;",
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        let rest = std::fs::read(beside(&path, "-wal")).unwrap();
        assert!(matches!(o.fold_wal(), Err(StoreError::Corrupt(_))));
        assert!(std::fs::read(beside(&path, "-wal")).unwrap() == rest);
    }

    /// A reader holding the file blocks the checkpoint: the caller gets
    /// `Busy`, every committed row stays in the WAL, and the next
    /// `checkpoint_close` after the reader ends moves them into the file.
    #[test]
    fn checkpoint_close_is_busy_while_a_reader_holds_the_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("main.db");
        let open = || {
            let c = connect_new(&path, "NORMAL", 1000).unwrap();
            // The checkpoint would otherwise wait the whole BUSY_TIMEOUT for the reader.
            c.busy_timeout(Duration::ZERO).unwrap();
            c
        };
        let c = open();
        c.execute_batch("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1), (2);")
            .unwrap();
        let reader = open();
        reader.execute_batch("BEGIN").unwrap();
        let seen: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seen, 2);
        c.execute("INSERT INTO t VALUES (3)", []).unwrap();

        let err = checkpoint_close(c).unwrap_err();
        assert!(matches!(err.0, StoreError::Busy), "{err:?}");
        let wal = path.with_extension("db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0, "WAL kept");

        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        let c = open();
        let rows: Vec<i64> = c
            .prepare("SELECT v FROM t ORDER BY v")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, [1, 2, 3], "no committed row lost");
        checkpoint_close(c).unwrap();
        assert_eq!(std::fs::metadata(&wal).map_or(0, |m| m.len()), 0);
        let c = Connection::open(&path).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
    }
}
