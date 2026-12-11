//! The data directory (layout in the crate documentation): private files and
//! directories, the restore of a backup into it (docs/plan/phase3.md 3.5) and
//! the check that refuses to start on a directory a restore did not finish
//! or that lacks its `control.db`.
//!
//! The directory holds secrets: directories are created `0700`, copied
//! database files set to `0600`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use musubi_model::{StoreError, TenantId};
use rusqlite::OptionalExtension;

use crate::SqliteControl;
use crate::acceptlog::{AcceptLogError, Restore, RestoreMarker, list_segments, restore_log};
use crate::outbox::Outbox;

/// Exists while [`restore`] fills the directory.
pub const RESTORE_IN_PROGRESS: &str = "restore-in-progress";

/// Why a node must not start on its data directory.
#[derive(Debug, thiserror::Error)]
pub enum StartRefused {
    /// A restore stopped before it finished; running it again finishes it.
    #[error("restore interrupted ({} exists); rerun restore", .0.display())]
    RestoreInterrupted(PathBuf),
    /// Tenants or an accept log without the `control.db` that names them: a
    /// fresh `control.db` would start a node without those tenants, or stop
    /// on the log only after creating itself.
    #[error(
        "{} holds tenants or an accept log but no control.db; restore a backup into it",
        .0.display()
    )]
    NoControlDb(PathBuf),
    /// The accept log could not be listed.
    #[error("{}: {source}", path.display())]
    Log {
        /// The log directory.
        path: PathBuf,
        /// The cause.
        source: AcceptLogError,
    },
    /// Reading the directory failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

/// Refuses a data directory with an unfinished restore, or with tenant
/// directories or a segment in the accept log `log_dir` but no `control.db`.
/// Run before `control.db` is opened (which would create it).
pub fn check_start(data: &Path, log_dir: &Path) -> Result<(), StartRefused> {
    let marker = data.join(RESTORE_IN_PROGRESS);
    let exists = |p: &Path| {
        fs::exists(p).map_err(|source| StartRefused::Io {
            path: p.to_owned(),
            source,
        })
    };
    if exists(&marker)? {
        return Err(StartRefused::RestoreInterrupted(marker));
    }
    if exists(&data.join("control.db"))? {
        return Ok(());
    }
    let tenants = data.join("tenants");
    let has_tenants = exists(&tenants)?
        && !tenant_dirs(&tenants)
            .map_err(|source| StartRefused::Io {
                path: tenants.clone(),
                source,
            })?
            .is_empty();
    let has_log = !list_segments(log_dir)
        .map_err(|source| StartRefused::Log {
            path: log_dir.to_owned(),
            source,
        })?
        .is_empty();
    if has_tenants || has_log {
        return Err(StartRefused::NoControlDb(data.to_owned()));
    }
    Ok(())
}

/// A failed restore; each names the file it failed on.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// The data directory holds something the restore must not replace.
    #[error(
        "{} is not empty; restore only into an empty data directory",
        .0.display()
    )]
    NotEmpty(PathBuf),
    /// The restore failed, and removing [`RESTORE_IN_PROGRESS`] after it
    /// failed too: the directory is refused until the restore runs again.
    #[error("{source}; then {flag}")]
    FlagKept {
        /// Why the restore failed.
        source: Box<RestoreError>,
        /// Why the flag stayed.
        flag: Box<RestoreError>,
    },
    /// File system.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// A database of the backup or the restored copy.
    #[error("{}: {source}", path.display())]
    Store {
        /// The database.
        path: PathBuf,
        /// The cause.
        source: StoreError,
    },
    /// The backup's `control.db` could not be read.
    #[error("{}: {source}", path.display())]
    Backup {
        /// The backup's `control.db`.
        path: PathBuf,
        /// The cause.
        source: rusqlite::Error,
    },
    /// `meta.backup_log_head` of the backup is negative.
    #[error("{}: backup_log_head {head}", path.display())]
    BackupLogHead {
        /// The backup's `control.db`.
        path: PathBuf,
        /// What it holds.
        head: i64,
    },
    /// The accept log refused the restore (plan 3.5).
    #[error("{}: {source}", path.display())]
    Log {
        /// The log directory.
        path: PathBuf,
        /// The cause.
        source: AcceptLogError,
    },
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> RestoreError + '_ {
    move |source| RestoreError::Io {
        path: path.to_owned(),
        source,
    }
}

/// What [`restore`] did.
#[derive(Debug)]
pub struct Restored {
    /// The restore marker written.
    pub marker: RestoreMarker,
    /// Tenants restored.
    pub tenants: usize,
}

