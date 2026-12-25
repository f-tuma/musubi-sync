//! A full read of collections on request (`POST /v1/reread`): the stored
//! delta cursor is forgotten, so the next sync of each collection reads it
//! whole. Items are matched by their remote key as in any full read, so ids
//! stay, and what the provider no longer lists goes when the read finishes;
//! a create the provider has not answered yet is provisional and stays.

use musubi_model::{CollectionId, Storage, TenantId, TenantStore};

use crate::{Engine, EngineError};

impl<S: Storage + 'static> Engine<S> {
    /// Makes the next sync of each of `cols` (collections of `tenant`) a
    /// full read and queues it. Durable once it returns: a restart reads
    /// them whole without being asked again. A collection already in a full
    /// read keeps that read; one that is unknown or gone is skipped.
    pub async fn reread(&self, tenant: TenantId, cols: &[CollectionId]) -> Result<(), EngineError> {
        for &id in cols {
            let Some(col) = self.collection(tenant, id).await? else {
                continue;
            };
            if col.gone || col.active_read.is_some() {
                continue;
            }
            // A running sync finishes first: the cursor it stores after the
            // drop would make the next sync a delta again.
            let _lock = self.lock(id).lock_owned().await;
            match self.write(tenant, move |s| s.drop_cursor(id)).await {
                Ok(_) => {}
                Err(EngineError::Store(musubi_model::StoreError::NotFound)) => continue,
                Err(e) => return Err(e),
            }
            // Without the job the next sync of the collection queues it.
            self.ensure_full(tenant, col.account, id).await?;
        }
        Ok(())
    }
}
