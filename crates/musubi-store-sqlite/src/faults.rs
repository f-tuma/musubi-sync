//! Which writes of the node's own data fail, as the writes themselves found it:
//! nothing is written, and no file is looked at, to know it.
//!
//! What counts is a cause that would fail another write too: a lock held
//! longer than the busy timeout, a full disk, a read-only or broken file
//! system. An object that is missing or exists already does not.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use musubi_model::error::StoreError;
use musubi_model::id::TenantId;
use rusqlite::ErrorCode;

/// Why a write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Another process held the lock. Taking it is enough to end this.
    Locked,
    /// The file system refused. Only a commit that wrote something ends this.
    Disk,
}

impl Fault {
    /// `None` for an error that says nothing about other writes.
    pub(crate) fn of(e: &StoreError) -> Option<Self> {
        let e = match e {
            StoreError::Busy => return Some(Fault::Locked),
            StoreError::Io(_) => return Some(Fault::Disk),
            StoreError::Backend(e) => e.downcast_ref::<rusqlite::Error>()?,
            _ => return None,
        };
        match e.sqlite_error_code()? {
            ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure
            | ErrorCode::ReadOnly
            | ErrorCode::CannotOpen
            | ErrorCode::PermissionDenied
            | ErrorCode::FileLockingProtocolFailed => Some(Fault::Disk),
            _ => None,
        }
    }

    /// What is left of `before` after a write ended with `r`; `wrote` says
    /// whether a good one changed anything.
    fn after<T>(before: Option<Self>, r: Result<T, &StoreError>, wrote: bool) -> Option<Self> {
        match r {
            Err(e) => Fault::of(e).or(before),
            Ok(_) if wrote => None,
            Ok(_) => before.filter(|f| *f != Fault::Locked),
        }
    }
}

/// The last fault of one database file.
#[derive(Default)]
pub(crate) struct FileFault(Mutex<Option<Fault>>);

impl FileFault {
    /// Called with the writer's lock held, so that the last write counts.
    pub(crate) fn note<T>(&self, r: Result<T, &StoreError>, wrote: bool) {
        let mut f = self.0.lock().unwrap_or_else(|p| p.into_inner());
        *f = Fault::after(*f, r, wrote);
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

/// A kind of write under `tenants/`. Each keeps its own fault: on a full disk
/// one can still succeed, in space it has already, while another fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Place {
    /// The files of a new tenant; a creation that works ends its fault.
    Creation,
    /// Opening a tenant's files, which writes next to them.
    Open(TenantId),
    /// A tenant's `main.db`.
    Main(TenantId),
    /// A tenant's `outbox.db`, by a step of its writer. A fault while a record
    /// is applied stops the accept log instead.
    Outbox(TenantId),
}

impl Place {
    fn tenant(self) -> Option<TenantId> {
        match self {
            Place::Creation => None,
            Place::Open(t) | Place::Main(t) | Place::Outbox(t) => Some(t),
        }
    }
}

/// The faults under `tenants/`.
#[derive(Default)]
pub(crate) struct TenantFaults(Mutex<HashMap<Place, Fault>>);

impl TenantFaults {
    fn lock(&self) -> MutexGuard<'_, HashMap<Place, Fault>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `exists` says whether the place is still there; it is asked only about a
    /// fault, under the lock [`Self::forget`] takes after the files are gone. So a
    /// write that raced the deletion of its tenant leaves nothing behind.
    pub(crate) fn note<T>(
        &self,
        place: Place,
        r: Result<T, &StoreError>,
        wrote: bool,
        exists: impl FnOnce() -> bool,
    ) {
        let mut faults = self.lock();
        match Fault::after(faults.get(&place).copied(), r, wrote) {
            Some(f) if exists() => faults.insert(place, f),
            _ => faults.remove(&place),
        };
    }

    /// Drops what is known of `t`, whose files are gone.
    pub(crate) fn forget(&self, t: TenantId) {
        self.lock().retain(|p, _| p.tenant() != Some(t));
    }

    pub(crate) fn any(&self) -> bool {
        !self.lock().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use musubi_model::store::Storage as _;

    use super::*;
    use crate::SqliteStorage;

    fn sqlite(code: i32) -> StoreError {
        let e = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        crate::Error::from(e).into()
    }

    #[test]
    fn only_a_cause_other_writes_share_is_a_fault() {
        use rusqlite::ffi;
        assert_eq!(Fault::of(&sqlite(ffi::SQLITE_BUSY)), Some(Fault::Locked));
        for code in [
            ffi::SQLITE_FULL,
            ffi::SQLITE_IOERR,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_CANTOPEN,
        ] {
            assert_eq!(Fault::of(&sqlite(code)), Some(Fault::Disk), "{code}");
        }
        for e in [
            sqlite(ffi::SQLITE_CONSTRAINT),
            StoreError::NotFound,
            StoreError::AlreadyExists,
        ] {
            assert_eq!(Fault::of(&e), None, "{e}");
        }
    }

    #[test]
    fn a_good_write_ends_a_fault_it_disproves() {
        let f = FileFault::default();
        let (busy, full) = (StoreError::Busy, sqlite(rusqlite::ffi::SQLITE_FULL));
        f.note::<()>(Err(&busy), false);
        assert!(f.is_set());
        f.note(Ok(()), false);
        assert!(!f.is_set(), "the lock was taken");

        f.note::<()>(Err(&full), false);
        f.note(Ok(()), false);
        assert!(f.is_set(), "nothing was written");
        f.note::<()>(Err(&StoreError::NotFound), false);
        assert!(f.is_set(), "a refusal of its own");
        f.note(Ok(()), true);
        assert!(!f.is_set());
    }

    #[test]
    fn a_tenants_failed_commit_shows_until_the_next_good_one_or_its_deletion() {
        let d = tempfile::tempdir().unwrap();
        let s = SqliteStorage::new(d.path(), 2).unwrap();
        let [full, other] = [1, 2].map(TenantId::from_u128);
        let [full_db, other_db] = [full, other].map(|t| {
            s.create_tenant(t).unwrap();
            s.open(t).unwrap()
        });
        let run = |db: &crate::SqliteTenant, sql: &str| {
            let r = db.shared.write(|tx| Ok(tx.execute_batch(sql)?));
            r.map_err(|e| e.0)
        };
        // SQLite's own disk full: the file may not grow.
        let fill = "INSERT INTO big VALUES (zeroblob(1 << 20))";
        run(&full_db, "CREATE TABLE big (b)").unwrap();
        run(&other_db, "CREATE TABLE big (b)").unwrap();
        assert!(!s.writes_fail());

        run(&full_db, "PRAGMA max_page_count = 1").unwrap();
        run(&full_db, fill).unwrap_err();
        assert!(s.writes_fail());
        run(&other_db, fill).unwrap();
        assert!(s.writes_fail(), "another file's write proves nothing");
        run(&full_db, "PRAGMA max_page_count = 4294967294").unwrap();
        assert!(s.writes_fail(), "nothing was written");
        run(&full_db, fill).unwrap();
        assert!(!s.writes_fail());

        run(&full_db, "PRAGMA max_page_count = 1").unwrap();
        run(&full_db, fill).unwrap_err();
        assert!(s.writes_fail());
        s.delete_tenant(full).unwrap();
        assert!(!s.writes_fail());
        run(&full_db, fill).unwrap_err();
        assert!(!s.writes_fail(), "the files are gone");
    }
}
