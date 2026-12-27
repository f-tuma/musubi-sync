//! The changed occurrences of a series on their way to a provider that keeps
//! each as an object of its own (docs/plan/s3b.md): what a write of the series
//! makes of them is recorded before it goes out ([`PendingException`]), so
//! any page that shows such an object, from a listing or from a direct read,
//! takes the occurrence over from the series in one transaction
//! (`project::commit_page`). An occurrence is never in both.

use std::collections::{BTreeMap, HashSet};

use jiff::Timestamp;
use musubi_model::event::PatchObject;
use musubi_model::store::{
    CanonicalJson, ConflictRow, ExceptionState, ExceptionWrite, Include, Mutation, PageWrite,
    PendingException, PlacementView, Pos,
};
use musubi_model::write::WriteRequest;
use musubi_model::{CollectionId, EntityId, PlacementId, Raw, RemoteKey, StoreError, TenantStore};
use serde_json::Value;

use crate::series::OVERRIDES;
use crate::{Codecs, asof, merge, overlay};

/// How a provider keeps the changed occurrences of a series apart
/// ([`Codecs::exceptions`]).
#[derive(Clone, Copy)]
pub struct Exceptions {
    /// The occurrences an update of a series makes objects of their own.
    pub of: fn(&WriteRequest) -> Vec<Exception>,
    /// Whether an object of the provider holds [`Exception::wanted`].
    pub holds: fn(&Raw, &CanonicalJson) -> bool,
}

/// An occurrence an update of a series makes an object of its own.
#[derive(Debug, Clone)]
pub struct Exception {
    /// The provider's key of the object.
    pub key: RemoteKey,
    /// The `recurrenceOverrides` member it takes over from the series.
    pub occurrence: String,
    /// The whole content the provider is to hold there, in the form
    /// [`Exceptions::holds`] compares.
    pub wanted: CanonicalJson,
}

/// The rows to write before a write of `entity` to `placement` that carries
/// its mutations through `mutation` and makes `list` of its occurrences goes
/// out over the stored `rows`. A row the provider confirmed with the same
/// content stays; one of an earlier write that did not go through, and whose
/// occurrence this one does not carry, goes.
pub(crate) fn sending(
    rows: &[PendingException],
    placement: PlacementId,
    entity: EntityId,
    mutation: Pos,
    list: Vec<Exception>,
) -> Vec<ExceptionWrite> {
    let mine = || rows.iter().filter(|x| x.placement == placement);
    let gone = mine()
        .filter(|x| x.state == ExceptionState::Sent)
        .filter(|x| !list.iter().any(|e| e.occurrence == x.occurrence))
        .map(remove)
        .collect::<Vec<_>>();
    let confirmed = |e: &Exception| {
        mine().any(|x| {
            x.state == ExceptionState::Written
                && (&x.occurrence, &x.key) == (&e.occurrence, &e.key)
                && x.wanted.get() == e.wanted.get()
        })
    };
    let new = list.iter().filter(|e| !confirmed(e)).map(|e| {
        let state = ExceptionState::Sent;
        ExceptionWrite::Put(row(placement, entity, mutation, e, state))
    });
    gone.into_iter().chain(new).collect()
}

/// The rows to write once the provider confirmed the write that made `list`
/// ([`sending`]): all [`ExceptionState::Written`], but one a page took over
/// in the meantime.
pub(crate) fn written(
    rows: &[PendingException],
    placement: PlacementId,
    entity: EntityId,
    mutation: Pos,
    list: &[Exception],
) -> Vec<PendingException> {
    let handed = |e: &Exception| {
        let of = |x: &&PendingException| x.placement == placement && away(x);
        rows.iter().filter(of).any(|x| x.occurrence == e.occurrence)
    };
    let left = list.iter().filter(|e| !handed(e));
    left.map(|e| row(placement, entity, mutation, e, ExceptionState::Written))
        .collect()
}

fn row(
    placement: PlacementId,
    entity: EntityId,
    mutation: Pos,
    e: &Exception,
    state: ExceptionState,
) -> PendingException {
    PendingException {
        placement,
        entity,
        mutation,
        occurrence: e.occurrence.clone(),
        key: e.key.clone(),
        wanted: e.wanted.clone(),
        state,
    }
}

/// Whether the provider may have an object of `x` that is not in `next`, the
/// exceptions of the write to go out, with the same content.
pub(crate) fn open(x: &PendingException, next: &[Exception]) -> bool {
    let same = |e: &Exception| {
        (&e.occurrence, &e.key) == (&x.occurrence, &x.key) && e.wanted.get() == x.wanted.get()
    };
    !away(x) && !next.iter().any(same)
}

/// Whether the occurrence left the series.
fn away(x: &PendingException) -> bool {
    matches!(x.state, ExceptionState::Handed | ExceptionState::Lost)
}

fn remove(x: &PendingException) -> ExceptionWrite {
    ExceptionWrite::Remove {
        placement: x.placement,
        occurrence: x.occurrence.clone(),
    }
}

