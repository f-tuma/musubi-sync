//! Tenants whose `outbox.db` was lost: `main.db` exists and the outbox with
//! the accepted, not yet delivered changes does not. Such a tenant is not
//! opened, nothing is accepted, delivered or synced for it, and its records
//! stay in the accept log, while the node serves the other tenants. The way
//! out is the original file, a restore, or [`crate::outbox_loss`].

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use musubi_model::error::StoreError;
use musubi_model::{Chain, TenantId};

use crate::outbox::Outbox;
use crate::schema::{open_probe, probe_version};
use crate::{Result, corrupt, left_behind};

/// The `main.db` schema since which every tenant has an outbox: older files
/// come from before phase 3 and never had one.
const WITH_OUTBOX: u32 = 4;

/// The tenants found without their outbox since the start, shared by the
/// storage and the accept log. A tenant stays in it until the node restarts,
/// so a file put back under a running node never meets half-stopped writers.
#[derive(Clone, Default)]
pub struct LostOutboxes(Arc<Mutex<HashMap<TenantId, String>>>);

impl LostOutboxes {
    fn lock(&self) -> MutexGuard<'_, HashMap<TenantId, String>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the outbox of tenant `t` in `dir` is lost. A tenant from before
    /// phase 3 gets its first, empty one here, before its `main.db` is
    /// migrated. A tenant without `main.db` has lost no outbox: opening it
    /// says what is wrong.
    pub(crate) fn is_lost(&self, t: TenantId, dir: &Path) -> Result<bool, StoreError> {
        if self.lock().contains_key(&t) {
            return Ok(true);
        }
        let why = match outbox_lost(dir) {
            Ok(false) => return Ok(false),
            Ok(true) => {
                let left = left_behind(&dir.join("outbox.db")).map_err(StoreError::Io)?;
                let keep: String = left
                    .iter()
                    .map(|s| format!("; keep its outbox.db{s}"))
                    .collect();
                format!(
                    "outbox.db is missing: the tenant's undelivered changes are gone with it; \
                     put the file back, restore the node or accept the loss{keep}"
                )
            }
            Err(e @ (StoreError::Io(_) | StoreError::Busy)) => return Err(e),
            // One damaged tenant must not stop the node for the others.
            Err(e) => format!("outbox.db is missing and main.db cannot be read: {e}"),
        };
        self.mark(t, why);
        Ok(true)
    }

    /// Like [`LostOutboxes::is_lost`], as the error every use of the tenant gets.
    pub(crate) fn check(&self, t: TenantId, dir: &Path) -> Result<(), StoreError> {
        match self.is_lost(t, dir)? {
            true => Err(self.refusal(t)),
            false => Ok(()),
        }
    }

    /// The error of a tenant [`LostOutboxes::is_lost`] is true for.
    pub(crate) fn refusal(&self, t: TenantId) -> StoreError {
        StoreError::Corrupt(self.lock().get(&t).cloned().unwrap_or_default())
    }

    /// Whether an earlier version replaced the lost outbox of `t` by an empty
    /// one, which refuses the tenant too: `main.db` holds a mutation the outbox,
    /// at `applied`, does not, and its record is not among the `kept` ones of
    /// the log to replay. (After a power loss it is.)
    pub(crate) fn is_emptied(
        &self,
        t: TenantId,
        main: &Path,
        applied: u64,
        kept: &RangeInclusive<u64>,
    ) -> bool {
        let projected = match projected(main) {
            Ok(p) => p,
            // Opening the tenant fails on it too; the node starts for the others.
            Err(e) => {
                let e = StoreError::from(e);
                tracing::error!(tenant = %t, error = %Chain(&e), "reading main.db");
                return false;
            }
        };
        let emptied = projected > applied && !kept.contains(&projected);
        if emptied {
            self.mark(
                t,
                format!(
                    "outbox.db was lost and is empty: main.db holds mutations up to position \
                     {projected}, the outbox up to {applied}; put the file back, restore the \
                     node or accept the loss"
                ),
            );
        }
        emptied
    }

    /// Refuses tenant `t` from now on; logged (and reported) once.
    pub(crate) fn mark(&self, t: TenantId, why: String) {
        if let std::collections::hash_map::Entry::Vacant(v) = self.lock().entry(t) {
            tracing::error!(tenant = %t, error = %why, "tenant not opened");
            v.insert(why);
        }
    }
}

/// Whether the tenant in `dir` had an outbox and has none, which a `-wal` or
/// `-shm` left of it says too; creates the first one of a tenant from before
/// phase 3.
pub(crate) fn outbox_lost(dir: &Path) -> Result<bool, StoreError> {
    let outbox = dir.join("outbox.db");
    let main = dir.join("main.db");
    let left = left_behind(&outbox).map_err(StoreError::Io)?;
    if outbox.try_exists().map_err(StoreError::Io)? || !main.try_exists().map_err(StoreError::Io)? {
        return Ok(false);
    }
    if !left.is_empty() || probe_version(&main)? >= WITH_OUTBOX {
        return Ok(true);
    }
    Outbox::create(&outbox)?;
    Ok(false)
}

/// Whether the outbox of the tenant whose `main.db` is `main` can be replaced
/// by an empty one in a copy (a backup).
pub(crate) fn never_had_outbox(main: &Path) -> Result<bool> {
    Ok(probe_version(main)? < WITH_OUTBOX)
}

/// `meta.projected` of the `main.db` at `path`, read without changing it; 0
/// for a missing file and before schema 4 brought it.
pub(crate) fn projected(path: &Path) -> Result<u64> {
    use rusqlite::OptionalExtension as _;
    let Some(c) = open_probe(path)? else {
        return Ok(0);
    };
    if crate::schema::main_version(&c)? < WITH_OUTBOX {
        return Ok(0);
    }
    let v: i64 = c
        .query_row("SELECT v FROM meta WHERE k = 'projected'", [], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    u64::try_from(v).map_err(|_| corrupt(format!("main.db: meta.projected = {v}")))
}
