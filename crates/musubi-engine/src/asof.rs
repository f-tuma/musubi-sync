//! Which provider state of an item is the current one.
//!
//! A sync and the delivery worker of a collection run at the same time, and
//! a listing may lag behind the provider's own answers (Google People
//! documents minutes), so what an answer shows can be older than what is
//! stored. Validators have no order. One rule decides, in the transaction
//! that writes the answer ([`judge`]):
//!
//! - A state that came from a direct answer (to a write, or to a read of the
//!   item alone) has [`Versions`]: what it replaced, and whether the provider
//!   has shown it since. A listing never overrules it.
//! - An answer that shows the stored version confirms it.
//! - One that shows a version known to be replaced, before anything confirmed
//!   the stored one, is stale: it changes nothing and leaves the item to be
//!   read directly later.
//! - Anything else is a change of someone else. If a listing shows it, the
//!   item is read directly first; the direct answer decides. Not so for an
//!   occurrence deleted here that a listing shows cancelled: that is what the
//!   deletion made of it.
//! - A listing that began [`LAG_WITHIN`] after the direct answer, with the
//!   stored version confirmed, is taken as it is, unless it shows a version
//!   known to be replaced: that is still read directly, however late, since
//!   no provider rules out that a listing goes back. One that goes on where
//!   another stopped may be as old as that one, so it never counts as late.
//! - At most [`Versions::PAST`] replaced versions are kept. A listing may show
//!   one dropped at that bound too, so from then on every version of the item
//!   that a listing changes is read directly, late or not.
//!
//! Nothing stays ignored: a written version is read directly if no answer
//! confirms it within [`CONFIRM_WITHIN`], and after [`CHECKS`] direct reads
//! in a row, further apart each time, that show a replaced version, that
//! version is the current one.
//!
//! A write that was sent and has no answer yet has no version to compare; a
//! page that shows it is recognised by its content ([`project::rebase_page`]).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::control::Lane;
use musubi_model::provider::Pass;
use musubi_model::remote::RemoteRef;
use musubi_model::store::{CollectionState, ItemState, ItemWrite, PageWrite, Pos, Versions};
use musubi_model::{
    CollectionId, ReadId, RemoteKey, Seq, Storage, StoreError, SyncError, TenantId, TenantStore,
    Validator,
};

use crate::jobs::{Cx, sync_job};
use crate::{Engine, EngineError, MutationError, after, blocking, exceptions, ingest, project};

/// How long a written version waits for an answer that confirms it before the
/// item is read directly. The next delta lists what we wrote, so this read
/// is needed only where it did not.
const CONFIRM_WITHIN: Duration = Duration::from_secs(10 * 60);

/// The first direct read after a stale answer; each further one waits twice
/// as long as the one before.
const CHECK_AFTER: Duration = Duration::from_secs(60);

/// Direct reads in a row that must show a replaced version to restore it.
const CHECKS: u32 = 4;

/// The longest a listing lags behind a direct answer (Google People documents
/// "several minutes").
const LAG_WITHIN: Duration = Duration::from_secs(60 * 60);

/// How long an item the provider refuses to give waits for its next direct
/// read.
pub(crate) const REFUSED_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// How often one page reads an item directly that keeps moving meanwhile.
const ASKS: u32 = 5;

/// What the objects of a page are answers to.
#[derive(Debug, Default)]
pub(crate) struct AsOf {
    /// The versions stored when the items were asked for.
    over: HashMap<RemoteKey, Validator>,
    /// Those of `over` that nothing has confirmed yet, or that wait for a
    /// direct read.
    open: HashSet<RemoteKey>,
    /// A page of a listing; `direct` names the objects of it read one by one.
    listed: bool,
    /// When that listing began, if known.
    began: Option<Timestamp>,
    direct: HashSet<RemoteKey>,
    /// The items the listing says were deleted: the provider had them.
    removed: HashSet<RemoteKey>,
    /// An item the provider withholds stays as it is stored (`crate::withheld`);
    /// else that is an error of the page.
    keeps: bool,
    /// The answer to our write: [`written`]'s `replaced` and `was`.
    wrote: Option<(Option<Validator>, Validator)>,
}