/// The rows of `col`, none for a provider that keeps exceptions in the series.
pub(crate) fn rows<T: TenantStore>(
    s: &T,
    col: CollectionId,
    codecs: &Codecs,
) -> Result<Vec<PendingException>, StoreError> {
    match codecs.exceptions {
        Some(_) => s.pending_exceptions(col),
        None => Ok(Vec::new()),
    }
}

/// The occurrences of `rows` the page `w` takes over, by series: it has their
/// object, and the provider confirmed our write of it, the object holds what
/// we sent, or it has someone else's content while a mutation the write
/// carried is still on its way ([`foreign`]).
pub(crate) fn due<T: TenantStore>(
    s: &T,
    w: &PageWrite,
    codecs: &Codecs,
    rows: &[PendingException],
) -> Result<BTreeMap<EntityId, Vec<PendingException>>, StoreError> {
    let mut out: BTreeMap<EntityId, Vec<PendingException>> = BTreeMap::new();
    let Some(ex) = codecs.exceptions.filter(|_| !rows.is_empty()) else {
        return Ok(out);
    };
    let unchanged: HashSet<&RemoteKey> = w.unchanged.iter().collect();
    let keys = rows.iter().map(|x| &x.key);
    let keys: Vec<RemoteKey> = keys.filter(|k| unchanged.contains(k)).cloned().collect();
    let stored = s.items_by_remote(w.collection, &keys)?;
    for x in rows {
        // Without content the occurrence would be nowhere.
        let new = w.upserts.iter().find(|u| u.key == x.key);
        let new = new.filter(|u| u.canonical.is_some());
        let there = match x.state {
            ExceptionState::Sent => match new {
                Some(u) => (ex.holds)(&u.raw, &x.wanted) || carried(x, &s.outstanding(x.entity)?),
                None => false,
            },
            ExceptionState::Written => {
                new.is_some() || stored.iter().any(|i| i.key == x.key && !i.tombstone)
            }
            ExceptionState::Handed | ExceptionState::Lost => false,
        };
        if there {
            out.entry(x.entity).or_default().push(x.clone());
        }
    }
    let ids: Vec<EntityId> = out.keys().copied().collect();
    for id in ids {
        // A deleted series has no occurrence to give.
        let e = s.entity(id, Include::default())?;
        if e.is_none_or(|e| e.tombstone) {
            out.remove(&id);
        }
    }
    Ok(out)
}

/// The rows of `due` ([`due`]) whose object in the page `w` is not what we
/// sent, though the provider never confirmed our write: an edit made there,
/// which stands. Ours of the occurrence is a conflict.
pub(crate) fn foreign(
    due: &[PendingException],
    w: &PageWrite,
    codecs: &Codecs,
) -> Vec<PendingException> {
    let Some(ex) = codecs.exceptions else {
        return Vec::new();
    };
    let theirs = |x: &&PendingException| {
        let new = w.upserts.iter().find(|u| u.key == x.key);
        x.state == ExceptionState::Sent && new.is_some_and(|u| !(ex.holds)(&u.raw, &x.wanted))
    };
    due.iter().filter(theirs).cloned().collect()
}

/// The last mutation of a series in `due` that is accepted but not projected:
/// until it is, it cannot be checked against the hand-over.
pub(crate) fn behind(
    overlay: &overlay::Tenant,
    due: &BTreeMap<EntityId, Vec<PendingException>>,
) -> Option<Pos> {
    let st = overlay.lock();
    due.keys().filter_map(|e| Some(st.last(*e)?.pos)).max()
}

/// Takes the objects of `rows` out of the page `w`, as a page of the same
/// pass of their own.
pub(crate) fn split(w: &mut PageWrite, rows: &[PendingException]) -> PageWrite {
    let keys: HashSet<&RemoteKey> = rows.iter().map(|x| &x.key).collect();
    let upserts = w.upserts.extract_if(.., |u| keys.contains(&u.key));
    let mut out = asof::page(w.collection, upserts.collect(), Vec::new(), Vec::new());
    let unchanged = w.unchanged.extract_if(.., |k| keys.contains(k));
    out.unchanged = unchanged.collect();
    let versions = w.versions.extract_if(.., |(k, _)| keys.contains(k));
    out.versions = versions.collect();
    (out.pass, out.read) = (w.pass, w.read);
    out
}

/// The changes of `rows` once their occurrences left the series with the
/// mutations `outs` of it outstanding: a row stays, [`ExceptionState::Handed`]
/// or, among `foreign`, [`ExceptionState::Lost`], as long as one of them may
/// put the occurrence back ([`strip`]).
pub(crate) fn hand(
    rows: &[PendingException],
    foreign: &[PendingException],
    outs: &[Mutation],
) -> Vec<ExceptionWrite> {
    let lost = |x: &PendingException| foreign.iter().any(|f| f.occurrence == x.occurrence);
    let after = |x: &PendingException| match carried(x, outs) {
        true => ExceptionWrite::Put(PendingException {
            state: match lost(x) {
                true => ExceptionState::Lost,
                false => ExceptionState::Handed,
            },
            ..x.clone()
        }),
        false => remove(x),
    };
    rows.iter().map(after).collect()
}

