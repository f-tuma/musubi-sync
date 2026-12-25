//! A full read of collections on request (`POST /v1/reread`): the stored
//! delta cursor is forgotten, so the next sync of each collection reads it
//! whole. Items are matched by their remote key as in any full read, so ids
//! stay, and what the provider no longer lists goes when the read finishes;
//! a create the provider has not answered yet is provisional and stays.
//!
//! No request is lost and requests in a row cost at most one full read per
//! `Config::reread_every`: a request joins only a full read that has not
//! begun, and one that may begin at once forgets the cursor itself. One that
//! comes while a full read runs, or within
//! `Config::reread_every` of the end of the last, queues one more read
//! (a `JobKind::Sync` with `whole`), due when that read has ended and the window has
//! passed; further requests merge into that job, so at most one waits. The
//! read is an ordinary sync job, so the account's request slots, its rate
//! and a provider's `Retry-After` hold, and it waits for the retry of a
//! failed sync of the collection.

use jiff::Timestamp;
use musubi_model::control::{JobKind, JobSpec, Lane};
use musubi_model::store::CollectionState;
use musubi_model::{AccountId, CollectionId, Storage, StoreError, TenantId, TenantStore};

use crate::jobs::BUSY_WAIT;
use crate::{Engine, EngineError, after};

impl<S: Storage + 'static> Engine<S> {
    /// Makes a full read of each of `cols` (collections of `tenant`) that
    /// begins after this call, and queues it. Durable once it returns: a
    /// restart reads them whole without being asked again. A collection that
    /// is unknown or gone is skipped.
    pub async fn reread(&self, tenant: TenantId, cols: &[CollectionId]) -> Result<(), EngineError> {
        for &id in cols {
            // A running sync finishes first, so a read that has begun is
            // never taken for one that waits.
            let _lock = self.lock(id).lock_owned().await;
            let Some(col) = self.collection(tenant, id).await? else {
                continue;
            };
            if col.gone {
                continue;
            }
            if col.cursor.is_none() && col.active_read.is_none() {
                // A full read that has not begun answers the request.
                self.ensure_full(tenant, col.account, id).await?;
                continue;
            }
            match self.reread_due(&col) {
                Some(due) => {
                    self.enqueue(reread_job(tenant, col.account, id, due))
                        .await?
                }
                None => self.begin_reread(tenant, col.account, id).await?,
            }
        }
        Ok(())
    }

    /// Runs a `JobKind::Sync` with `whole`: forgets the collection's delta cursor and
    /// queues its full read, or returns when to try again.
    pub(crate) async fn start_reread(
        &self,
        tenant: TenantId,
        account: AccountId,
        id: CollectionId,
    ) -> Result<Option<Timestamp>, EngineError> {
        // A running sync would store a cursor after the drop.
        let Ok(_lock) = self.lock(id).try_lock_owned() else {
            return Ok(Some(after(self.now(), BUSY_WAIT)));
        };
        let Some(col) = self.collection(tenant, id).await? else {
            return Ok(None);
        };
        if col.gone {
            return Ok(None);
        }
        if let Some(due) = self.reread_due(&col) {
            return Ok(Some(due));
        }
        self.begin_reread(tenant, account, id).await?;
        Ok(None)
    }

    /// Forgets the delta cursor of collection `id` and queues its full read;
    /// under the collection lock, with no full read running.
    async fn begin_reread(
        &self,
        tenant: TenantId,
        account: AccountId,
        id: CollectionId,
    ) -> Result<(), EngineError> {
        match self.write(tenant, move |s| s.drop_cursor(id)).await {
            // `false`: no cursor stored, the next sync reads whole anyway.
            Ok(_) => {}
            Err(EngineError::Store(StoreError::NotFound)) => return Ok(()),
            Err(e) => return Err(e),
        }
        self.with_col(id, |rt| rt.reread = true);
        self.ensure_full(tenant, account, id).await
    }

    /// When a full read of `col` asked for now may begin, `None` for at
    /// once: after the one that runs, `Config::reread_every` after the end
    /// of the last, and not before the retry of a failed sync.
    fn reread_due(&self, col: &CollectionState) -> Option<Timestamp> {
        let (now, every) = (self.now(), self.inner.config.reread_every);
        if col.active_read.is_some() {
            return Some(after(now, every));
        }
        let ended = col.status.full_read_at.map(|t| after(t, every));
        let retry = self.with_col(col.id, |rt| rt.retry_at);
        ended.max(retry).filter(|due| *due > now)
    }
}

/// The job of a full read on request; one waits per collection.
fn reread_job(
    tenant: TenantId,
    account: AccountId,
    collection: CollectionId,
    due: Timestamp,
) -> JobSpec {
    JobSpec {
        tenant,
        lane: Lane::Background,
        kind: JobKind::Sync {
            account,
            collection,
            whole: true,
        },
        priority: 0,
        due,
        dedup: Some(format!("reread:{collection}")),
    }
}