impl AsOf {
    /// A page of a listing that began at `began` (`None`: unknown), compared
    /// with `known`; the objects `direct` were then read one by one.
    pub(crate) fn listing(
        began: Option<Timestamp>,
        known: &[ItemState],
        direct: impl IntoIterator<Item = RemoteKey>,
        removed: &[RemoteKey],
    ) -> Self {
        AsOf {
            keeps: true,
            listed: true,
            began,
            direct: direct.into_iter().collect(),
            removed: removed.iter().cloned().collect(),
            ..Self::known(known)
        }
    }

    /// Items read directly while `known` was stored of them.
    pub(crate) fn known(known: &[ItemState]) -> Self {
        let mut asof = AsOf::default();
        asof.ask(known);
        asof
    }

    /// An item read directly while `version` was stored of it.
    pub(crate) fn over(key: RemoteKey, version: Validator) -> Self {
        AsOf {
            open: HashSet::from([key.clone()]),
            over: HashMap::from([(key, version)]),
            ..AsOf::default()
        }
    }

    /// The answer to our write; `replaced` and `was` as in [`written`].
    pub(crate) fn wrote(replaced: Option<Validator>, was: Validator) -> Self {
        AsOf {
            wrote: Some((replaced, was)),
            ..AsOf::default()
        }
    }

    /// Whether this is a listing to take as it is where it shows `shown`: too
    /// late to lag behind the answer `v` is of, and at no replaced version.
    fn follows(&self, v: &Versions, shown: &Validator) -> bool {
        let late = |at| self.began.is_some_and(|b| b >= after(at, LAG_WITHIN));
        v.confirmed && v.at.is_none_or(late) && !v.dropped && !v.past.contains(shown)
    }

    /// `known` are read directly from now on.
    fn ask(&mut self, known: &[ItemState]) {
        for s in known {
            self.over.insert(s.key.clone(), s.version());
            let open = |v: &Versions| !v.confirmed || v.check_at.is_some();
            match s.versions.as_ref().is_some_and(open) {
                true => self.open.insert(s.key.clone()),
                false => self.open.remove(&s.key),
            };
            self.direct.insert(s.key.clone());
        }
    }
}

/// The versions of an item once `new`, the answer to our write, is stored over
/// `st`. `was` was stored when we asked for the answer; `replaced` is what the
/// write was sent over, if that was earlier. Another version stored since we
/// read `was` may be older or newer than our write: a direct read, due at
/// once, tells.
pub(crate) fn written(
    st: Option<&ItemState>,
    replaced: Option<Validator>,
    was: &Validator,
    new: &Validator,
    now: Timestamp,
) -> Versions {
    let prev = st.and_then(|s| s.versions.clone());
    let stored = st.map(ItemState::version);
    let shown = stored.as_ref() == Some(new);
    let known = shown && prev.is_some();
    let mut v = prev.unwrap_or_default();
    for old in replaced.into_iter().chain([was.clone()]) {
        v.replace(old, new);
    }
    v.at = Some(now);
    if known {
        return v;
    }
    let other = stored.filter(|s| s != was && !shown);
    if let Some(o) = &other {
        v.past.retain(|p| p != o);
    }
    v.confirmed = shown;
    v.checks = 0;
    v.check_at = match (shown, other) {
        (true, _) => None,
        (false, Some(_)) => Some(now),
        (false, None) => Some(after(now, CONFIRM_WITHIN)),
    };
    v
}

/// What an answer that shows a version of an item does.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// It is written, with these versions if any.
    Take(Option<Versions>),
    /// It is stale and changes nothing but these.
    Keep(Versions),
    /// The item is read directly first.
    Ask,
}

