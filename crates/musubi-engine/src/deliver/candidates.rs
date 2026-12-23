//! Which objects may be a create of ours whose answer is lost, where the
//! provider names objects itself and has no marker of ours (Google Tasks).
//!
//! `locate` finds the create by the content sent, so it misses an object
//! changed or deleted since in the provider's own app. When it finds none,
//! the engine reads what changed in the collection since the create was sent
//! ([`Since`]): as long as an object nobody can place is there, the create is
//! not sent again and the application decides (`uncertain`,
//! docs/plan/phase3.md 5.3). The changes are read from the provider, not from
//! the store: a deletion of an object the store never had leaves no trace.
//!
//! An object is no candidate when it is proven not to be the create's:
//!
//! - our store had it, or the provider last changed it, before the create was
//!   sent;
//! - another create of ours made it;
//! - it is what another create of ours sent, whose answer is lost as well.
//!
//! No object is taken for two creates: what they find is recorded one create
//! at a time ([`Engine::locating`]).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use jiff::Timestamp;
use musubi_model::journal::{ChangeOp, ChangeTarget};
use musubi_model::patch;
use musubi_model::provider::{FetchHint, Start};
use musubi_model::remote::Cursor;
use musubi_model::store::{CollectionState, DueDelivery, ItemView, Pos, created_item};
use musubi_model::write::WriteOp;
use musubi_model::{
    AccountId, CollectionRef, EntityId, EntityKind, ItemId, PlacementId, Provider, RemoteKey,
    RemoteObject, Seq, Storage, StoreError, SyncError, TenantId, TenantStore,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use super::{Candidate, Ready, Resume, Seen, Sent, SentWrite, decode, lock, unstamped};
use crate::asof::{AsOf, refs};
use crate::jobs::Cx;
use crate::{Engine, EngineError, merge};

/// How far the provider's clock may be off ours.
const SKEW: Duration = Duration::from_secs(60);

/// The state just before a create was sent. What the provider made of it
/// came later than both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Since {
    /// Head of the store's journal.
    seq: Seq,
    /// Where the collection's last listing that got to its end left off;
    /// `None` if the provider gave no cursor for it.
    cursor: Option<Vec<u8>>,
}

/// A create of ours whose answer is lost.
#[derive(Clone, Copy)]
pub(super) struct Lost<'a> {
    pub tenant: TenantId,
    /// Its provisional item.
    pub item: &'a ItemView,
    pub col: &'a CollectionState,
    pub rows: &'a [DueDelivery],
    pub sent: &'a Sent,
}

/// A create of ours to another placement that may have reached the provider.
pub(super) struct OtherCreate {
    pub collection: CollectionRef,
    /// The reserved key, or the provider's once `answered`.
    pub key: RemoteKey,
    pub target: Option<patch::Map>,
    pub answered: bool,
}

/// A create of `kind` is found by its content alone: the provider names the
/// object, and only a contact carries a marker of ours.
pub(super) fn by_content(provider: &dyn Provider, kind: EntityKind) -> bool {
    kind != EntityKind::Contact && names_objects(provider, kind)
}

/// The provider picks the key of a created object of `kind`.
pub(super) fn names_objects(provider: &dyn Provider, kind: EntityKind) -> bool {
    let d = provider.descriptor();
    let kind = d.kinds.iter().find(|k| k.kind == kind);
    kind.is_none_or(|k| k.client_id.is_none())
}

