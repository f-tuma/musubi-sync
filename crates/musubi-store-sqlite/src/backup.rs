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
//! or a power loss. The record holds the size and SHA-256 of every file, so a
//! copy that was cut short, mixed from two backups or damaged on the way is
//! told from the backup.
//!
//! The record is a file of its own and not a row of `control.db`: a restore
//! brings `control.db` into the live node, and the next backup would start
//! with the old record in its copy.
//!
//! A backup holds secrets: directories are `0700`, files `0600`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use musubi_model::{Storage, StoreError, TenantId};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::control::live_tenants;
use crate::datadir::{private_dir, private_dir_all, private_new_file, tenant_dirs};
use crate::outbox::Outbox;
use crate::schema::open_probe;
use crate::{SqliteStorage, sync_dir};

/// The completion record's file name in a backup.
pub const RECORD: &str = "backup-complete.json";

/// What an unfinished backup's directory is called: `<to>` and this.
const PARTIAL: &str = ".partial";

/// Everything a backup that did not finish may hold; what SQLite keeps next to
/// the `control.db` it is filling included.
const PARTIAL_ENTRIES: [&str; 6] = [
    "control.db",
    "control.db-journal",
    "control.db-wal",
    "control.db-shm",
    "tenants",
    RECORD,
];

/// The only record version written and read.
const VERSION: u32 = 1;

/// How long the copy of `control.db` waits for a writer.
const CONTROL_BUSY: Duration = Duration::from_secs(10);

/// The completion record: what the backup consists of.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    /// The highest accept-log position the backup knows of: the log's last
    /// acknowledged one, read after every outbox was copied, or the
    /// `meta.applied` of a copied outbox when that is higher (a batch is
    /// applied before it is acknowledged). No outbox in the backup is past it.
    backup_log_head: u64,
    files: Files,
}

/// Every file of the backup.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Files {
    #[serde(rename = "control.db")]
    control: FileRecord,
    tenants: BTreeMap<TenantId, TenantFiles>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TenantFiles {
    #[serde(rename = "main.db")]
    main: FileRecord,
    #[serde(rename = "outbox.db")]
    outbox: FileRecord,
}

/// A file as the backup wrote it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRecord {
    bytes: u64,
    /// Lower-case hex.
    sha256: String,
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
    /// The directory the backup is built in exists and holds something no
    /// backup wrote; it is not deleted.
    #[error("{} is in the way and is not an unfinished backup", .0.display())]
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
    /// A file of the backup has other content than the backup wrote.
    #[error("{} is not what the backup wrote: its SHA-256 differs", .0.display())]
    Content(PathBuf),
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
/// The caller keeps tenants from being created or deleted meanwhile, and runs
/// one backup at a time: a `<to>.partial` an earlier one left is deleted, which
/// must not be one still being written. The node may run; everything else goes
/// on.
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
    if present(&partial).map_err(dest(&partial))? {
        delete_unfinished(&partial)?;
    }
    private_dir(&partial).map_err(dest(&partial))?;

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
    /// `acked` is the accept log's last acknowledged position, read after
    /// [`copy`] returned.
    pub fn finish(self, acked: u64) -> Result<usize> {
        let partial = &self.partial;
        let dir = partial.join("tenants");
        let mut tenants = BTreeMap::new();
        let mut backup_log_head = acked;
        for t in &self.tenants {
            let d = dir.join(t.to_string());
            let outbox = d.join("outbox.db");
            let applied = Outbox::read_meta(&outbox)
                .map_err(|source| BackupError::Store {
                    path: outbox.clone(),
                    source,
                })?
                .applied;
            backup_log_head = backup_log_head.max(applied);
            let files = TenantFiles {
                main: sync_file(&d.join("main.db"))?,
                outbox: sync_file(&outbox)?,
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
            .and_then(|()| fs::File::open(&record)?.sync_all())
            .map_err(io_at(&record))?;
        sync_dir(partial).map_err(io_at(partial))?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("backup-recorded", true);
        // `rename` refuses a directory with something in it, made meanwhile;
        // an empty one it would replace.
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
/// directory, and every file is there with the size and SHA-256 the record
/// gives.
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
    check(&control, &record.files.control)?;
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
        for p in [&main, &outbox] {
            size(p)?;
        }
        let Some(f) = record.files.tenants.get(t) else {
            return Err(bad(format!("does not list tenant {t} of control.db")));
        };
        check(&main, &f.main)?;
        check(&outbox, &f.outbox)?;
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

/// Deletes the unfinished backup at `partial`, and nothing else: anything no
/// backup writes there is [`BackupError::PartialExists`].
fn delete_unfinished(partial: &Path) -> Result<()> {
    let foreign = || BackupError::PartialExists(partial.to_owned());
    if !fs::symlink_metadata(partial)
        .map_err(io_at(partial))?
        .is_dir()
    {
        return Err(foreign());
    }
    for e in fs::read_dir(partial).map_err(io_at(partial))? {
        let name = e.map_err(io_at(partial))?.file_name();
        if !PARTIAL_ENTRIES.iter().any(|p| name == *p) {
            return Err(foreign());
        }
    }
    fs::remove_dir_all(partial).map_err(io_at(partial))
}

/// Flushes the file at `path` to disk; what it holds.
fn sync_file(path: &Path) -> Result<FileRecord> {
    let bytes = size(path)?;
    fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io_at(path))?;
    Ok(FileRecord {
        bytes,
        sha256: sha256(path)?,
    })
}

/// Fails unless the file at `path` is the one the backup recorded.
fn check(path: &Path, written: &FileRecord) -> Result<()> {
    let found = size(path)?;
    if found != written.bytes {
        return Err(BackupError::Size {
            path: path.to_owned(),
            written: written.bytes,
            found,
        });
    }
    if sha256(path)? != written.sha256 {
        return Err(BackupError::Content(path.to_owned()));
    }
    Ok(())
}

/// The SHA-256 of the file at `path` in lower-case hex.
fn sha256(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    let mut f = fs::File::open(path).map_err(io_at(path))?;
    loop {
        match f.read(&mut buf).map_err(io_at(path))? {
            0 => return Ok(format!("{:x}", hash.finalize())),
            n => hash.update(&buf[..n]),
        }
    }
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
