//! Backups of a data directory: how one is written so that it is either
//! complete or recognisably not, and the check [`crate::datadir::restore`]
//! runs on one before it touches anything.
//!
//! ```text
//! <to>/control.db                   VACUUM INTO, a consistent online copy
//! <to>/tenants/<tenant_id>/main.db  Storage::backup, main.db before outbox.db
//! <to>/tenants/<tenant_id>/outbox.db
//! <to>/backup-complete.json         the completion record, written last
//! ```
//!
//! A backup is built in `<to>.partial`. Everything in it is synced, then the
//! record is written and synced, and only then the directory gets its name
//! `<to>`: a directory of that name is a complete backup, also after a crash
//! or a power loss. A copy of it that was cut short (rsync, a full disk) lacks
//! the record or a file, or a file has another size than the record says.
//!
//! The record is a file of its own and not a row of `control.db`: a restore
//! brings `control.db` into the live node, and the next backup would start
//! with the old record in its copy.
//!
//! A backup holds secrets: directories are `0700`, files `0600`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use musubi_model::{Storage, StoreError, TenantId};
use serde::{Deserialize, Serialize};

use crate::control::live_tenants;
use crate::datadir::{private_dir, private_dir_all, private_new_file, tenant_dirs};
use crate::schema::open_probe;
use crate::{SqliteStorage, sync_dir};

/// The completion record's file name in a backup.
pub const RECORD: &str = "backup-complete.json";

/// What an unfinished backup's directory is called: `<to>` and this.
const PARTIAL: &str = ".partial";

/// The only record version written and read.
const VERSION: u32 = 1;

/// How long the copy of `control.db` waits for a writer.
const CONTROL_BUSY: Duration = Duration::from_secs(10);

/// The completion record: what the backup consists of.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    /// The accept log's last acknowledged position, read after every outbox
    /// was copied: no outbox in the backup is past it.
    backup_log_head: u64,
    files: Files,
}

/// The size in bytes of every file of the backup.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Files {
    #[serde(rename = "control.db")]
    control: u64,
    tenants: BTreeMap<TenantId, TenantFiles>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantFiles {
    #[serde(rename = "main.db")]
    main: u64,
    #[serde(rename = "outbox.db")]
    outbox: u64,
}

/// Why a backup was not made, or is not one to restore from.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    /// The destination cannot name a backup.
    #[error("{}: {why}", path.display())]
    BadPath {
        /// The destination.
        path: PathBuf,
        /// What is wrong with it.
        why: &'static str,
    },
    /// The destination exists.
    #[error("{} already exists; a backup never overwrites", .0.display())]
    Exists(PathBuf),
    /// An earlier backup to the same destination did not finish.
    #[error("{} is left from an unfinished backup; delete it and run the backup again", .0.display())]
    PartialExists(PathBuf),
    /// The destination could not be created.
    #[error("{}: {source}", path.display())]
    Destination {
        /// The directory.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// No completion record.
    #[error(
        "{} is not a complete backup: it has no {RECORD} (the backup did not finish, its copy was \
         cut short, or it was made before backups had this record)",
        .0.display()
    )]
    NoRecord(PathBuf),
    /// A completion record this binary cannot read, or one of another backup.
    #[error("{}: {why}", path.display())]
    BadRecord {
        /// The record.
        path: PathBuf,
        /// What is wrong with it.
        why: String,
    },
    /// `control.db` names a tenant whose data is missing.
    #[error("tenant {tenant} is in control.db but has no data in {}", path.display())]
    TenantWithoutData {
        /// The tenant.
        tenant: TenantId,
        /// Its directory.
        path: PathBuf,
    },
    /// A tenant directory whose tenant is not in the backup's `control.db`.
    #[error("{} belongs to no tenant in the backup's control.db", .0.display())]
    UnlistedTenant(PathBuf),
    /// A file of the backup is missing.
    #[error("the backup is incomplete: {} is missing", .0.display())]
    FileMissing(PathBuf),
    /// A file of the backup is not as long as the backup wrote it.
    #[error("{} has {found} bytes, the backup wrote {written}", path.display())]
    Size {
        /// The file.
        path: PathBuf,
        /// Its size in the record.
        written: u64,
        /// Its size now.
        found: u64,
    },
    /// File system.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// A database.
    #[error("{}: {}", path.display(), with_cause(source))]
    Store {
        /// The database.
        path: PathBuf,
        /// The cause.
        source: StoreError,
    },
}

type Result<T> = std::result::Result<T, BackupError>;

/// The message of `e` with its cause: the one of [`StoreError::Io`] alone does
/// not say which file or why.
fn with_cause(e: &StoreError) -> String {
    match std::error::Error::source(e) {
        Some(cause) => format!("{e}: {cause}"),
        None => e.to_string(),
    }
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> BackupError + '_ {
    move |source| BackupError::Io {
        path: path.to_owned(),
        source,
    }
}