impl<S: Storage + 'static> Engine<S> {
    fn naming(&self, account: AccountId) -> Arc<RwLock<()>> {
        lock(&self.inner.delivery.naming)
            .entry(account)
            .or_default()
            .clone()
    }

    /// Held from before `Sent` of a create found [`by_content`] is recorded
    /// until its answer is: meanwhile no other create takes the object.
    pub(super) async fn creating(
        &self,
        r: &Ready<'_>,
        op: &WriteOp,
    ) -> Option<OwnedRwLockReadGuard<()>> {
        let named = matches!(op, WriteOp::Create { .. }) && by_content(&*r.provider, r.item.kind);
        match named {
            true => Some(self.naming(r.rec.id).read_owned().await),
            false => None,
        }
    }

    /// Held while a lost create of the account is searched [`by_content`],
    /// until what it found is recorded: every other create has its answer
    /// recorded or lost by then, and none is searched for at the same time.
    pub(super) async fn locating(
        &self,
        provider: &dyn Provider,
        account: AccountId,
        kind: EntityKind,
        op: &WriteOp,
    ) -> Option<OwnedRwLockWriteGuard<()>> {
        match matches!(op, WriteOp::Create { .. }) && by_content(provider, kind) {
            true => Some(self.naming(account).write_owned().await),
            false => None,
        }
    }

    /// The [`Since`] of a create about to be sent; `None` before this process
    /// listed the collection to its end ([`Engine::await_listing`]).
    pub(super) async fn since(&self, r: &Ready<'_>) -> Result<Option<Since>, EngineError> {
        // Not the stored cursor: in the middle of a listing it resumes that
        // one, which leaves out what happens to our object after it began.
        let Some(cursor) = self.with_col(r.col.id, |rt| rt.listed_to.clone()) else {
            return Ok(None);
        };
        Ok(Some(Since {
            seq: self.read(r.tenant, |s| s.head()).await?,
            cursor: cursor.map(|c| c.0),
        }))
    }

    /// `locate` of `sent` (plan 5.3), with one token refresh on
    /// `Unauthorized` like `apply`. A create found [`by_content`] is searched
    /// for among what changed since it was sent before it may go out again.
    pub(super) async fn locate(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        sent: &Sent,
    ) -> Result<Resume, EngineError> {
        let ask = async |cx: &Cx| {
            self.resume(cx, r.writer(), &sent.req, &sent.target, &r.wf)
                .await
        };
        let found = match ask(cx).await {
            Err(SyncError::Unauthorized) if cx.provider.oauth().is_some() => {
                *cx = self.cx(&r.rec, r.rev, true).await?;
                ask(cx).await?
            }
            found => found?,
        };
        if !matches!(sent.req.op, WriteOp::Create { .. }) || !by_content(&*r.provider, r.item.kind)
        {
            return Ok(found);
        }
        let mut keys = match &found {
            Resume::Applied(Some(RemoteObject { key, .. })) | Resume::Changed(key) => {
                vec![key.clone()]
            }
            Resume::Ambiguous(all) => all.iter().map(|c| c.key.clone()).collect(),
            Resume::Send => Vec::new(),
            _ => return Ok(found),
        };
        let lost = Lost {
            tenant: r.tenant,
            item: r.item,
            col: r.col,
            rows: &r.t.rows,
            sent,
        };
        let others = self
            .other_creates(r.tenant, r.p, r.item.kind, &r.col.remote.remote)
            .await?;
        let placed = self.placed(&lost, &others, keys.clone()).await?;
        keys.retain(|k| !placed.contains(k));
        if keys.is_empty() {
            return self.search(r, cx, &lost, &others).await;
        }
        if !matches!(found, Resume::Ambiguous(_)) {
            return Ok(found);
        }
        if keys.len() > 1 {
            return Ok(Resume::Ambiguous(candidates(keys, false)));
        }
        let one = refs(r.col, keys.clone());
        Ok(match self.read_applied(r, cx, one).await?.pop() {
            Some(o) if self.matches(&r.wf, cx, &o, sent.target.as_ref()) => {
                Resume::Applied(Some(o))
            }
            Some(o) => Resume::Changed(o.key),
            None => Resume::Ambiguous(candidates(keys, true)),
        })
    }

    /// Looks for the create among what changed since it was sent: taken if
    /// one object alone has its content, to be sent again only if every
    /// object is proven not to be its own. Those left to the application are
    /// stored first, so it can show them.
    async fn search(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        lost: &Lost<'_>,
        others: &[OtherCreate],
    ) -> Result<Resume, EngineError> {
        let sent = lost.sent;
        let mut found = match self.changed(r, cx, sent).await {
            Err(EngineError::Sync(SyncError::Unauthorized)) if cx.provider.oauth().is_some() => {
                *cx = self.cx(&r.rec, r.rev, true).await?;
                self.changed(r, cx, sent).await?
            }
            found => found?,
        };
        let from = sent
            .req
            .sent_at
            .saturating_sub(SKEW)
            .unwrap_or(Timestamp::MIN);
        found.retain(|_, o| {
            o.as_ref().is_none_or(|o| {
                o.kind == sent.req.kind && self.updated(cx, o).is_none_or(|at| at >= from)
            })
        });
        let keys = found.keys().cloned().collect();
        let placed = self.placed(lost, others, keys).await?;
        found.retain(|k, _| !placed.contains(k));
        let is = |o: &RemoteObject, t: &Option<patch::Map>| self.matches(&r.wf, cx, o, t.as_ref());
        let mut same: Vec<RemoteObject> = found
            .values()
            .flatten()
            .filter(|o| is(o, &sent.target))
            .cloned()
            .collect();
        if same.len() > 1 {
            let keys = same.into_iter().map(|o| o.key).collect();
            return Ok(Resume::Ambiguous(candidates(keys, false)));
        }
        if let Some(o) = same.pop() {
            return Ok(Resume::Applied(Some(o)));
        }
        found.retain(|_, o| {
            let theirs = |o| others.iter().any(|c| !c.answered && is(o, &c.target));
            !o.as_ref().is_some_and(theirs)
        });
        if found.is_empty() {
            return Ok(Resume::Send);
        }
        let (id, keys) = (r.col.id, found.keys().cloned().collect::<Vec<_>>());
        let stored = self
            .read(r.tenant, move |s| s.items_by_remote(id, &keys))
            .await?;
        // The listing may be older than what the collection's sync has taken
        // already, a deletion it kept nothing of included: what is stored is
        // read directly.
        let new: Vec<RemoteKey> = found
            .iter()
            .filter(|(k, o)| o.is_some() && !stored.iter().any(|i| i.key == **k))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &new {
            found.insert(key.clone(), None);
        }
        for o in self.read_applied(r, cx, refs(r.col, new)).await? {
            found.insert(o.key.clone(), Some(o.clone()));
            let asof = AsOf::known(&[]);
            self.incoming(r.tenant, cx, r.col, o, asof).await?;
        }
        let candidate = |(key, o): (RemoteKey, Option<RemoteObject>)| Candidate {
            key,
            deleted: o.is_none(),
        };
        Ok(Resume::Ambiguous(
            found.into_iter().map(candidate).collect(),
        ))
    }

    /// What changed in the collection since `sent`, by key; `None` for an
    /// object that is deleted. Everything the collection holds if the cursor
    /// expired or there is none (the provider gave none, or an older version
    /// recorded `sent`), of which [`Engine::search`] takes what changed since
    /// just before `sent`; that shows no deletion. A Google Tasks cursor of a
    /// finished listing does not expire. The collection's own cursor stays
    /// where it is.
    async fn changed(
        &self,
        r: &Ready<'_>,
        cx: &Cx,
        sent: &Sent,
    ) -> Result<BTreeMap<RemoteKey, Option<RemoteObject>>, EngineError> {
        let cursor = sent.since.as_ref().and_then(|s| s.cursor.clone());
        if let Some(c) = cursor {
            match self.listed(r, cx, Some(Cursor(c))).await {
                Err(EngineError::Sync(SyncError::CursorExpired)) => {}
                listed => return listed,
            }
        }
        self.listed(r, cx, None).await
    }

    async fn listed(
        &self,
        r: &Ready<'_>,
        cx: &Cx,
        cursor: Option<Cursor>,
    ) -> Result<BTreeMap<RemoteKey, Option<RemoteObject>>, EngineError> {
        let mut hint = FetchHint::new(Start::Full);
        hint.page_size = self.inner.config.page_size;
        let mut pages = cx.provider.changes(cx, &r.col.remote.remote, cursor, hint);
        let mut all = BTreeMap::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            let stubs = page.stubs.into_iter().map(|s| s.key);
            let fetched = self.fetch(cx, refs(r.col, stubs)).await?;
            all.extend(page.removals.into_iter().map(|k| (k, None)));
            let live = page.upserts.into_iter().chain(fetched);
            all.extend(live.map(|o| (o.key.clone(), Some(o))));
            if page.last {
                return Ok(all);
            }
        }
        // Part of the changes proves nothing about the rest.
        Err(SyncError::Transient("the changes ended before their last page".into()).into())
    }

    /// When the provider last changed `o`, if its codec tells.
    fn updated(&self, cx: &Cx, o: &RemoteObject) -> Option<Timestamp> {
        let doc: Value = serde_json::from_str(decode(cx, o, self.index())?.get()).ok()?;
        doc[merge::STAMP].as_str()?.parse().ok()
    }

    /// Those of `keys` proven not to be the object of `lost`: another create
    /// of ours made it, or our store had it before `lost` was sent. The
    /// caller holds [`Engine::locating`] and read `others` under it.
    pub(super) async fn placed(
        &self,
        lost: &Lost<'_>,
        others: &[OtherCreate],
        keys: Vec<RemoteKey>,
    ) -> Result<HashSet<RemoteKey>, EngineError> {
        if keys.is_empty() {
            return Ok(HashSet::new());
        }
        let answered = |k: &RemoteKey| others.iter().any(|o| o.answered && o.key == *k);
        let mut placed: HashSet<RemoteKey> = keys.iter().filter(|k| answered(k)).cloned().collect();
        let (tenant, col, ours) = (lost.tenant, lost.col.id, lost.item.id);
        let since = lost.sent.since.as_ref().map(|s| s.seq);
        let first = lost.rows.iter().map(|r| r.mutation).min();
        let stored = self
            .read(tenant, move |s| {
                let mut items = s.items_by_remote(col, &keys)?;
                items.retain(|i| i.item != ours);
                if items.is_empty() {
                    return Ok(Vec::new());
                }
                let later = created_since(s, since)?;
                let (new, mut placed): (Vec<_>, Vec<_>) = items
                    .into_iter()
                    .partition(|i| later.as_ref().is_none_or(|l| l.contains(&i.entity)));
                // The id of an item our create made follows from the create's
                // position. The entity of a create accepted before `lost` is
                // older than `lost`: only without the journal to tell are
                // those positions looked at as well.
                let after = first.filter(|_| later.is_some()).map_or(0, |m| m.0);
                let ids: HashSet<ItemId> = new.iter().map(|i| i.item).collect();
                let made: HashSet<ItemId> = match ids.is_empty() {
                    true => HashSet::new(),
                    false => (after + 1..=s.projection()?.projected.0)
                        .map(|pos| created_item(tenant, Pos(pos), col))
                        .filter(|id| ids.contains(id))
                        .collect(),
                };
                placed.extend(new.into_iter().filter(|i| made.contains(&i.item)));
                Ok(placed)
            })
            .await?;
        placed.extend(stored.into_iter().map(|i| i.key));
        Ok(placed)
    }

    /// The creates of `kind` in `collection` to other placements than `p`
    /// that may have reached the provider and are not recorded yet: what this
    /// process sent and the outbox's `sent` rows. Read before the store: one
    /// recorded meanwhile holds its key there. One that cannot be read is
    /// left out: its delivery fails on it and sends nothing.
    pub(super) async fn other_creates(
        &self,
        tenant: TenantId,
        p: PlacementId,
        kind: EntityKind,
        collection: &CollectionRef,
    ) -> Result<Vec<OtherCreate>, EngineError> {
        // Before `seen`: what is sent meanwhile is there.
        let sent = self.read(tenant, move |s| s.sent_deliveries(kind)).await?;
        let seen = lock(&self.inner.delivery.seen);
        let before = sent
            .iter()
            .filter(|d| d.placement != p && !seen.contains_key(&(tenant, d.mutation, d.placement)))
            .filter_map(|d| serde_json::from_str::<SentWrite>(d.sent.as_deref()?).ok())
            .filter(|w| w.op == "create")
            .map(|w| OtherCreate {
                collection: w.collection,
                key: w.key,
                target: w.target,
                answered: w.validator.is_some(),
            });
        let here = seen.iter().filter_map(|((t, _, q), s)| match s {
            Seen::Sent {
                clean: false,
                write: Some(w),
            } if *t == tenant && *q != p && w.req.kind == kind => match &w.req.op {
                WriteOp::Create {
                    collection,
                    client_key,
                    ..
                } => Some(OtherCreate {
                    collection: collection.clone(),
                    key: client_key.clone(),
                    target: w.target.clone(),
                    answered: w.answered.is_some(),
                }),
                _ => None,
            },
            _ => None,
        });
        Ok(before
            .chain(here)
            .filter(|c| c.collection == *collection)
            .collect())
    }
}