/// Whether a mutation the write of `x` carried is among `outs`.
fn carried(x: &PendingException, outs: &[Mutation]) -> bool {
    outs.iter().any(|m| m.pos <= x.mutation)
}

/// The removal of the `rows` nothing needs any more: every mutation their
/// write carried has ended, and they do not wait for a page.
pub(crate) fn ended<T: TenantStore>(
    s: &T,
    rows: &[PendingException],
) -> Result<Vec<ExceptionWrite>, StoreError> {
    let mut out = Vec::new();
    for x in rows.iter().filter(|x| x.state != ExceptionState::Written) {
        if !carried(x, &s.outstanding(x.entity)?) {
            out.push(remove(x));
        }
    }
    Ok(out)
}

/// The occurrences `entity` gave away that one of its mutations `outs` would
/// put back.
pub(crate) fn handed<T: TenantStore>(
    s: &T,
    entity: EntityId,
    placements: &[PlacementView],
    outs: &[Mutation],
) -> Result<Vec<PendingException>, StoreError> {
    let mut out = Vec::new();
    if outs.is_empty() {
        return Ok(out);
    }
    for p in placements {
        let rows = s.pending_exceptions(p.collection)?.into_iter();
        out.extend(rows.filter(|x| {
            let of = (x.placement, x.entity) == (p.id, entity);
            of && away(x) && carried(x, outs)
        }));
    }
    Ok(out)
}

/// Whether `patch`, of a mutation of the series, sets the occurrence of `x`.
pub(crate) fn touches(patch: &PatchObject, x: &PendingException) -> bool {
    patch.keys().any(|k| match merge::segments(k).as_slice() {
        [first] => first == OVERRIDES,
        [first, rid, ..] => first == OVERRIDES && *rid == x.occurrence,
        [] => false,
    })
}

/// Whether the series `before` and `after` differ in nothing but the
/// occurrences of `rows`.
pub(crate) fn only(
    before: Option<&CanonicalJson>,
    after: Option<CanonicalJson>,
    rows: &[PendingException],
) -> Result<bool, StoreError> {
    let bare = |mut doc: Option<CanonicalJson>| {
        strip(&mut doc, rows)?;
        let doc = doc.map(|d| serde_json::from_str::<Value>(d.get()));
        doc.transpose().map_err(corrupt)
    };
    Ok(merge::same(&bare(before.cloned())?, &bare(after)?))
}

/// The conflict of the occurrence of `x` in the series `ours` with its object
/// in the page `w`, which settles the deliveries of `mutations`.
pub(crate) fn conflict(
    x: &PendingException,
    ours: Option<&CanonicalJson>,
    w: &PageWrite,
    now: Timestamp,
    mutations: &[Pos],
) -> Result<ConflictRow, StoreError> {
    let value = |d: Option<&CanonicalJson>| {
        let v = d.map(|d| serde_json::from_str::<Value>(d.get()));
        v.transpose().map_err(corrupt)
    };
    let new = w.upserts.iter().find(|u| u.key == x.key);
    let ours = value(ours)?;
    let ours = ours
        .as_ref()
        .and_then(|d| d.get(OVERRIDES)?.get(&x.occurrence));
    let rid = x.occurrence.replace('~', "~0").replace('/', "~1");
    let lost = merge::Lost {
        field: format!("{OVERRIDES}/{rid}"),
        ours: ours.cloned(),
        theirs: value(new.and_then(|u| u.canonical.as_ref()))?,
        base: None,
    };
    Ok(lost.row(x.entity, Some(x.placement), now, mutations))
}

fn corrupt(e: serde_json::Error) -> StoreError {
    StoreError::Corrupt(format!("a series: {e}"))
}

/// The series `doc` without the occurrences of `rows`.
pub(crate) fn strip(
    doc: &mut Option<CanonicalJson>,
    rows: &[PendingException],
) -> Result<(), StoreError> {
    let Some(raw) = doc.as_ref().filter(|_| !rows.is_empty()) else {
        return Ok(());
    };
    let mut v: Value = serde_json::from_str(raw.get()).map_err(corrupt)?;
    let Some(d) = v.as_object_mut() else {
        return Ok(());
    };
    let Some(o) = d.get_mut(OVERRIDES).and_then(Value::as_object_mut) else {
        return Ok(());
    };
    o.retain(|rid, _| !rows.iter().any(|x| x.occurrence == *rid));
    if o.is_empty() {
        d.remove(OVERRIDES);
    }
    *doc = Some(serde_json::value::to_raw_value(&v).map_err(corrupt)?);
    Ok(())
}
