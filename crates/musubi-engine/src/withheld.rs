//! Objects the provider lists but does not give.
//!
//! A batch of direct reads that fails may fail for one of its objects or for
//! all that the collection has. The collection itself tells which: it is read
//! once more. If it does not answer, the error is the collection's and the
//! page waits with everything in it. If it answers, the objects are read one by
//! one, and those that fail alone are withheld:
//!
//! - The item stays as it is stored, and the read that listed it has seen it,
//!   so nothing is deleted. The other objects of its page come in.
//! - The object is asked for again ([`RETRY`], [`REFUSED_AGAIN`]), until an
//!   answer that shows it, or that it is gone, is written.
//! - As long as an object is withheld, the collection has an error with the
//!   number of them.
//!
//! What is withheld is kept in memory. The stored validator is still the old
//! one, or there is no item, so after a restart the next full read finds the
//! object changed and asks for it.

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use jiff::Timestamp;
use musubi_model::provider::{FetchHint, Start};
use musubi_model::remote::{RemoteObject, RemoteRef};
use musubi_model::store::{CollectionError, CollectionState, PageWrite};
use musubi_model::{CollectionId, RemoteKey, Storage, SyncError, TenantId, TenantStore};

use crate::asof::REFUSED_AGAIN;
use crate::jobs::{Cx, backoff, fetch_batch};
use crate::{Engine, EngineError, after};

/// The first direct read after a temporary error of one object; each further
/// one waits twice as long as the one before, up to an hour.
const RETRY: Duration = Duration::from_secs(60);

/// The withheld objects of a collection: how often each was asked for, and
/// when it is asked for again.
#[derive(Default)]
pub(crate) struct Withheld(BTreeMap<RemoteKey, (u32, Timestamp)>);

impl Withheld {
    /// The objects `keys` are written as the provider gives them.
    pub(crate) fn given(&mut self, keys: &[RemoteKey]) {
        for k in keys {
            self.0.remove(k);
        }
    }

    fn failed(&mut self, key: RemoteKey, refused: bool, now: Timestamp) {
        let (tries, at) = self.0.entry(key).or_insert((0, now));
        let wait = match refused {
            true => REFUSED_AGAIN,
            false => backoff(RETRY, *tries),
        };
        *tries += 1;
        *at = after(now, wait);
    }
}

impl<S: Storage + 'static> Engine<S> {
    /// [`Engine::fetch`] where one object must not hold the others. Returns
    /// what was found, and the keys withheld (see the module), which says
    /// nothing about whether those objects exist.
    pub(crate) async fn fetch_each(
        &self,
        cx: &Cx,
        col: &CollectionState,
        refs: Vec<RemoteRef>,
    ) -> Result<(Vec<RemoteObject>, Vec<RemoteKey>), EngineError> {
        let of_object =
            |e: &SyncError| matches!(e, SyncError::Permanent(_) | SyncError::Transient(_));
        let (mut out, mut failed) = (Vec::new(), Vec::new());
        let mut answers = false;
        for chunk in refs.chunks(fetch_batch(cx)) {
            match cx.provider.fetch(cx, chunk).await {
                Err(e) if of_object(&e) => {}
                found => {
                    out.extend(found?);
                    continue;
                }
            }
            if !answers {
                self.ask_collection(cx, col).await?;
                answers = true;
            }
            for one in chunk {
                match cx.provider.fetch(cx, std::slice::from_ref(one)).await {
                    Err(e) if of_object(&e) => failed.push((one.key.clone(), e)),
                    found => out.extend(found?),
                }
            }
        }
        if let Some((_, e)) = failed.first() {
            // No key: a DAV path may name the user.
            tracing::warn!(collection = %col.id, objects = failed.len(), error = %e, "the provider does not give some objects; they stay as stored");
        }
        let now = self.now();
        let keys = self.with_col(col.id, |rt| {
            let keys = failed.into_iter().map(|(key, e)| {
                let refused = matches!(e, SyncError::Permanent(_));
                rt.withheld.failed(key.clone(), refused, now);
                key
            });
            keys.collect()
        });
        Ok((out, keys))
    }

    /// Reads a page of `col`, only for whether the provider gives it.
    async fn ask_collection(&self, cx: &Cx, col: &CollectionState) -> Result<(), EngineError> {
        let mut hint = FetchHint::new(Start::Full);
        hint.page_size = self.inner.config.page_size;
        let cursor = col.cursor.clone();
        let mut pages = cx.provider.changes(cx, &col.remote.remote, cursor, hint);
        match pages.next().await {
            // The collection answers, though not from there.
            Some(Err(SyncError::CursorExpired)) => Ok(()),
            Some(Err(e)) => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// The objects `w` writes that were withheld until now.
    pub(crate) fn given(&self, w: &PageWrite) -> Vec<RemoteKey> {
        self.with_col(w.collection, |rt| {
            let keys = w.upserts.iter().map(|u| &u.key);
            let keys = keys.chain(&w.unchanged).chain(&w.removals);
            keys.filter(|k| rt.withheld.0.contains_key(*k))
                .cloned()
                .collect()
        })
    }

    /// Asks for the withheld objects of `col` that are due.
    pub(crate) async fn ask_withheld(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let (id, now) = (col.id, self.now());
        let mut new: Vec<RemoteKey> = self.with_col(id, |rt| {
            let due = rt.withheld.0.iter().filter(|(_, (_, at))| *at <= now);
            due.map(|(k, _)| k.clone()).collect()
        });
        if new.is_empty() {
            return Ok(());
        }
        let keys = new.clone();
        let known = self
            .read(tenant, move |s| s.items_by_remote(id, &keys))
            .await?;
        new.retain(|k| !known.iter().any(|s| s.key == *k));
        self.verify(tenant, cx, col, known, new, None).await
    }

    /// The error of a collection with withheld objects, and when the next of
    /// them is asked for.
    pub(crate) fn withheld(
        &self,
        id: CollectionId,
    ) -> (Option<CollectionError>, Option<Timestamp>) {
        let (n, next) = self.with_col(id, |rt| {
            let all = &rt.withheld.0;
            (all.len(), all.values().map(|(_, at)| *at).min())
        });
        let error = (n > 0).then(|| CollectionError {
            message: format!(
                "the provider does not give {n} object(s); they stay as stored and are asked for again"
            ),
            at: self.now(),
            permanent: false,
        });
        (error, next)
    }
}