fn store_at<E: Into<crate::Error>>(path: &Path) -> impl FnOnce(E) -> BackupError + '_ {
    move |e| BackupError::Store {
        path: path.to_owned(),
        source: e.into().into(),
    }
}

/// A backup whose data is copied but which is not one yet:
/// [`Unfinished::finish`] completes it. Dropped, it stays `<to>.partial`.
#[derive(Debug)]
#[must_use = "a backup is complete only after finish"]
pub struct Unfinished {
    to: PathBuf,
    partial: PathBuf,
    /// The missing parents of `to` that were created, innermost first.
    created: Vec<PathBuf>,
    tenants: Vec<TenantId>,
}

/// Copies `control.db` of the data directory `data` and then the stores of
/// the tenants that copy names into `<to>.partial`. A tenant without data
/// fails the backup.
///
/// The caller keeps tenants from being created or deleted meanwhile. The node
/// may run; everything else goes on.
pub fn copy(data: &Path, storage: &SqliteStorage, to: &Path) -> Result<Unfinished> {
    let bad = |why| BackupError::BadPath {
        path: to.to_owned(),
        why,
    };
    if !to.is_absolute() {
        return Err(bad("must be an absolute path"));
    }
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(bad("must name a directory"));
    };
    let name = name
        .to_str()
        .filter(|_| to.to_str().is_some())
        .ok_or_else(|| bad("must be valid UTF-8"))?;
    if name.ends_with(PARTIAL) {
        return Err(bad(
            "must not end in .partial, the name of unfinished backups",
        ));
    }
    let partial = to.with_file_name(format!("{name}{PARTIAL}"));
    let dest = |path: &Path| {
        let path = path.to_owned();
        move |source| BackupError::Destination { path, source }
    };
    if present(to).map_err(dest(to))? {
        return Err(BackupError::Exists(to.to_owned()));
    }
    let mut created = Vec::new();
    for p in parent.ancestors() {
        if present(p).map_err(dest(p))? {
            break;
        }
        created.push(p.to_owned());
    }
    private_dir_all(parent).map_err(dest(parent))?;
    private_dir(&partial).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => BackupError::PartialExists(partial.clone()),
        _ => dest(&partial)(e),
    })?;

    let control = partial.join("control.db");
    copy_control(&data.join("control.db"), &control)?;
    // `control.db` copied, the tenants not yet.
    #[cfg(feature = "crash-points")]
    crate::crash::point("backup", true);

    let tenants = tenants_of(&control)?;
    let dir = partial.join("tenants");
    private_dir(&dir).map_err(io_at(&dir))?;
    for &t in &tenants {
        let out = dir.join(t.to_string());
        private_dir(&out).map_err(io_at(&out))?;
        storage.backup(t, &out).map_err(|source| match source {
            StoreError::NotFound => BackupError::TenantWithoutData {
                tenant: t,
                path: data.join("tenants").join(t.to_string()),
            },
            source => BackupError::Store {
                path: data.join("tenants").join(t.to_string()),
                source,
            },
        })?;
    }
    Ok(Unfinished {
        to: to.to_owned(),
        partial,
        created,
        tenants,
    })
}

impl Unfinished {
    /// Syncs the copy, records it as complete and gives it its name. Returns
    /// the number of tenants in it.
    ///
    /// `backup_log_head` is the accept log's last acknowledged position, read
    /// after [`copy`] returned.
    pub fn finish(self, backup_log_head: u64) -> Result<usize> {
        let partial = &self.partial;
        let dir = partial.join("tenants");
        let mut tenants = BTreeMap::new();
        for t in &self.tenants {
            let d = dir.join(t.to_string());
            let files = TenantFiles {
                main: sync_file(&d.join("main.db"))?,
                outbox: sync_file(&d.join("outbox.db"))?,
            };
            sync_dir(&d).map_err(io_at(&d))?;
            tenants.insert(*t, files);
        }
        sync_dir(&dir).map_err(io_at(&dir))?;
        let files = Files {
            control: sync_file(&partial.join("control.db"))?,
            tenants,
        };
        // The files' names are on disk before a record can be.
        sync_dir(partial).map_err(io_at(partial))?;
        let record = partial.join(RECORD);
        let json = serde_json::to_vec(&Record {
            version: VERSION,
            backup_log_head,
            files,
        })
        .map_err(|e| io_at(&record)(e.into()))?;
        private_new_file(&record)
            .and_then(|()| fs::write(&record, json))
            .map_err(io_at(&record))?;
        sync_file(&record)?;
        sync_dir(partial).map_err(io_at(partial))?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("backup-recorded", true);
        // `rename` would replace an empty directory made meanwhile.
        if present(&self.to).map_err(io_at(&self.to))? {
            return Err(BackupError::Exists(self.to));
        }
        fs::rename(partial, &self.to).map_err(io_at(&self.to))?;
        for p in std::iter::once(&self.to).chain(&self.created) {
            if let Some(parent) = p.parent() {
                sync_dir(parent).map_err(io_at(parent))?;
            }
        }
        Ok(self.tenants.len())
    }
}

