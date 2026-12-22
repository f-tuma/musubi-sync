//! Provider answers against what was recorded since they were asked for.
//!
//! A sync and the delivery worker of a collection run at the same time, so
//! an answer of the provider (a page, an object read back) can be older than
//! the state the other one recorded meanwhile. Validators have no order: an
//! answer is known to be newer only than what was recorded before it was
//! asked for. Every write of provider state therefore compares, in its own
//! transaction, what is stored now with what was when it asked; an item that
//! moved is read again, and the recorded state never moves back.

use std::collections::{HashMap, HashSet};

use musubi_model::remote::RemoteRef;
use musubi_model::store::{CollectionState, ItemState, PageWrite, Pos};
use musubi_model::{
    CollectionId, RemoteKey, Seq, Storage, StoreError, TenantId, TenantStore, Validator,
};

use crate::jobs::Cx;
use crate::{Engine, EngineError, blocking, ingest, project};

/// The items of a collection the delivery worker recorded a state of since
/// its first unfinished read began: what that read lists of them may be older.
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    pub keys: HashSet<RemoteKey>,
    /// The read began before this process: what was recorded since is unknown.
    pub resumed: bool,
}

impl Recorded {
    /// Whether anything may have been recorded since the read began.
    pub(crate) fn any(&self) -> bool {
        self.resumed || !self.keys.is_empty()
    }
}

/// A recorded state: its validator, and whether the item is tombstoned.
type State = (Validator, bool);

fn state(s: &ItemState) -> State {
    (s.validator.clone(), s.tombstone)
}

/// What the objects of a page are known to be newer than.
#[derive(Debug, Default)]
pub(crate) struct AsOf {
    /// The states stored when these objects were asked for.
    over: HashMap<RemoteKey, State>,
    /// The other objects come from the listing of the collection's running
    /// read ([`Recorded`]); without, nothing was stored of them.
    listed: bool,
}

impl AsOf {
    /// A page of the collection's running read.
    pub(crate) fn listing() -> Self {
        AsOf {
            over: HashMap::new(),
            listed: true,
        }
    }

    /// Objects asked for when `known` was stored of them.
    pub(crate) fn answer(known: impl IntoIterator<Item = (RemoteKey, State)>) -> Self {
        AsOf {
            over: known.into_iter().collect(),
            listed: false,
        }
    }

    /// As [`AsOf::answer`], from the states a read of the store gave.
    pub(crate) fn known(known: &[ItemState]) -> Self {
        Self::answer(known.iter().map(|s| (s.key.clone(), state(s))))
    }
}

impl<S: Storage + 'static> Engine<S> {
    /// Names the items `keys` of `col` whose provider state the delivery
    /// worker is about to record. A read that began before then reads those
    /// of them it lists again, and a full read verifies what it did not see
    /// ([`Engine::finish`]).
    pub(crate) fn recording(&self, col: CollectionId, keys: impl IntoIterator<Item = RemoteKey>) {
        self.with_col(col, |rt| {
            if let Some(r) = &mut rt.recorded {
                r.keys.extend(keys);
            }
        });
    }

    /// The stored states of the objects of `w` that may be newer than the
    /// page's, which then must not be written; with a removal among them,
    /// those of every removal, as one may follow from another (the
    /// exceptions of a removed series).
    pub(crate) fn raced<T: TenantStore>(
        &self,
        s: &T,
        w: &PageWrite,
        asof: &AsOf,
    ) -> Result<Vec<ItemState>, StoreError> {
        let page: HashMap<&RemoteKey, Option<&Validator>> = w
            .removals
            .iter()
            .map(|k| (k, None))
            .chain(w.upserts.iter().map(|u| (&u.key, Some(&u.validator))))
            .collect();
        let keys: Vec<RemoteKey> = page.keys().map(|k| (*k).clone()).collect();
        let states = s.items_by_remote(w.collection, &keys)?;
        let raced: HashSet<RemoteKey> = self.with_col(w.collection, |rt| {
            let newer = |st: &&ItemState| {
                let same = match page[&st.key] {
                    Some(v) => !st.tombstone && *v == st.validator,
                    None => st.tombstone,
                };
                !same
                    && match (asof.over.get(&st.key), &rt.recorded) {
                        (Some(o), _) => *o != state(st),
                        (None, Some(r)) if asof.listed => r.resumed || r.keys.contains(&st.key),
                        (None, _) => !asof.listed,
                    }
            };
            states
                .iter()
                .filter(newer)
                .map(|st| st.key.clone())
                .collect()
        });
        let all = w.removals.iter().any(|k| raced.contains(k));
        Ok(states
            .into_iter()
            .filter(|st| raced.contains(&st.key) || (all && page[&st.key].is_none()))
            .collect())
    }

    /// Writes an incoming page, merged with the mutations still on their way
    /// ([`project::rebase_page`]); an object that may be older than what is
    /// stored (`asof`) is read again first. Returns the mutations it left
    /// stale.
    pub(crate) async fn commit_page(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        mut w: PageWrite,
        mut asof: AsOf,
    ) -> Result<(Seq, Vec<Pos>), EngineError> {
        let (codecs, index) = (cx.codecs, self.index());
        loop {
            if !asof.listed {
                let keys = w.upserts.iter().map(|u| &u.key).chain(&w.removals);
                self.recording(col.id, keys.cloned());
            }
            let (e, now) = (self.clone(), self.now());
            let (ov, flight) = (self.inner.overlays.of(tenant), self.in_flight(tenant));
            let (page, over, raced) = self
                .write(tenant, move |s| {
                    let raced = e.raced(s, &w, &asof)?;
                    if !raced.is_empty() {
                        return Ok((Err(w), asof, raced));
                    }
                    let done = project::commit_page(s, &mut w, &codecs, &ov, &flight, now, index)?;
                    Ok((Ok(done), asof, raced))
                })
                .await?;
            (w, asof) = match page {
                Ok(done) => return Ok(done),
                Err(w) => (w, over),
            };
            tracing::debug!(collection = %col.id, items = raced.len(), "recorded since they were listed; read again");
            asof.over
                .extend(raced.iter().map(|s| (s.key.clone(), state(s))));
            let keys: HashSet<RemoteKey> = raced.iter().map(|s| s.key.clone()).collect();
            let refs = keys.iter().map(|key| RemoteRef {
                collection: col.remote.remote.clone(),
                key: key.clone(),
            });
            let found = self.fetch(cx, refs.collect()).await?;
            let there: HashSet<RemoteKey> = found.iter().map(|o| o.key.clone()).collect();
            let (upserts, unchanged) =
                blocking(move || Ok(ingest::prepare(found, raced, &codecs, index))).await?;
            // A listed object that is gone now stays out, as one a listing's
            // stub named: absence or the next delta removes it.
            w.upserts.retain(|u| !keys.contains(&u.key));
            w.removals.retain(|k| !there.contains(k));
            w.upserts.extend(upserts);
            w.unchanged.extend(unchanged);
        }
    }
}