/// The rule of this module for one item, stored as `st`; `cancelled`: what is
/// shown of it is a cancelled occurrence.
fn verdict(
    st: &ItemState,
    shown: &Validator,
    cancelled: bool,
    asof: &AsOf,
    now: Timestamp,
) -> Verdict {
    let stored = st.version();
    if let Some((replaced, was)) = &asof.wrote {
        let v = written(Some(st), replaced.clone(), was, shown, now);
        return Verdict::Take(Some(v));
    }
    let marks = st.versions.as_ref();
    if stored == *shown {
        return Verdict::Take(marks.cloned().map(|v| Versions {
            confirmed: true,
            checks: 0,
            check_at: None,
            ..v
        }));
    }
    let direct = !asof.listed || asof.direct.contains(&st.key);
    if direct && asof.over.get(&st.key) != Some(&stored) {
        // Recorded after the item was asked for.
        return Verdict::Ask;
    }
    let marks = match marks {
        // Listings follow one another.
        None if asof.listed => return Verdict::Take(None),
        m => m.cloned().unwrap_or_default(),
    };
    if !direct && asof.follows(&marks, shown) {
        let mut v = marks;
        // What listings alone gave is not kept: they follow one another, and
        // it would fill `past`.
        if v.at.take().is_some() {
            v.replace(stored, shown);
        }
        return Verdict::Take(Some(v));
    }
    // The provider lists as deleted only what it had: that is no answer from
    // before our create.
    let deleted = shown.0.is_empty() && asof.removed.contains(&st.key);
    if !marks.confirmed && marks.past.contains(shown) && !deleted {
        let mut v = marks.clone();
        // Only a direct read that was due counts, and only it moves the next one.
        let counts = direct && v.check_at.is_none_or(|at| at <= now);
        if counts {
            v.checks += 1;
        }
        let next = after(now, CHECK_AFTER * 2u32.pow(v.checks.min(CHECKS)));
        v.check_at = match v.check_at {
            Some(at) if !counts => Some(at.min(next)),
            _ => Some(next),
        };
        if v.checks < CHECKS {
            return Verdict::Keep(v);
        }
    }
    let deleted_here = st.tombstone && !marks.confirmed;
    if !direct && !(deleted_here && cancelled) {
        return Verdict::Ask;
    }
    let mut v = marks;
    v.replace(stored, shown);
    v.at = Some(now);
    v.confirmed = true;
    v.checks = 0;
    v.check_at = None;
    Verdict::Take(Some(v))
}

