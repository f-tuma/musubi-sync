//! A full read of collections on request (`POST /v1/reread`): the stored
//! delta cursor is forgotten, so the next sync of each collection reads it
//! whole. Items are matched by their remote key as in any full read, so ids
//! stay, and what the provider no longer lists goes when the read finishes;
//! a create the provider has not answered yet is provisional and stays.
//!
//! A request costs at most one full read per collection: one that comes
//! while a full read runs, or within `Config::reread_every` of the end of the last
//! one, joins that read, and one that comes while it waits merges into its
//! job. The read is an ordinary sync job, so the
//! account's request slots, its rate and a provider's `Retry-After` hold,
//! and it waits for the retry of a failed sync of the collection.

use jiff::Timestamp;
use musubi_model::store::CollectionState;
use musubi_model::{CollectionId, Storage, TenantId, TenantStore};

use crate::{Engine, EngineError, after};

impl<S: Storage + 'static> Engine<S> {
    /// Makes the next sync of each of `cols` (collections of `tenant`) a
    /// full read and queues it. Durable once it returns: a restart reads
    /// them whole without being asked again. A collection whose full read
    /// runs or ended within `Config::reread_every` keeps that read; one that is
    /// unknown or gone is skipped.
    pub async fn reread(&self, tenant: TenantId, cols: &[CollectionId]) -> Result<(), EngineError> {
        for &id in cols {
            let asked = self.now();
            let Some(col) = self.collection(tenant, id).await? else {
                continue;
            };
            if self.joins(&col, asked) {
                continue;
            }
            // A running sync finishes first: the cursor it stores after the
            // drop would make the next sync a delta again. It may have
            // started or ended a full read meanwhile.
            let _lock = self.lock(id).lock_owned().await;
            let Some(col) = self.collection(tenant, id).await? else {
                continue;
            };
            if self.joins(&col, asked) {
                continue;
            }
            // `false`: a full read started meanwhile keeps its resume cursor.
            match self.write(tenant, move |s| s.drop_cursor(id)).await {
                Ok(true) => {}
                Ok(false) | Err(EngineError::Store(musubi_model::StoreError::NotFound)) => continue,
                Err(e) => return Err(e),
            }
            self.with_col(id, |rt| rt.reread = true);
            // Without the job the next sync of the collection queues it.
            self.ensure_full(tenant, col.account, id).await?;
        }
        Ok(())
    }

    /// Whether a request made at `asked` is answered by a full read of `col`
    /// that runs, or ended since `asked` or within `Config::reread_every`.
    fn joins(&self, col: &CollectionState, asked: Timestamp) -> bool {
        let ended = col.status.full_read_at;
        col.gone
            || col.active_read.is_some()
            || ended.is_some_and(|t| {
                t >= asked || after(t, self.inner.config.reread_every) > self.now()
            })
    }
}
