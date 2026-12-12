//! Exclusive `flock` on a file, released when its holder drops it.
//!
//! A child process forked by any thread shares the lock's open file
//! description until it execs (`O_CLOEXEC` closes it only then), and `flock`
//! keeps the lock while any copy is open. [`LockFile`] therefore unlocks
//! explicitly on drop, so the lock is free once the holder is gone.
//!
//! A holder that crashes never runs `Drop`: the kernel closes its descriptor,
//! and the lock stays held until every child it forked has exec'd or exited.

use std::fs::{File, TryLockError};
use std::path::Path;

/// The exclusive lock on one file, held until dropped.
#[derive(Debug)]
pub struct LockFile(File);

impl LockFile {
    /// Opens `path` (creating it) and locks it exclusively without waiting:
    /// [`TryLockError::WouldBlock`] while another holder has it.
    pub fn try_lock(path: &Path) -> Result<Self, TryLockError> {
        let f = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(TryLockError::Error)?;
        f.try_lock()?;
        Ok(Self(f))
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if let Err(e) = self.0.unlock() {
            tracing::error!("unlocking a lock file: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of the descriptor, as a child forked before exec holds it,
    /// does not keep the lock once its holder dropped it.
    #[test]
    fn a_dropped_lock_is_free_while_a_forked_copy_lives() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("x.lock");
        let lock = LockFile::try_lock(&path).unwrap();
        let forked = lock.0.try_clone().unwrap();
        assert!(matches!(
            LockFile::try_lock(&path),
            Err(TryLockError::WouldBlock)
        ));
        drop(lock);
        drop(LockFile::try_lock(&path).expect("free after the drop"));
        drop(forked);
    }
}