/// Applies the rule of this module to the page `w` inside its transaction:
/// what is stale leaves the page, and the new [`Versions`] join it. Returns
/// the items to read directly first; the page is then left as it was.
pub(crate) fn judge<T: TenantStore>(
    s: &T,
    w: &mut PageWrite,
    asof: &AsOf,
    now: Timestamp,
) -> Result<Vec<ItemState>, StoreError> {
    let absent = Validator(String::new());
    let mut shown: HashMap<RemoteKey, Validator> = HashMap::new();
    for k in w.unchanged.iter().filter(|k| asof.open.contains(k)) {
        shown.insert(k.clone(), asof.over[k].clone());
    }
    shown.extend(w.removals.iter().map(|k| (k.clone(), absent.clone())));
    let new = w.upserts.iter();
    shown.extend(new.map(|u| (u.key.clone(), u.validator.clone())));
    let keys: Vec<RemoteKey> = shown.keys().cloned().collect();
    let states = s.items_by_remote(w.collection, &keys)?;
    let gone: HashSet<&RemoteKey> = states
        .iter()
        .filter_map(|st| st.tombstone.then_some(&st.key))
        .collect();
    let cancelled: HashSet<&RemoteKey> = w
        .upserts
        .iter()
        .filter(|u| gone.contains(&u.key) && ingest::is_cancelled(u))
        .map(|u| &u.key)
        .collect();

    let mut verdicts: HashMap<&RemoteKey, Verdict> = states
        .iter()
        .map(|st| {
            let v = verdict(st, &shown[&st.key], cancelled.contains(&st.key), asof, now);
            (&st.key, v)
        })
        .collect();
    let asked: HashSet<&RemoteKey> = verdicts
        .iter()
        .filter_map(|(k, v)| (*v == Verdict::Ask).then_some(*k))
        .collect();
    if !asked.is_empty() {
        // One removal of a listing may follow from another (the exceptions
        // of a series).
        let series = asof.listed && w.removals.iter().any(|k| asked.contains(k));
        let ask = |st: &&ItemState| {
            asked.contains(&st.key) || (series && !st.tombstone && w.removals.contains(&st.key))
        };
        return Ok(states.iter().filter(ask).cloned().collect());
    }

    let before: HashMap<&RemoteKey, &Option<Versions>> =
        states.iter().map(|st| (&st.key, &st.versions)).collect();
    let mut kept: HashSet<RemoteKey> = HashSet::new();
    for (key, shown) in &shown {
        let v = match verdicts.remove(key) {
            Some(Verdict::Take(v)) => v,
            Some(Verdict::Keep(v)) => {
                kept.insert(key.clone());
                Some(v)
            }
            Some(Verdict::Ask) => None,
            // No item yet. A direct answer about one is newer than a listing
            // without it.
            None if !asof.listed && !shown.0.is_empty() => {
                let was = asof.wrote.as_ref();
                Some(match was {
                    Some((replaced, was)) => written(None, replaced.clone(), was, shown, now),
                    None => Versions {
                        past: vec![absent.clone()],
                        at: Some(now),
                        confirmed: true,
                        ..Versions::default()
                    },
                })
            }
            None => None,
        };
        if let Some(v) = v.filter(|v| before.get(key).and_then(|b| b.as_ref()) != Some(v)) {
            w.versions.push((key.clone(), v));
        }
    }
    w.upserts.retain(|u| !kept.contains(&u.key));
    w.removals.retain(|k| !kept.contains(k));
    w.unchanged.retain(|k| !kept.contains(k));
    w.unchanged.extend(kept);
    Ok(Vec::new())
}

/// What an incoming page waits for before it is written.
enum Left {
    /// Direct reads of these items ([`judge`]).
    Ask(Vec<ItemState>),
    /// The projection through this position ([`exceptions::behind`]).
    Behind(Pos),
}

