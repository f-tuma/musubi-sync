//! `musubi-syncd accept-outbox-loss`: the operator accepts that the
//! undelivered changes of a tenant without its `outbox.db` are gone
//! ([`crate::LostOutboxes`]), and the tenant goes on with a new outbox.
//!
//! `main.db` still shows those changes, though the provider never got them,
//! so every collection is read again in full: the provider's state replaces
//! an undelivered edit, brings back an object whose deletion was not
//! delivered and removes a created one it never got. The tenant's jobs, which
//! failed and backed off while it was refused, are due at once.
//!
//! A crash at any point leaves the tenant without an outbox, still refused,
//! and a rerun does the rest: the new outbox appears last and complete.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use musubi_model::TenantId;
use musubi_model::error::StoreError;
use musubi_model::store::Pos;

use crate::acceptlog::{AcceptLogError, log_keys};
use crate::outbox::Outbox;
use crate::schema::{MAIN_MIGRATIONS, MAIN_VERSION, migrate, probe_version};
use crate::{SqliteControl, checkpoint_close, connect, lost, sync_dir, tenant};

/// Why the loss was not accepted; nothing of the tenant changed unless it is
/// an I/O or database error.
#[derive(Debug, thiserror::Error)]
pub enum LossError {
    /// `control.db` has no such tenant.
    #[error("tenant {0} does not exist")]
    UnknownTenant(TenantId),
    /// The outbox is there and holds everything `main.db` does.
    #[error("tenant {0} has its outbox.db: nothing was lost")]
    NotLost(TenantId),
    /// The log lacks mutations the tenant holds.
    #[error(
        "the accept log ends at {head}, but the tenant holds mutations up to position \
         {projected}: restore the node from a backup"
    )]
    LogBehindTenant {
        /// The log's last position.
        head: u64,
        /// `meta.projected` of `main.db`.
        projected: u64,
    },
    /// The accept log.
    #[error(transparent)]
    Log(#[from] AcceptLogError),
    /// The tenant's files or `control.db`.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What accepting the loss did.
#[derive(Debug)]
pub struct Loss {
    /// The new outbox starts here: the log's last position.
    pub r: Pos,
    /// The keys of the tenant's changes still in the log, the lost ones among
    /// them; a retry of one is refused as lost.
    pub keys: usize,
    /// Placements that waited for a delivery or had a conflict.
    pub placements: usize,
    /// Collections that are read again in full.
    pub collections: usize,
    /// Where an empty outbox left by an earlier version went.
    pub aside: Option<PathBuf>,
}

/// Accepts the loss of tenant `t`'s outbox under `tenants`. The node must be
/// stopped and `log_dir` its accept log.
pub fn accept_outbox_loss(
    control: &SqliteControl,
    tenants: &Path,
    log_dir: &Path,
    t: TenantId,
    now: Timestamp,
) -> Result<Loss, LossError> {
    if !control.is_live(t)? {
        return Err(LossError::UnknownTenant(t));
    }
    let dir = tenants.join(t.to_string());
    let (main, outbox) = (dir.join("main.db"), dir.join("outbox.db"));
    let (found, supported) = (
        probe_version(&main).map_err(StoreError::from)?,
        MAIN_VERSION,
    );
    if found > supported {
        return Err(StoreError::SchemaTooNew { found, supported }.into());
    }
    let missing = lost::outbox_lost(&dir)?;
    let projected = lost::projected(&main).map_err(StoreError::from)?;
    let applied = Outbox::read_meta(&outbox)?.applied;
    if !missing && projected <= applied {
        return Err(LossError::NotLost(t));
    }
    let (log_id, restored_at) = control.accept_log()?;
    let log = log_keys(log_dir, log_id, t)?;
    if !missing && (log.first..=log.head).contains(&projected) {
        // The next start replays them.
        return Err(LossError::NotLost(t));
    }
    if log.head < projected.max(restored_at) {
        return Err(LossError::LogBehindTenant {
            head: log.head,
            projected: projected.max(restored_at),
        });
    }

    let aside = if missing {
        None
    } else {
        Some(set_aside(&outbox, now)?)
    };
    let (placements, collections) = read_again(&main, now)?;
    control.run_now(t, now)?;
    let r = Pos(log.head);
    Outbox::create_with(&outbox, |new| {
        Outbox::mark_restored(new, r, &log.keys, Pos(log.first), now).map(drop)
    })?;
    Ok(Loss {
        r,
        keys: log.keys.len(),
        placements,
        collections,
        aside,
    })
}

/// Renames the outbox, its WAL folded in, to `outbox.db.lost-<seconds>`.
fn set_aside(outbox: &Path, now: Timestamp) -> Result<PathBuf, StoreError> {
    let to = outbox.with_file_name(format!("outbox.db.lost-{}", now.as_second()));
    let c = connect(outbox, "FULL", 1000)?;
    checkpoint_close(c)?;
    std::fs::rename(outbox, &to).map_err(StoreError::Io)?;
    sync_dir(outbox.parent().unwrap_or(Path::new("."))).map_err(StoreError::Io)?;
    Ok(to)
}

/// Makes the next sync read every collection in `main` again in full and
/// take the provider's state over what is stored. Returns the placements that
/// were not `synced` and the collections.
fn read_again(main: &Path, now: Timestamp) -> Result<(usize, usize), StoreError> {
    let mut c = connect(main, "FULL", 1000)?;
    migrate(&mut c, MAIN_MIGRATIONS)?;
    let r = tenant::read_again(&mut c, now)?;
    checkpoint_close(c)?;
    Ok(r)
}