impl OtherCreate {
    /// It sent `content` (a projection without its stamp) and has no answer.
    pub(super) fn lost_with(&self, content: &patch::Map) -> bool {
        !self.answered && self.target.clone().map(unstamped).as_ref() == Some(content)
    }
}

fn candidates(keys: Vec<RemoteKey>, deleted: bool) -> Vec<Candidate> {
    let of = |key| Candidate { key, deleted };
    keys.into_iter().map(of).collect()
}

/// The entities the store created after `since`, by the journal from there
/// on; `None` when it does not reach back that far.
fn created_since<T: TenantStore>(
    s: &T,
    since: Option<Seq>,
) -> Result<Option<HashSet<EntityId>>, StoreError> {
    let Some(mut since) = since else {
        return Ok(None);
    };
    let mut all = HashSet::new();
    loop {
        let page = match s.changes(since, u32::MAX) {
            Err(StoreError::CursorTooOld { .. }) => return Ok(None),
            page => page?,
        };
        all.extend(page.changes.iter().filter_map(|c| match c.target {
            ChangeTarget::Entity(e) if c.op == ChangeOp::Created => Some(e),
            _ => None,
        }));
        since = page.next;
        if !page.more {
            return Ok(Some(all));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musubi_model::remote::{MediaType, Raw};
    use musubi_model::write::WriteRequest;

    /// The outbox keeps where the search starts; a create recorded before
    /// this was kept still reads, and is searched for by a full read.
    #[test]
    fn a_recorded_create_reads_with_and_without_its_since() {
        let list = CollectionRef("list".into());
        let body = Raw {
            media_type: MediaType::Json,
            body: b"{}".to_vec(),
        };
        let op = WriteOp::create(list, RemoteKey("k".into()), body);
        let since = Some(Since {
            seq: Seq(7),
            cursor: Some(vec![1, 2]),
        });
        let sent = Sent {
            req: WriteRequest::new(EntityKind::Task, op, Timestamp::UNIX_EPOCH),
            target: None,
            answered: None,
            since: since.clone(),
        };
        let mut json = serde_json::to_value(SentWrite::of(&sent).unwrap()).unwrap();
        let back: SentWrite = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.since, since);
        json.as_object_mut().unwrap().remove("since").unwrap();
        let old: SentWrite = serde_json::from_value(json).unwrap();
        assert_eq!(old.since, None);
    }
}
