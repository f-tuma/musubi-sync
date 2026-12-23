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
use musubi_model::store::Pos;
use musubi_model::{StoreError, TenantId};

use crate::acceptlog::{
    AcceptLogError, Restore, RestoreMarker, list_segments, log_head, restore_log,
};
use crate::backup::{self, BackupError, Complete};
use crate::outbox::Outbox;
use crate::{SqliteControl, sync_dir};

/// Exists while [`restore`] fills the directory. Empty until the accept log
/// holds the restore marker, then `<R> <log_id>`.
pub const RESTORE_IN_PROGRESS: &str = "restore-in-progress";

/// The flag's next content, renamed over it.
const RESTORE_IN_PROGRESS_NEW: &str = ".restore-in-progress.new";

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
        "{} holds tenants, an accept log or the -wal or -shm of a control.db but no control.db; keep them and restore a backup into an empty data directory (its accept log may stay there)",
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
/// directories, a segment in the accept log `log_dir` or a `-wal` or `-shm` of
/// `control.db` but no `control.db`.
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
    let control = data.join("control.db");
    if exists(&control)? {
        return Ok(());
    }
    let left = crate::left_behind(&control).map_err(|source| StartRefused::Io {
        path: control,
        source,
    })?;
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
    if has_tenants || has_log || !left.is_empty() {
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
    /// The accept log of an interrupted restore is no longer at the marker
    /// the flag records: a node ran on the directory since and may have
    /// accepted writes. Nothing is deleted.
    #[error(
        "{}: the accept log is not at restore marker {r} of log {log_id:016x} (found id and head {found:?}); \
         a node ran since the interrupted restore, so its data is not deleted",
        path.display()
    )]
    LogChanged {
        /// The log directory.
        path: PathBuf,
        /// `R` in the flag.
        r: u64,
        /// The log id in the flag.
        log_id: u64,
        /// The log's id and head, `None` without a log.
        found: Option<(u64, u64)>,
    },
    /// A first restore failed before writing anything but the log, and
    /// removing [`RESTORE_IN_PROGRESS`] after it failed too: the directory is
    /// refused until the restore runs again.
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
    /// The backup is not a complete one; nothing was touched.
    #[error(transparent)]
    Backup(#[from] BackupError),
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
/// A backup that is not complete ([`crate::backup`]) is refused before
/// anything is written or deleted.
///
/// `data` may hold, besides `lock`: the accept log `log_dir`, logs set aside
/// by an earlier `discard_log` (`<log>.discarded-*`, kept) and, with
/// [`RESTORE_IN_PROGRESS`], what an interrupted restore wrote (`tenants/`,
/// `control.db` with its `-wal` and `-shm`, `.control.db.restore.new`),
/// which is deleted first. Anything else, or an allow-listed entry holding
/// `log_dir`, is [`RestoreError::NotEmpty`].
///
/// [`RESTORE_IN_PROGRESS`] is written and synced before the accept log is
/// touched. The log then gives the restore marker `R`: a rerun over the log
/// an interrupted restore left gives the same `R` and lost keys. `R` and the
/// log id go into the flag (atomically) before anything else is written, and
/// a rerun deletes only while the log still has that id and head: a node
/// starting on the directory (only a binary that ignores the flag could)
/// moves the head, which is [`RestoreError::LogChanged`]. A flag without
/// `R` means nothing a node starts on was written yet. A log behind the
/// backup or damaged beyond the crash model fails here (with `discard_log`
/// it is set aside first); on a first restore the flag is removed, as
/// nothing but the log was written, on a rerun it stays. Each tenant (its outbox marked) and then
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
    let backup = backup::read(from)?;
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
        if log_dir.starts_with(&p) {
            return Err(RestoreError::NotEmpty(data.to_owned()));
        }
        if !(interrupted && RESTORE_OUTPUT.iter().any(|o| name == *o)) {
            return Err(RestoreError::NotEmpty(data.to_owned()));
        }
        partial.push(p);
    }
    if interrupted {
        if let Some((r, log_id)) = read_flag(&flag)? {
            let found = log_head(log_dir).map_err(|source| RestoreError::Log {
                path: log_dir.to_owned(),
                source,
            })?;
            if found != Some((log_id, r)) {
                return Err(RestoreError::LogChanged {
                    path: log_dir.to_owned(),
                    r: r.0,
                    log_id,
                    found: found.map(|(id, head)| (id, head.0)),
                });
            }
        }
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
    sync_dir(data).map_err(io_at(data))?;
    #[cfg(feature = "crash-points")]
    crate::crash::point("restore-flagged", true);
    let marker = match mark(from, &backup, log_dir, discard_log, now) {
        Ok(m) => m,
        // The flag of a rerun stays: the partial output is gone, but the
        // directory still says the restore did not finish.
        Err(e) if interrupted => return Err(e),
        Err(e) => {
            return Err(
                match fs::remove_file(&flag)
                    .map_err(io_at(&flag))
                    .and_then(|()| sync_dir(data).map_err(io_at(data)))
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
    write_flag(data, &flag, &marker)?;
    fill(data, from, &backup, &marker, now)?;
    fs::remove_file(&flag).map_err(io_at(&flag))?;
    sync_dir(data).map_err(io_at(data))?;
    Ok(Restored {
        marker,
        tenants: backup.tenants.len(),
    })
}

/// `R` and the log id from the flag; `None` while it is empty.
fn read_flag(flag: &Path) -> Result<Option<(Pos, u64)>, RestoreError> {
    let s = fs::read_to_string(flag).map_err(io_at(flag))?;
    if s.is_empty() {
        return Ok(None);
    }
    let mut it = s.trim_end().split(' ').map(str::parse::<u64>);
    match (it.next(), it.next(), it.next()) {
        (Some(Ok(r)), Some(Ok(id)), None) => Ok(Some((Pos(r), id))),
        _ => Err(RestoreError::Io {
            path: flag.to_owned(),
            source: io::Error::new(io::ErrorKind::InvalidData, format!("bad content {s:?}")),
        }),
    }
}

/// Replaces the flag by one holding `R` and the log id: written aside,
/// synced, renamed over it and the directory synced.
fn write_flag(data: &Path, flag: &Path, marker: &RestoreMarker) -> Result<(), RestoreError> {
    let tmp = data.join(RESTORE_IN_PROGRESS_NEW);
    private_new_file(&tmp)
        .and_then(|()| {
            let mut f = fs::OpenOptions::new().write(true).open(&tmp)?;
            io::Write::write_all(
                &mut f,
                format!("{} {}\n", marker.r.0, marker.log_id).as_bytes(),
            )?;
            f.sync_all()
        })
        .map_err(io_at(&tmp))?;
    fs::rename(&tmp, flag).map_err(io_at(flag))?;
    sync_dir(data).map_err(io_at(data))
}

/// What a restore writes into the data directory besides the flag and the log.
const RESTORE_OUTPUT: [&str; 8] = [
    RESTORE_IN_PROGRESS_NEW,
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
    backup: &Complete,
    log_dir: &Path,
    discard_log: bool,
    now: Timestamp,
) -> Result<RestoreMarker, RestoreError> {
    let from_tenants = from.join("tenants");
    let mut applied = Vec::new();
    for &t in &backup.tenants {
        let p = from_tenants.join(t.to_string()).join("outbox.db");
        let m = Outbox::read_meta(&p).map_err(|source| RestoreError::Store { path: p, source })?;
        applied.push((t, m.applied));
    }
    restore_log(&Restore {
        dir: log_dir.to_owned(),
        backup_log_head: backup.backup_log_head,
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
    backup: &Complete,
    marker: &RestoreMarker,
    now: Timestamp,
) -> Result<(), RestoreError> {
    let store = |path: &Path| {
        let path = path.to_owned();
        move |source| RestoreError::Store { path, source }
    };
    let tenants = data.join("tenants");
    private_dir(&tenants).map_err(io_at(&tenants))?;
    let from_tenants = from.join("tenants");
    for t in &backup.tenants {
        // Storage start-up removes a `.new` left by a crash.
        let tmp = tenants.join(format!(".{t}.restore.new"));
        private_dir(&tmp).map_err(io_at(&tmp))?;
        let src = from_tenants.join(t.to_string());
        for f in ["main.db", "outbox.db"] {
            copy_synced(&src.join(f), &tmp.join(f))?;
        }
        // Synced inside.
        let outbox = tmp.join("outbox.db");
        let lost = marker.lost.get(t).map_or(&[][..], Vec::as_slice);
        Outbox::mark_restored(&outbox, marker.r, lost, marker.known_from, now)
            .map_err(store(&outbox))?;
        sync_dir(&tmp).map_err(io_at(&tmp))?;
        let dst = tenants.join(t.to_string());
        fs::rename(&tmp, &dst).map_err(io_at(&dst))?;
        sync_dir(&tenants).map_err(io_at(&tenants))?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("restore-tenant", true);
    }
    // Last, so a node never starts on keys whose tenant data is missing.
    let tmp = data.join(".control.db.restore.new");
    copy_synced(&from.join("control.db"), &tmp)?;
    SqliteControl::open(&tmp)
        .and_then(|c| c.set_restore_marker(marker.r.0, marker.log_id))
        .map_err(store(&tmp))?;
    // The close folds the WAL in but does not say when it could not.
    let wal = crate::beside(&tmp, "-wal");
    if fs::exists(&wal).map_err(io_at(&wal))? {
        return Err(store(&tmp)(StoreError::Busy));
    }
    fs::File::open(&tmp)
        .and_then(|f| f.sync_all())
        .map_err(io_at(&tmp))?;
    let dst = data.join("control.db");
    fs::rename(&tmp, &dst).map_err(io_at(&dst))?;
    sync_dir(data).map_err(io_at(data))?;
    #[cfg(feature = "crash-points")]
    crate::crash::point("restore-control", true);
    Ok(())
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
    use musubi_model::{ControlStore, Storage as _};

    use super::*;

    const T: TenantId = TenantId::from_u128(0xA);

    /// A backup of one tenant taken at log head `head`.
    fn backup(dir: &Path, head: u64) -> PathBuf {
        let node = dir.join("node");
        let storage = crate::SqliteStorage::new(&node, 1).unwrap();
        storage.create_tenant(T).unwrap();
        SqliteControl::open(&node.join("control.db"))
            .unwrap()
            .insert_tenant(T)
            .unwrap();
        let to = dir.join("backup");
        let copied = crate::backup::copy(&node, &storage, &to).unwrap();
        assert_eq!(copied.finish(head).unwrap(), 1);
        to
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

    /// Every combination of the three files of `control.db`: with the file the
    /// node starts, with only a rest of it nothing starts, creates or restores
    /// over it, and the rest stays.
    #[test]
    fn a_rest_of_control_db_is_a_lost_one() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        for files in 0..8 {
            let data = d.path().join(format!("data{files}"));
            fs::create_dir(&data).unwrap();
            let control = data.join("control.db");
            let left: Vec<PathBuf> = ["-wal", "-shm"]
                .iter()
                .enumerate()
                .filter(|(i, _)| files & (2 << i) != 0)
                .map(|(_, s)| crate::beside(&control, s))
                .collect();
            if files & 1 != 0 {
                drop(SqliteControl::open(&control).unwrap());
            }
            for p in &left {
                fs::write(p, "").unwrap();
            }
            let started = check_start(&data, &data.join("accept-log"));
            if files & 1 != 0 || left.is_empty() {
                started.unwrap();
                drop(SqliteControl::open(&control).unwrap());
                continue;
            }
            assert!(
                matches!(started, Err(StartRefused::NoControlDb(_))),
                "{files}"
            );
            assert!(matches!(
                SqliteControl::open(&control),
                Err(StoreError::Corrupt(_))
            ));
            assert!(matches!(run(&data, &from), Err(RestoreError::NotEmpty(_))));
            assert!(!control.exists() && left.iter().all(|p| p.exists()));
        }
    }

    /// A backup without `outbox.db` is refused also when its WAL is there.
    #[test]
    fn a_backup_with_only_the_wal_of_an_outbox_is_refused() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let outbox = from.join("tenants").join(T.to_string()).join("outbox.db");
        fs::rename(&outbox, crate::beside(&outbox, "-wal")).unwrap();
        let data = d.path().join("data");
        fs::create_dir(&data).unwrap();
        assert!(matches!(run(&data, &from), Err(RestoreError::Backup(_))));
        assert_eq!(fs::read_dir(&data).unwrap().count(), 0);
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

    /// A rerun that fails after deleting the partial output keeps the flag.
    #[test]
    fn a_failed_rerun_keeps_the_flag() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        let log = data.join("accept-log");
        let (l, _) =
            crate::acceptlog::AcceptLog::open(crate::acceptlog::Options::new(&log, 7)).unwrap();
        l.close().unwrap();
        fs::create_dir(data.join("tenants")).unwrap();
        fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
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
        assert!(!data.join("tenants").exists(), "the partial output is gone");
        assert!(matches!(
            check_start(&data, &log),
            Err(StartRefused::RestoreInterrupted(_))
        ));
    }

    /// A first restore whose log is behind the backup, on a file system that
    /// then refuses `unlink` (as after a remount read-only), keeps the flag
    /// and reports both errors.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_flag_that_cannot_be_removed_is_flag_kept() {
        use seccompiler::{SeccompAction, SeccompFilter, TargetArch};

        let d = tempfile::TempDir::new().unwrap();
        let data = d.path().join("data");
        let log = data.join("accept-log");
        let from = backup(d.path(), 5);
        let (l, _) =
            crate::acceptlog::AcceptLog::open(crate::acceptlog::Options::new(&log, 7)).unwrap();
        l.close().unwrap();
        let mut rules = std::collections::BTreeMap::new();
        #[cfg(target_arch = "x86_64")]
        rules.insert(libc::SYS_unlink, Vec::new());
        rules.insert(libc::SYS_unlinkat, Vec::new());
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EROFS as u32),
            TargetArch::try_from(std::env::consts::ARCH).unwrap(),
        )
        .unwrap();
        let bpf: seccompiler::BpfProgram = filter.try_into().unwrap();
        // The filter binds only the thread that applies it.
        let e = std::thread::scope(|s| {
            s.spawn(|| {
                seccompiler::apply_filter(&bpf).unwrap();
                run(&data, &from)
            })
            .join()
            .unwrap()
        })
        .unwrap_err();
        let RestoreError::FlagKept { source, flag } = &e else {
            panic!("{e}");
        };
        assert!(matches!(**source, RestoreError::Log { .. }), "{e}");
        assert!(
            matches!(&**flag, RestoreError::Io { path, source }
                if *path == data.join(RESTORE_IN_PROGRESS)
                    && source.raw_os_error() == Some(libc::EROFS)),
            "{e}"
        );
        assert!(matches!(
            check_start(&data, &log),
            Err(StartRefused::RestoreInterrupted(_))
        ));
    }

    /// An accept log inside the restore output is never deleted with it.
    #[test]
    fn a_log_inside_the_restore_output_is_refused() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        let log = data.join("tenants").join("accept-log");
        let (l, _) =
            crate::acceptlog::AcceptLog::open(crate::acceptlog::Options::new(&log, 7)).unwrap();
        l.close().unwrap();
        fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
        let e = restore(
            &data,
            &data.join("lock"),
            &from,
            &log,
            false,
            Timestamp::now(),
        )
        .unwrap_err();
        assert!(matches!(e, RestoreError::NotEmpty(_)), "{e}");
        assert!(!list_segments(&log).unwrap().is_empty(), "the log stays");
    }

    /// A flag that is neither empty nor `<R> <log_id>` is refused.
    #[test]
    fn a_damaged_flag_is_refused() {
        let d = tempfile::TempDir::new().unwrap();
        let from = backup(d.path(), 5);
        let data = d.path().join("data");
        fs::create_dir_all(data.join("tenants")).unwrap();
        fs::write(data.join(RESTORE_IN_PROGRESS), "3").unwrap();
        let e = run(&data, &from).unwrap_err();
        assert!(matches!(e, RestoreError::Io { .. }), "{e}");
        assert!(data.join("tenants").exists(), "nothing deleted");
    }
}