impl<S: Storage + 'static> Engine<S> {
    /// Writes an incoming page, judged by the rule of this module and merged
    /// with the mutations still on their way ([`project::rebase_page`]).
    /// Returns the mutations it left stale.
    pub(crate) async fn commit_page(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        w: PageWrite,
        asof: AsOf,
    ) -> Result<(Seq, Vec<Pos>), EngineError> {
        let done = self.try_commit_page(tenant, cx, col, w, asof).await?;
        done.ok_or_else(|| {
            let e = "a series kept changing while its occurrences came in".into();
            SyncError::Transient(e).into()
        })
    }

    /// [`Engine::commit_page`]; `None` while a mutation of a series that
    /// gives occurrences to the page ([`project::commit_page`]) is not
    /// projected. An occurrence the page did not take over by then is in the
    /// series alone.
    pub(crate) async fn try_commit_page(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        mut w: PageWrite,
        mut asof: AsOf,
    ) -> Result<Option<(Seq, Vec<Pos>)>, EngineError> {
        let mut behind = false;
        let (codecs, index) = (cx.codecs, self.index());
        for _ in 0..=ASKS {
            let now = self.now();
            let (ov, flight) = (self.inner.overlays.of(tenant), self.in_flight(tenant));
            let given = self.given(&w);
            let refused = self.refused(col.account);
            let (page, over, left) = self
                .write(tenant, move |s| {
                    let rows = exceptions::rows(s, w.collection, &codecs)?;
                    let due = exceptions::due(s, &w, &codecs, &rows)?;
                    if let Some(pos) = exceptions::behind(&ov, &due) {
                        return Ok((Err(w), asof, Left::Behind(pos)));
                    }
                    // `judge` and the write change the page.
                    let whole = (!due.is_empty()).then(|| w.clone());
                    let ask = judge(s, &mut w, &asof, now)?;
                    if !ask.is_empty() {
                        return Ok((Err(w), asof, Left::Ask(ask)));
                    }
                    // The end of a delta clears the error in this same write.
                    if refused() {
                        w.synced_at = None;
                    }
                    let check = next_check(&w);
                    let done =
                        project::commit_page(s, tenant, &mut w, &codecs, &ov, &flight, now, index)?;
                    Ok(match done {
                        Ok(done) => (Ok((done, check)), asof, Left::Ask(Vec::new())),
                        Err(pos) => (Err(whole.unwrap_or(w)), asof, Left::Behind(pos)),
                    })
                })
                .await?;
            if page.is_ok() {
                self.with_col(col.id, |rt| rt.withheld.given(&given));
            }
            (w, asof) = match page {
                Ok((done, None)) => return Ok(Some(done)),
                Ok((done, Some(at))) => {
                    self.check_at(tenant, cx, col.id, at).await?;
                    return Ok(Some(done));
                }
                Err(w) => (w, over),
            };
            let ask = match left {
                Left::Ask(ask) => ask,
                Left::Behind(pos) => {
                    behind = true;
                    match self.wait_projected(tenant, pos).await {
                        Ok(()) => continue,
                        Err(EngineError::Mutation(MutationError::ProjectionLagging { .. })) => {
                            return Ok(None);
                        }
                        Err(e) => return Err(e),
                    }
                }
            };
            tracing::debug!(collection = %col.id, items = ask.len(), "changed beside a direct answer; read directly");
            asof.ask(&ask);
            let keys: HashSet<RemoteKey> = ask.iter().map(|s| s.key.clone()).collect();
            let want = refs(col, keys.iter().cloned());
            let (found, refused) = match asof.keeps {
                true => self.fetch_each(cx, col, want).await?,
                false => (self.fetch(cx, want).await?, Vec::new()),
            };
            let mut gone = keys.clone();
            for k in found.iter().map(|o| &o.key).chain(&refused) {
                gone.remove(k);
            }
            self.keep(tenant, col, refused, w.read).await?;
            let (upserts, unchanged) =
                blocking(move || Ok(ingest::prepare(found, ask, &codecs, index))).await?;
            w.upserts.retain(|u| !keys.contains(&u.key));
            w.unchanged.retain(|k| !keys.contains(k));
            w.removals.retain(|k| !keys.contains(k));
            w.upserts.extend(upserts);
            w.unchanged.extend(unchanged);
            w.removals.extend(gone);
        }
        if behind {
            return Ok(None);
        }
        let e = "an item kept changing while it was read".into();
        Err(SyncError::Transient(e).into())
    }

    /// Has the sync of `col` run by `at`, when a check of it is due.
    pub(crate) async fn check_at(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: CollectionId,
        at: Timestamp,
    ) -> Result<(), EngineError> {
        self.enqueue(sync_job(tenant, cx.account, col, Lane::Sync, at))
            .await
    }

    /// Leaves the items `keys` of `col`, which the provider refuses to give, as
    /// they are stored: the full read `read` or the running one has seen them,
    /// and an open check of them is put off ([`REFUSED_AGAIN`]).
    pub(crate) async fn keep(
        &self,
        tenant: TenantId,
        col: &CollectionState,
        keys: Vec<RemoteKey>,
        read: Option<ReadId>,
    ) -> Result<(), EngineError> {
        if keys.is_empty() {
            return Ok(());
        }
        let (id, again) = (col.id, after(self.now(), REFUSED_AGAIN));
        self.write(tenant, move |s| {
            let states = s.items_by_remote(id, &keys)?;
            let mut w = page(id, Vec::new(), keys, Vec::new());
            if read.is_some() {
                (w.pass, w.read) = (Pass::Full, read);
            }
            for (key, versions) in states.into_iter().map(|i| (i.key, i.versions)) {
                if let Some(v) = versions.filter(|v| v.check_at.is_some()) {
                    let check_at = Some(again);
                    w.versions.push((key, Versions { check_at, ..v }));
                }
            }
            s.apply_page(&w)
        })
        .await?;
        Ok(())
    }

    /// Reads the items `known` of `col`, and `new` ones not stored, directly
    /// and writes what they are now, as part of the full read `read` if any.
    /// One the provider withholds stays ([`Engine::keep`]).
    pub(crate) async fn verify(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        mut known: Vec<ItemState>,
        new: Vec<RemoteKey>,
        read: Option<ReadId>,
    ) -> Result<(), EngineError> {
        let keys = known.iter().map(|s| &s.key).chain(&new).cloned();
        let (found, refused) = self.fetch_each(cx, col, refs(col, keys)).await?;
        known.retain(|s| !refused.contains(&s.key));
        self.keep(tenant, col, refused.clone(), read).await?;
        if known.is_empty() && new.is_empty() {
            return Ok(());
        }
        let there: HashSet<&RemoteKey> = found.iter().map(|o| &o.key).collect();
        let gone = known.iter().filter(|s| !there.contains(&s.key));
        let live = gone.clone().any(|s| !s.tombstone);
        let mut removals: Vec<RemoteKey> = gone.map(|s| s.key.clone()).collect();
        let none = |k: &&RemoteKey| !there.contains(*k) && !refused.contains(k);
        removals.extend(new.iter().filter(none).cloned());
        if live {
            // The exceptions of a series go with it, each read directly.
            let (id, masters) = (col.id, removals.clone());
            let more = self
                .read(tenant, move |s| s.exceptions_of(id, &masters))
                .await?;
            let asked: HashSet<&RemoteKey> = known.iter().map(|s| &s.key).collect();
            let more = more.into_iter().map(|(key, _)| key);
            removals.extend(more.filter(|k| !asked.contains(k) && !refused.contains(k)));
        }
        let asof = AsOf {
            keeps: true,
            ..AsOf::known(&known)
        };
        let (codecs, index) = (cx.codecs, self.index());
        let (upserts, unchanged) =
            blocking(move || Ok(ingest::prepare(found, known, &codecs, index))).await?;
        let changed = live || !upserts.is_empty();
        self.with_col(col.id, |rt| rt.changed |= changed);
        let mut w = page(col.id, upserts, unchanged, removals);
        if read.is_some() {
            (w.pass, w.read) = (Pass::Full, read);
        }
        self.commit_page(tenant, cx, col, w, asof).await?;
        Ok(())
    }

    /// Reads the items of `col` directly whose check is due
    /// ([`Versions::check_at`]). Each leaves with no check or a later one.
    pub(crate) async fn run_checks(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let (id, batch) = (col.id, self.inner.config.guard_batch.max(1));
        let now = self.now();
        loop {
            let due = self
                .read(tenant, move |s| {
                    let keys = s.checks_due(id, now, batch)?;
                    s.items_by_remote(id, &keys)
                })
                .await?;
            let more = due.len() >= batch as usize;
            self.verify(tenant, cx, col, due, Vec::new(), None).await?;
            if !more {
                return Ok(());
            }
        }
    }
}

/// The first check the versions of `w` ask for.
pub(crate) fn next_check(w: &PageWrite) -> Option<Timestamp> {
    w.versions.iter().filter_map(|(_, v)| v.check_at).min()
}

/// A page of answers outside a listing.
pub(crate) fn page(
    collection: CollectionId,
    upserts: Vec<ItemWrite>,
    unchanged: Vec<RemoteKey>,
    removals: Vec<RemoteKey>,
) -> PageWrite {
    PageWrite {
        collection,
        pass: Pass::Delta,
        read: None,
        last: false,
        cursor: None,
        synced_at: None,
        upserts,
        unchanged,
        removals,
        conflicts: Vec::new(),
        merged: Vec::new(),
        versions: Vec::new(),
        exceptions: Vec::new(),
    }
}

/// The items `keys` of `col` at the provider.
pub(crate) fn refs(
    col: &CollectionState,
    keys: impl IntoIterator<Item = RemoteKey>,
) -> Vec<RemoteRef> {
    keys.into_iter()
        .map(|key| RemoteRef {
            collection: col.remote.remote.clone(),
            key,
        })
        .collect()
}