/// Fills `data` from the backup in `from` (plan 3.5). The caller holds the
/// directory's lock, the file `lock`.
///
/// `data` may hold, besides `lock`: the accept log `log_dir`, logs set aside
/// by an earlier `discard_log` (`<log>.discarded-*`, kept) and, with
/// [`RESTORE_IN_PROGRESS`], what an interrupted restore wrote (`tenants/`,
/// `control.db` with its `-wal` and `-shm`, `.control.db.restore.new`),
/// which is deleted first. Anything else is [`RestoreError::NotEmpty`].
///
/// [`RESTORE_IN_PROGRESS`] is written and synced before the accept log is
/// touched. The log then gives the restore marker `R`: a rerun over the log
/// an interrupted restore left gives the same `R` and lost keys. A log
/// behind the backup or damaged beyond the crash model fails here (with
/// `discard_log` it is set aside first) and the flag is removed: nothing but
/// the log was written. Each tenant (its outbox marked) and then
/// `control.db` (with `meta.restored_at_pos`) are copied aside, synced and
/// renamed into place; only then the flag goes. After a later failure or a
/// crash it stays, [`check_start`] refuses the directory, and running the
/// restore again finishes it.
pub fn restore(
    data: &Path,
    lock: &Path,
    from: &Path,
    log_dir: &Path,
    discard_log: bool,
    now: Timestamp,
) -> Result<Restored, RestoreError> {
    let flag = data.join(RESTORE_IN_PROGRESS);
    let interrupted = fs::exists(&flag).map_err(io_at(&flag))?;
    let discarded = log_dir.file_name().map(|n| {
        let mut n = n.to_owned();
        n.push(".discarded-");
        n
    });
    let mut partial = Vec::new();
    for e in fs::read_dir(data).map_err(io_at(data))? {
        let p = e.map_err(io_at(data))?.path();
        let name = p.file_name().unwrap_or_default();
        let set_aside = discarded.as_ref().is_some_and(|d| {
            p.parent() == log_dir.parent()
                && name.as_encoded_bytes().starts_with(d.as_encoded_bytes())
        });
        if p == lock || p == log_dir || set_aside || p == flag {
            continue;
        }
        if !(interrupted && RESTORE_OUTPUT.iter().any(|o| name == *o)) {
            return Err(RestoreError::NotEmpty(data.to_owned()));
        }
        partial.push(p);
    }
    if interrupted {
        for p in &partial {
            if p.is_dir() {
                fs::remove_dir_all(p)
            } else {
                fs::remove_file(p)
            }
            .map_err(io_at(p))?;
        }
    } else {
        private_new_file(&flag)
            .and_then(|()| fs::File::open(&flag)?.sync_all())
            .map_err(io_at(&flag))?;
    }
    sync_dir(data)?;
    #[cfg(feature = "crash-points")]
    crate::crash::point("restore-flagged", true);
    let marker = match mark(from, log_dir, discard_log, now) {
        Ok(m) => m,
        Err(e) => {
            return Err(
                match fs::remove_file(&flag)
                    .map_err(io_at(&flag))
                    .and_then(|()| sync_dir(data))
                {
                    Ok(()) => e,
                    Err(flag) => RestoreError::FlagKept {
                        source: Box::new(e),
                        flag: Box::new(flag),
                    },
                },
            );
        }
    };
    #[cfg(feature = "crash-points")]
    crate::crash::point("restore-marked", true);
    let tenants = fill(data, from, &marker, now)?;
    fs::remove_file(&flag).map_err(io_at(&flag))?;
    sync_dir(data)?;
    Ok(Restored { marker, tenants })
}

/// What a restore writes into the data directory besides the flag and the log.
const RESTORE_OUTPUT: [&str; 7] = [
    "tenants",
    "control.db",
    "control.db-wal",
    "control.db-shm",
    ".control.db.restore.new",
    ".control.db.restore.new-wal",
    ".control.db.restore.new-shm",
];

/// The restore marker for the backup in `from` against the log in `log_dir`.
fn mark(
    from: &Path,
    log_dir: &Path,
    discard_log: bool,
    now: Timestamp,
) -> Result<RestoreMarker, RestoreError> {
    let control = from.join("control.db");
    let backup = |source| RestoreError::Backup {
        path: control.clone(),
        source,
    };
    // A phase-2 backup has no `backup_log_head`.
    let head: i64 =
        rusqlite::Connection::open_with_flags(&control, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|c| {
                c.query_row("SELECT v FROM meta WHERE k = 'backup_log_head'", [], |r| {
                    r.get(0)
                })
                .optional()
            })
            .map_err(backup)?
            .unwrap_or(0);
    let backup_log_head = u64::try_from(head).map_err(|_| RestoreError::BackupLogHead {
        path: control.clone(),
        head,
    })?;
    let from_tenants = from.join("tenants");
    let mut applied = Vec::new();
    for t in tenant_dirs(&from_tenants).map_err(io_at(&from_tenants))? {
        let p = from_tenants.join(t.to_string()).join("outbox.db");
        let m = Outbox::read_meta(&p).map_err(|source| RestoreError::Store { path: p, source })?;
        applied.push((t, m.applied));
    }
    restore_log(&Restore {
        dir: log_dir.to_owned(),
        backup_log_head,
        applied,
        discard_log,
        now,
    })
    .map_err(|source| RestoreError::Log {
        path: log_dir.to_owned(),
        source,
    })
}

