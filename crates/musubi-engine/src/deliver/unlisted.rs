//! A create that is found by its content alone (`candidates`) is not sent
//! before this process has listed its collection to the end once: a search
//! for it would have no point to start from, and a deletion of it in the
//! provider's own app would go unseen (docs/plan/phase3.md 5.3).
//!
//! The wait asks for the listing itself, ends with it, and never goes on
//! silently: a listing that fails, or takes longer than a recovery pass, is a
//! failure of the delivery in passing (`retry`: a growing delay, the
//! account's outage in the log), and the mutation says why it waits
//! ([`Engine::mutation`]).

use jiff::Timestamp;
use musubi_model::control::Lane;
use musubi_model::store::DueDelivery;
use musubi_model::{CollectionId, Storage, SyncError, TenantId};
use serde_json::json;

use super::{RECOVERY, Ready, Step, lock};
use crate::jobs::sync_job;
use crate::{Engine, EngineError, MISSING_SCOPE, after};

/// Why a create waits: the `reason` of its delivery.
const REASON: &str = "collection_not_listed";

/// A placement whose create waits for the first listing of `collection`.
pub(super) struct Unlisted {
    collection: CollectionId,
    since: Timestamp,
    /// What is known of the listing, for the application.
    message: String,
}

impl<S: Storage + 'static> Engine<S> {
    /// Holds the create of `r`: nothing is recorded as sent. The listing is
    /// asked for when the wait begins and again after each failure's delay.
    pub(super) async fn await_listing(&self, r: &Ready<'_>) -> Result<Step, EngineError> {
        let (key, id, now) = ((r.tenant, r.p), r.col.id, self.now());
        let error = r.col.status.error.as_ref();
        if error.is_some_and(|e| e.message == MISSING_SCOPE) {
            // Not listed before a discovery finds the kind authorised again.
            let e = SyncError::MissingScope { kind: r.item.kind };
            return self
                .provider_error(r.tenant, r.p, r.t, &r.rec, r.rev, e.into(), false)
                .await;
        }
        let (began, failure) = {
            let mut all = lock(&self.inner.delivery.unlisted);
            let began = !all.contains_key(&key);
            let u = all.entry(key).or_insert(Unlisted {
                collection: id,
                since: now,
                message: String::new(),
            });
            // An older error says nothing of the listing asked for here.
            let failed = error.filter(|e| !began && e.at >= u.since);
            u.message = match failed {
                Some(e) => format!("the collection cannot be listed: {}", e.message),
                None => "the collection is not listed yet".into(),
            };
            let late = after(u.since, RECOVERY) <= now;
            (began, (failed.is_some() || late).then(|| u.message.clone()))
        };
        if began || failure.is_some() {
            let job = sync_job(r.tenant, r.rec.id, id, Lane::Sync, now);
            self.enqueue(job).await?;
        }
        // Ended before the wait was noted: nothing else would wake it.
        if self.with_col(id, |rt| rt.listed_to.is_some()) {
            lock(&self.inner.delivery.unlisted).remove(&key);
            return Ok(Step::Done);
        }
        Ok(match failure {
            Some(why) => Step::Down(SyncError::Transient(why.into()).into()),
            None => Step::Wait,
        })
    }

    /// `id` was listed to its end: the creates that waited for it go out now.
    pub(crate) fn listing_ended(&self, tenant: TenantId, id: CollectionId) {
        let mut held = Vec::new();
        lock(&self.inner.delivery.unlisted).retain(|&(t, p), u| {
            let waited = t == tenant && u.collection == id;
            if waited {
                held.push(p);
            }
            !waited
        });
        for p in &held {
            self.retry_now(tenant, *p);
        }
        if !held.is_empty() {
            self.wake_delivery(tenant);
        }
    }

    /// Why the delivery `d` waits for a listing, as an outcome's JSON.
    pub(super) fn unlisted(&self, tenant: TenantId, d: &DueDelivery) -> Option<String> {
        let all = lock(&self.inner.delivery.unlisted);
        let u = all.get(&(tenant, d.placement))?;
        Some(json!({ "reason": REASON, "message": u.message }).to_string())
    }

    /// Forgets the waits of `tenant`'s placements that have nothing due any
    /// more (`listed`: everything it has due).
    pub(super) fn keep_unlisted(&self, tenant: TenantId, listed: &[DueDelivery]) {
        lock(&self.inner.delivery.unlisted)
            .retain(|&(t, p), _| t != tenant || listed.iter().any(|d| d.placement == p));
    }
}