/// A complete backup, as [`read`] found it.
#[derive(Debug)]
pub(crate) struct Complete {
    pub(crate) backup_log_head: u64,
    /// The live tenants of its `control.db`; each has both files.
    pub(crate) tenants: Vec<TenantId>,
}

/// Checks that `from` is a complete backup, changing nothing: it has the
/// completion record, exactly the live tenants of its `control.db` have a
/// directory, and every file is there in the size the record gives.
pub(crate) fn read(from: &Path) -> Result<Complete> {
    fs::read_dir(from).map_err(io_at(from))?;
    let path = from.join(RECORD);
    let json = match fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(BackupError::NoRecord(from.to_owned()));
        }
        r => r.map_err(io_at(&path))?,
    };
    let bad = |why: String| BackupError::BadRecord {
        path: path.clone(),
        why,
    };
    // The version first: another one may have other fields.
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let v: Version = serde_json::from_slice(&json).map_err(|e| bad(e.to_string()))?;
    if v.version != VERSION {
        return Err(bad(format!(
            "backup version {}, this binary reads {VERSION}",
            v.version
        )));
    }
    let record: Record = serde_json::from_slice(&json).map_err(|e| bad(e.to_string()))?;

    let control = from.join("control.db");
    let control_size = size(&control)?;
    if control_size != record.files.control {
        return Err(BackupError::Size {
            path: control,
            written: record.files.control,
            found: control_size,
        });
    }
    let tenants = tenants_of(&control)?;
    let dir = from.join("tenants");
    let dirs = tenant_dirs(&dir).map_err(io_at(&dir))?;
    if let Some(t) = dirs.iter().find(|t| !tenants.contains(t)) {
        return Err(BackupError::UnlistedTenant(dir.join(t.to_string())));
    }
    for t in &tenants {
        let d = dir.join(t.to_string());
        if !dirs.contains(t) {
            return Err(BackupError::TenantWithoutData {
                tenant: *t,
                path: d,
            });
        }
        let (main, outbox) = (d.join("main.db"), d.join("outbox.db"));
        let found = [size(&main)?, size(&outbox)?];
        let Some(f) = record.files.tenants.get(t) else {
            return Err(bad(format!("does not list tenant {t} of control.db")));
        };
        for ((path, found), written) in [main, outbox]
            .into_iter()
            .zip(found)
            .zip([f.main, f.outbox])
        {
            if found != written {
                return Err(BackupError::Size {
                    path,
                    written,
                    found,
                });
            }
        }
    }
    if record.files.tenants.len() != tenants.len() {
        return Err(bad("lists a tenant that is not in control.db".into()));
    }
    Ok(Complete {
        backup_log_head: record.backup_log_head,
        tenants,
    })
}

/// Copies the `control.db` at `src`, which a node may be writing, to the new
/// file `dst`.
fn copy_control(src: &Path, dst: &Path) -> Result<()> {
    use rusqlite::OpenFlags;
    // Created private and empty first: `VACUUM INTO` fills an empty file.
    private_new_file(dst).map_err(io_at(dst))?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = rusqlite::Connection::open_with_flags(src, flags).map_err(store_at(src))?;
    c.busy_timeout(CONTROL_BUSY).map_err(store_at(src))?;
    // `copy` checked that the destination is UTF-8.
    c.execute("VACUUM INTO ?1", [dst.to_string_lossy()])
        .map_err(store_at(dst))?;
    Ok(())
}

/// The live tenants in the `control.db` of a backup, without changing it.
fn tenants_of(control: &Path) -> Result<Vec<TenantId>> {
    let c = open_probe(control)
        .map_err(store_at(control))?
        .ok_or_else(|| BackupError::FileMissing(control.to_owned()))?;
    live_tenants(&c).map_err(store_at(control))
}

/// Whether there is anything at `path`, a dangling link included.
fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The size of the file at `path`, which a complete backup has.
fn size(path: &Path) -> Result<u64> {
    match fs::metadata(path) {
        Ok(m) if m.is_file() => Ok(m.len()),
        Ok(_) => Err(BackupError::FileMissing(path.to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(BackupError::FileMissing(path.to_owned()))
        }
        Err(e) => Err(io_at(path)(e)),
    }
}

/// Flushes the file at `path` to disk; its size.
fn sync_file(path: &Path) -> Result<u64> {
    let size = size(path)?;
    fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io_at(path))?;
    Ok(size)
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