fn fill(
    data: &Path,
    from: &Path,
    marker: &RestoreMarker,
    now: Timestamp,
) -> Result<usize, RestoreError> {
    let store = |path: &Path| {
        let path = path.to_owned();
        move |source| RestoreError::Store { path, source }
    };
    let tenants = data.join("tenants");
    private_dir(&tenants).map_err(io_at(&tenants))?;
    let from_tenants = from.join("tenants");
    let ids = tenant_dirs(&from_tenants).map_err(io_at(&from_tenants))?;
    for t in &ids {
        // Storage start-up removes a `.new` left by a crash.
        let tmp = tenants.join(format!(".{t}.restore.new"));
        private_dir(&tmp).map_err(io_at(&tmp))?;
        let src = from_tenants.join(t.to_string());
        for f in fs::read_dir(&src).map_err(io_at(&src))? {
            let f = f.map_err(io_at(&src))?;
            copy_synced(&f.path(), &tmp.join(f.file_name()))?;
        }
        // Creates the outbox of a phase-2 backup; synced inside.
        let outbox = tmp.join("outbox.db");
        let lost = marker.lost.get(t).map_or(&[][..], Vec::as_slice);
        Outbox::mark_restored(&outbox, marker.r, lost, marker.known_from, now)
            .map_err(store(&outbox))?;
        set_mode(&outbox, 0o600).map_err(io_at(&outbox))?;
        sync_dir(&tmp)?;
        let dst = tenants.join(t.to_string());
        fs::rename(&tmp, &dst).map_err(io_at(&dst))?;
        sync_dir(&tenants)?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("restore-tenant", true);
    }
    // Last, so a node never starts on keys whose tenant data is missing.
    let tmp = data.join(".control.db.restore.new");
    copy_synced(&from.join("control.db"), &tmp)?;
    SqliteControl::open(&tmp)
        .and_then(|c| c.set_restore_marker(marker.r.0, marker.log_id))
        .map_err(store(&tmp))?;
    fs::File::open(&tmp)
        .and_then(|f| f.sync_all())
        .map_err(io_at(&tmp))?;
    let dst = data.join("control.db");
    fs::rename(&tmp, &dst).map_err(io_at(&dst))?;
    sync_dir(data)?;
    #[cfg(feature = "crash-points")]
    crate::crash::point("restore-control", true);
    Ok(ids.len())
}

/// Copies `src` to the new file `dst` (mode `0600`) and flushes it to disk.
fn copy_synced(src: &Path, dst: &Path) -> Result<(), RestoreError> {
    private_new_file(dst).map_err(io_at(dst))?;
    fs::copy(src, dst).map_err(io_at(src))?;
    // `copy` gives `dst` the mode of `src`.
    set_mode(dst, 0o600).map_err(io_at(dst))?;
    fs::File::open(dst)
        .and_then(|f| f.sync_all())
        .map_err(io_at(dst))
}

fn sync_dir(dir: &Path) -> Result<(), RestoreError> {
    fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(io_at(dir))
}

/// Tenant directories (named by their id; temporary ones are skipped).
pub fn tenant_dirs(dir: &Path) -> io::Result<Vec<TenantId>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir()
            && let Some(id) = e.file_name().to_str().and_then(|n| n.parse().ok())
        {
            out.push(id);
        }
    }
    Ok(out)
}

fn dir_builder() -> fs::DirBuilder {
    #[allow(unused_mut)]
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b
}

/// Creates the new directory `dir`, accessible by its owner only.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    dir_builder().create(dir)
}

/// Like [`private_dir`], with missing parents; an existing `dir` is kept as is.
pub fn private_dir_all(dir: &Path) -> io::Result<()> {
    dir_builder().recursive(true).create(dir)
}

/// Creates the new empty file `path`, readable and writable by its owner only.
pub fn private_new_file(path: &Path) -> io::Result<()> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path).map(drop)
}

/// Sets the Unix permission bits of `path` (no-op elsewhere).
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

#[cfg(test)]
mod tests {
    use musubi_model::ControlStore;

    use super::*;

    const T: TenantId = TenantId::from_u128(0xA);

    /// A backup of one tenant (phase 2: no outbox) whose `backup_log_head` is `head`.
    fn backup(dir: &Path, head: i64) -> PathBuf {
        let b = dir.join("backup");
        fs::create_dir_all(b.join("tenants").join(T.to_string())).unwrap();
        SqliteControl::open(&b.join("control.db"))
            .unwrap()
            .insert_tenant(T)
            .unwrap();
        rusqlite::Connection::open(b.join("control.db"))
            .unwrap()
            .execute("INSERT INTO meta VALUES ('backup_log_head', ?1)", [head])
            .unwrap();
        b
    }

    fn run(data: &Path, from: &Path) -> Result<Restored, RestoreError> {
        let log = data.join("accept-log");
        restore(
            data,
            &data.join("lock"),
            from,
            &log,
            false,
            Timestamp::now(),
        )
    }

    #[test]
    fn a_finished_restore_starts_an_unfinished_one_does_not() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        let log = data.join("accept-log");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("lock"), "").unwrap();
        let done = run(&data, &from).unwrap();
        assert_eq!(done.tenants, 1);
        assert!(!data.join(RESTORE_IN_PROGRESS).exists());
        check_start(&data, &log).unwrap();

        fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
        assert!(matches!(
            check_start(&data, &log),
            Err(StartRefused::RestoreInterrupted(_))
        ));
        fs::remove_file(data.join(RESTORE_IN_PROGRESS)).unwrap();
        fs::remove_file(data.join("control.db")).unwrap();
        assert!(matches!(
            check_start(&data, &log),
            Err(StartRefused::NoControlDb(_))
        ));
        // The log alone without control.db is refused too.
        fs::remove_dir_all(data.join("tenants")).unwrap();
        assert!(matches!(
            check_start(&data, &log),
            Err(StartRefused::NoControlDb(_))
        ));
        // A first start: nothing, an empty `tenants/` or log directory.
        let fresh = d.path().join("fresh");
        fs::create_dir_all(fresh.join("tenants")).unwrap();
        fs::create_dir_all(fresh.join("accept-log")).unwrap();
        check_start(&fresh, &fresh.join("accept-log")).unwrap();
    }

    /// A log the restore refuses leaves nothing but the log.
    #[test]
    fn a_refused_restore_leaves_no_flag() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        let log = data.join("accept-log");
        let (l, _) =
            crate::acceptlog::AcceptLog::open(crate::acceptlog::Options::new(&log, 7)).unwrap();
        l.close().unwrap();
        let e = run(&data, &from).unwrap_err();
        assert!(
            matches!(
                e,
                RestoreError::Log {
                    source: AcceptLogError::LogBehindBackup { .. },
                    ..
                }
            ),
            "{e}"
        );
        assert!(!data.join(RESTORE_IN_PROGRESS).exists());
        assert_eq!(fs::read_dir(&data).unwrap().count(), 1, "only the log");
    }

    /// Restore output without the flag, or anything else, is not replaced.
    #[test]
    fn only_an_interrupted_restore_is_cleaned_up() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        fs::create_dir_all(data.join("tenants")).unwrap();
        assert!(matches!(run(&data, &from), Err(RestoreError::NotEmpty(_))));
        fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
        fs::write(data.join("notes"), "").unwrap();
        assert!(matches!(run(&data, &from), Err(RestoreError::NotEmpty(_))));
        assert!(data.join("tenants").exists(), "nothing deleted");
        fs::remove_file(data.join("notes")).unwrap();
        run(&data, &from).unwrap();
        check_start(&data, &data.join("accept-log")).unwrap();
    }

    /// When the flag cannot be removed after a refused log, both errors are
    /// reported.
    #[cfg(unix)]
    #[test]
    fn a_kept_flag_keeps_the_cause() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        let log = data.join("accept-log");
        let (l, _) =
            crate::acceptlog::AcceptLog::open(crate::acceptlog::Options::new(&log, 7)).unwrap();
        l.close().unwrap();
        fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
        // The flag of an interrupted restore stays: nothing is created, and
        // the directory refuses its removal.
        set_mode(&data, 0o500).unwrap();
        assert!(
            fs::write(data.join("probe"), "").is_err(),
            "the data directory must be read-only (not root)"
        );
        let e = run(&data, &from).unwrap_err();
        set_mode(&data, 0o700).unwrap();
        let RestoreError::FlagKept { source, flag } = &e else {
            panic!("{e}");
        };
        assert!(
            matches!(
                **source,
                RestoreError::Log {
                    source: AcceptLogError::LogBehindBackup { .. },
                    ..
                }
            ),
            "{e}"
        );
        assert!(matches!(**flag, RestoreError::Io { .. }), "{e}");
        assert!(data.join(RESTORE_IN_PROGRESS).exists());
    }
}
