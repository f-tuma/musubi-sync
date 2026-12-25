//! Projection of accepted mutations from `outbox.db` into `main.db`
//! (docs/plan/phase3.md 4.1), run by the tenant writer: as a replay when it
//! opens the tenant, and when the applier committed new mutations.
//!
//! Step 1 recomputes each mutation's deliveries and writes them through the
//! outbox (an existing delivery wins; a `pending` one the recomputation no
//! longer lists is cancelled; one of a mutation that no longer applies is a
//! `conflict`, with its losing values in `conflicts`). Step 2 writes the entities' new state, the
//! journal, the provisional items of creates and the watermark
//! `meta.projected` in one `main.db` transaction. A crash anywhere repeats
//! both steps on the next open; step 1 is idempotent and step 2 skips a batch
//! at or below the watermark.
//!
//! An entity with an edit on its way is never left in an older mapping:
//! [`reapply::bring_up`] re-decodes its item first, so the delivery and an
//! incoming page compare states of one mapping.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use musubi_model::event::PatchObject;
use musubi_model::patch;
use musubi_model::remote::MediaType;
use musubi_model::store::{
    CanonicalJson, CollectionState, ConflictRow, DeliveryWrite, EntityProjection, ExceptionState,
    Include, ItemView, Mutation, MutationOp, Occurrences, PageWrite, PendingException,
    PlacementView, PlacementWrite, Pos, ProjectionWrite, ProvisionalItem, created_item,
    created_placement, reserved_key,
};
use musubi_model::{
    CollectionId, EntityId, EntityKind, MutationError, PlacementId, Raw, RemoteKey, Seq,
    StoreError, TenantId, TenantStore,
};
use serde_json::value::RawValue;

use crate::deliver::flight::InFlight;
use crate::ingest::{self, Index};
use crate::{Codecs, exceptions, merge, overlay, reapply};

/// Mutations read and projected per transaction.
const BATCH: u32 = 256;

/// Projects every mutation above the stored watermark, in batches, and
/// publishes the position it passed. Returns the watermark and the
/// placements of the deliveries it inserted, for the delivery worker.
pub(crate) fn project<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    overlay: &overlay::Tenant,
    index: Index,
    keys: Keys<'_>,
    codecs: reapply::CodecsOf<'_>,
) -> Result<(Pos, Vec<(PlacementId, CollectionId)>), StoreError> {
    // The first projection since the start: what waits from before may be
    // stored in the mapping of an older node.
    if overlay.watch().borrow().is_none() {
        let waiting = reapply::waiting(store)?;
        reapply::bring_up(store, waiting, codecs, overlay, index)?;
    }
    let mut due = Vec::new();
    loop {
        let ps = store.projection()?;
        let muts = store.unprojected(ps.projected, BATCH)?;
        let Some(through) = muts.last().map(|m| m.pos) else {
            // The outbox had every record up to `applied` before this read
            // and holds no mutation above the watermark.
            overlay.projected(ps.projected.max(ps.applied));
            return Ok((ps.projected, due));
        };
        let edited = muts.iter().map(|m| m.entity).collect();
        reapply::bring_up(store, edited, codecs, overlay, index)?;
        let b = fold(store, tenant, &muts, index, keys)?;
        let recomputed: Vec<Pos> = muts.iter().map(|m| m.pos).collect();
        // Step 1 commits before the watermark passes these mutations, durably
        // when it changes a delivery (`Outbox::insert_deliveries`): no crash or
        // power loss keeps `main.db`'s conflict rows without the stale marks.
        store.insert_deliveries(&recomputed, &b.deliveries, &b.stale)?;
        for p in b.due {
            if !due.contains(&p) {
                due.push(p);
            }
        }
        let w = ProjectionWrite {
            through: Some(through),
            entities: b.entities,
            conflicts: b.conflicts,
            placements: Vec::new(),
        };
        let mut st = overlay.lock();
        store.project(&w)?;
        st.drain(through);
        drop(st);
        overlay.projected(through);
    }
}

/// The compensating projection of `entity` (plan K3, after a `Rejected`
/// outcome): its state from the last raw state of its primary item, decoded
/// by `decode`, with its projected mutations still on their way to the
/// provider applied again; those above the watermark the next projection
/// applies, and the overlay applies its own again over the new state. An
/// entity whose item is still provisional (a create the provider never
/// confirmed) starts from nothing, so without such a mutation it is
/// tombstoned. The mutations `refused` ends are not applied and end in the
/// same transaction. Moves no watermark.
pub(crate) fn compensate<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    entity: EntityId,
    refused: Option<PlacementWrite>,
    decode: impl FnOnce(ItemView) -> Option<CanonicalJson>,
    overlay: &overlay::Tenant,
    index: Index,
) -> Result<(), StoreError> {
    let settled = refused.iter().flat_map(|p| &p.settled);
    let settled: Vec<Pos> = settled.map(|s| s.mutation).collect();
    let replay = |m: &Mutation, _: &PatchObject, _: &Fold| {
        Ok(match settled.contains(&m.pos) {
            true => Replay::Skip,
            false => Replay::Apply,
        })
    };
    let finish = |_: &overlay::State, _: &mut Option<CanonicalJson>| Ok(Some(Vec::new()));
    let into = Into::Projection(refused.into_iter().collect());
    recompute(
        store, tenant, entity, decode, overlay, index, replay, finish, into,
    )
    .map(drop)
}

/// The transaction [`recompute`] writes the entity and its conflicts in.
enum Into<'a> {
    /// Its own, with what a delivery learnt of the entity's placements.
    Projection(Vec<PlacementWrite>),
    /// That of the page, with its [`rebase_page`].
    Page(&'a mut PageWrite, Rebased),
}

/// What [`recompute`] does with one outstanding mutation.
enum Replay {
    Apply,
    /// Not applied (answered, its outcome not yet in the outbox).
    Skip,
    /// Not applied: it no longer reaches the provider, a conflict.
    Stale,
    /// As `Stale`, its conflict rows made by `finish`.
    Lost,
}

/// `entity` from the last raw state of its primary item, decoded by
/// `decode`, with its projected mutations still on their way applied again
/// as `replay` says (given the state so far), then `finish`ed under the
/// overlay's lock; `finish` returns conflicts to write too, or `None` to
/// write nothing (and so `None` is returned). The
/// occurrences the series gave away stay away, whatever its mutations say
/// ([`exceptions::handed`]). A mutation that no longer applies, or
/// `Stale`, is a conflict, as in `fold`. Returns those. Moves no watermark.
#[allow(clippy::too_many_arguments)]
fn recompute<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    entity: EntityId,
    decode: impl FnOnce(ItemView) -> Option<CanonicalJson>,
    overlay: &overlay::Tenant,
    index: Index,
    replay: impl Fn(&Mutation, &PatchObject, &Fold) -> Result<Replay, StoreError>,
    finish: impl FnOnce(
        &overlay::State,
        &mut Option<CanonicalJson>,
    ) -> Result<Option<Vec<ConflictRow>>, StoreError>,
    into: Into<'_>,
) -> Result<Option<Vec<Pos>>, StoreError> {
    let Some(mut e) = load(store, entity)? else {
        return Err(StoreError::NotFound);
    };
    let rev = e.rev;
    let item = match e.placements.first() {
        Some(p) => store.item(
            p.item,
            Include {
                placements: false,
                raw: true,
            },
        )?,
        None => None,
    };
    // A provisional item has an empty validator: the provider has not confirmed it.
    e.canonical = item
        .filter(|i| !i.tombstone && !i.validator.0.is_empty())
        .and_then(decode);
    let projected = store.projection()?.projected;
    let (mut stale, mut conflicts) = (Vec::new(), Vec::new());
    let outs = store.outstanding(entity)?;
    let handed = exceptions::handed(store, entity, &e.placements, &outs)?;
    for m in outs {
        if m.pos > projected {
            break;
        }
        let patch = patch_of(&m)?;
        let err = match replay(&m, &patch, &e)? {
            Replay::Skip => continue,
            Replay::Lost => {
                stale.push(m.pos);
                continue;
            }
            Replay::Stale => None,
            Replay::Apply => match e.apply(m.op, &patch) {
                Ok(()) => continue,
                Err(err) => Some(err),
            },
        };
        if let Some(err) = err {
            // As in `fold`: it no longer applies, so it is a conflict.
            tracing::warn!(%tenant, %entity, pos = m.pos.0, error = %err, "outstanding mutation no longer applies");
        }
        stale.push(m.pos);
        conflicts.extend(stale_rows(&m, &patch, &e));
    }
    exceptions::strip(&mut e.canonical, &handed)?;
    let mut st = overlay.lock();
    let Some(more) = finish(&st, &mut e.canonical)? else {
        return Ok(None);
    };
    conflicts.extend(more);
    e.rev = rev + 1;
    let (doc, rev) = (e.canonical.clone(), e.rev);
    let projection = e.into_projection(entity, index)?;
    match into {
        Into::Page(w, rebased) => {
            w.merged.push(projection);
            w.conflicts.extend(conflicts);
            store.apply_page(w)?;
            for (e, doc, rev) in rebased.merged {
                st.rebase(e, doc, rev);
            }
            stale.extend(rebased.stale);
        }
        Into::Projection(placements) => {
            store.project(&ProjectionWrite {
                through: None,
                entities: vec![projection],
                conflicts,
                placements,
            })?;
        }
    }
    st.rebase(entity, doc, rev);
    drop(st);
    // After `main.db`, durably (`Outbox::insert_deliveries`). Not first: a
    // `conflict` delivery is no longer outstanding, so a crash before
    // `main.db` would lose the conflict rows. A crash between the two loses
    // only the marks: the rows name their mutations, and the delivery worker
    // settles those deliveries `conflict` (`TenantStore::conflicted`, risk R10).
    if !stale.is_empty() {
        store.mark_stale(&stale)?;
    }
    Ok(Some(stale))
}

/// Writes the incoming page `w`, rebased onto the mutations still on their
/// way ([`rebase_page`]). The occurrences it takes over from their series
/// ([`exceptions::due`]) come first, each series with its own in one
/// transaction ([`hand_over`]). Returns its sequence number and the mutations
/// left with nothing to deliver, or the last mutation of a series that must
/// be projected first; `w` is then partly written, and written whole again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_page<T: TenantStore>(
    s: &mut T,
    tenant: TenantId,
    w: &mut PageWrite,
    codecs: &Codecs,
    overlay: &overlay::Tenant,
    flight: &InFlight,
    now: Timestamp,
    index: Index,
) -> Result<Result<(Seq, Vec<Pos>), Pos>, StoreError> {
    let pending = exceptions::rows(s, w.collection, codecs)?;
    let due = exceptions::due(s, w, codecs, &pending)?;
    let mut stale = Vec::new();
    for (entity, rows) in &due {
        let mut own = exceptions::split(w, rows);
        let done = hand_over(
            s, tenant, *entity, rows, &mut own, codecs, overlay, flight, now, index,
        )?;
        match done {
            Some(lost) => stale.extend(lost),
            None => {
                let last = overlay.lock().last(*entity).map(|x| x.pos);
                return Ok(Err(last.unwrap_or(Pos(0))));
            }
        }
    }
    let id = |x: &PendingException| (x.placement, x.occurrence.clone());
    let taken: HashSet<_> = due.values().flatten().map(id).collect();
    let mut left = pending;
    left.retain(|x| !taken.contains(&id(x)));
    w.exceptions.extend(exceptions::ended(s, &left)?);
    let r = rebase_page(s, w, codecs, flight, now, index)?;
    let mut st = overlay.lock();
    let seq = s.apply_page(w)?;
    for (e, doc, rev) in r.merged {
        st.rebase(e, doc, rev);
    }
    drop(st);
    // After `main.db`, as in `compensate`.
    if !r.stale.is_empty() {
        s.mark_stale(&r.stale)?;
    }
    stale.extend(r.stale);
    Ok(Ok((seq, stale)))
}

/// The series `entity` gives the occurrences of `rows` to exceptions of their
/// own: recomputed as in [`compensate`], they leave its canonical form, so an
/// occurrence has one representation and its edits go through its own item.
/// An outstanding mutation of such a member later than those the write
/// carried never reaches the provider through the series: it is stale, a
/// conflict, no change (as in `fold`), never reported delivered. An
/// occurrence someone else changed at the provider ([`exceptions::foreign`])
/// is a conflict too, theirs kept: one the write carried is lost with it if
/// it changes nothing else, else it delivers the rest. The
/// exceptions' page `w` and the new state of `rows` are written with the
/// series in one transaction, so an occurrence is never in both. Returns the
/// mutations left stale; `None`, writing nothing, while the overlay holds a
/// mutation of the entity: every one must be projected to be checked. Moves
/// no watermark.
#[allow(clippy::too_many_arguments)]
fn hand_over<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    entity: EntityId,
    rows: &[PendingException],
    w: &mut PageWrite,
    codecs: &Codecs,
    overlay: &overlay::Tenant,
    flight: &InFlight,
    now: Timestamp,
    index: Index,
) -> Result<Option<Vec<Pos>>, StoreError> {
    let rebased = rebase_page(store, w, codecs, flight, now, index)?;
    let outs = store.outstanding(entity)?;
    let foreign = exceptions::foreign(rows, w, codecs);
    w.exceptions = exceptions::hand(rows, &foreign, &outs);
    // Lost by now, an earlier page's too.
    let mut lost = store.pending_exceptions(w.collection)?;
    lost.retain(|x| x.entity == entity && x.state == ExceptionState::Lost);
    lost.extend(foreign.iter().cloned());
    // The mutations that end with them, each with its patch.
    let ended: RefCell<Vec<(Pos, PatchObject)>> = RefCell::default();
    let ours = store.entity(entity, Include::default())?;
    let ours = ours.and_then(|e| e.canonical);
    let conflict = |x| exceptions::conflict(x, ours.as_ref(), w, now, &[]);
    let conflicts = foreign.iter().map(conflict);
    let mut conflicts = conflicts.collect::<Result<Vec<_>, _>>()?;
    let decode = |item| ingest::redecode_write(item, codecs, index)?.canonical;
    let replay = |m: &Mutation, patch: &PatchObject, f: &Fold| {
        let set = |x: &&PendingException| exceptions::touches(patch, x);
        if rows.iter().filter(set).any(|x| m.pos > x.mutation) {
            return Ok(Replay::Stale);
        }
        if !foreign.iter().any(|x| set(&x)) || !f.only(m, patch, &lost)? {
            return Ok(Replay::Apply);
        }
        ended.borrow_mut().push((m.pos, patch.clone()));
        Ok(Replay::Lost)
    };
    let finish = |st: &overlay::State, doc: &mut Option<CanonicalJson>| {
        if st.last(entity).is_some() {
            return Ok(None);
        }
        exceptions::strip(doc, rows)?;
        let ended = ended.borrow();
        for (row, x) in conflicts.iter_mut().zip(&foreign) {
            let of = ended.iter().filter(|(_, p)| exceptions::touches(p, x));
            row.mutations = of.map(|(pos, _)| *pos).collect();
        }
        Ok(Some(conflicts))
    };
    let into = Into::Page(w, rebased);
    recompute(
        store, tenant, entity, decode, overlay, index, replay, finish, into,
    )
}

/// The outstanding mutations of `entity` the provider holds in full, though
/// the write that carried them did not go through whole: all they still
/// change of its state (`item`, its primary item) are occurrences it holds as
/// objects of their own and we took over from the series.
pub(crate) fn delivered<T: TenantStore>(
    store: &T,
    entity: EntityId,
    item: &ItemView,
    codecs: &Codecs,
    index: Index,
) -> Result<Vec<Pos>, StoreError> {
    let Some(mut f) = load(store, entity)? else {
        return Ok(Vec::new());
    };
    let outs = store.outstanding(entity)?;
    let away = exceptions::handed(store, entity, &f.placements, &outs)?;
    let decoded = ingest::redecode_write(item.clone(), codecs, index);
    f.canonical = decoded.and_then(|d| d.canonical);
    let projected = store.projection()?.projected;
    let mut out = Vec::new();
    for m in outs.iter().filter(|m| m.pos <= projected) {
        let patch = patch_of(m)?;
        let ours = |x: &PendingException| {
            x.state == ExceptionState::Handed && exceptions::touches(&patch, x)
        };
        if away.iter().any(ours) && f.only(m, &patch, &away)? {
            out.push(m.pos);
        } else if f.apply(m.op, &patch).is_err() {
            break;
        }
    }
    Ok(out)
}

/// An incoming page meets mutations still on their way (docs/plan/phase3.md
/// 5.2, plan 12.4 of the proposal): each upserted entity with projected,
/// undelivered mutations gets the three-way merge of the provider's new
/// state (theirs) with the entity (ours) over the item's last observed state
/// (base) into `w.merged`, with the losing values in `w.conflicts`; a removed
/// one keeps the deletion and loses ours whole. What theirs has of our own
/// write on its way (`flight`) is no edit of theirs ([`echoed`]). Returns
/// the mutations left with nothing to deliver (their deliveries become
/// conflicts once the page is written) and the merged states for the overlay.
pub(crate) fn rebase_page<T: TenantStore>(
    store: &T,
    w: &mut PageWrite,
    codecs: &Codecs,
    flight: &InFlight,
    now: Timestamp,
    index: Index,
) -> Result<Rebased, StoreError> {
    let mut out = Rebased::default();
    // A failed delivery waiting for a sign-in still carries an edit.
    if store.due_deliveries(1)?.is_empty() && store.revivable()?.is_empty() {
        return Ok(out);
    }
    let projected = store.projection()?.projected;
    let keys: Vec<RemoteKey> = w
        .upserts
        .iter()
        .map(|u| u.key.clone())
        .chain(w.removals.iter().cloned())
        .collect();
    for st in store.items_by_remote(w.collection, &keys)? {
        if st.tombstone {
            continue;
        }
        let outs: Vec<Mutation> = store
            .outstanding(st.entity)?
            .into_iter()
            .filter(|m| m.pos <= projected)
            .collect();
        let Some(mut f) = (!outs.is_empty())
            .then(|| load(store, st.entity))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        // `None`: removed, and the incoming deletion wins.
        let upsert = w
            .upserts
            .iter()
            .find(|u| u.key == st.key)
            .map(|u| u.canonical.clone());
        let theirs = upsert.as_ref().and_then(Option::as_ref);
        let item = store.item(
            st.item,
            Include {
                placements: false,
                raw: true,
            },
        )?;
        // The provider's state before this page (`observed` is the entity's).
        // A provisional item has none: what arrives on its key is the echo of
        // our create, so ours stands whole over it.
        let base = match item {
            Some(i) if i.validator.0.is_empty() => theirs.cloned(),
            Some(i) => ingest::provider_state(&i, codecs),
            None => None,
        };
        let on = f.placements.iter().filter(|p| p.item == st.item);
        let on: Vec<PlacementId> = on.map(|p| p.id).collect();
        let sent = flight.target(store, &on, &outs)?;
        let sent = match sent {
            Some((target, through)) => {
                let n = outs.partition_point(|m| m.pos <= through);
                Some(OurWrite {
                    target,
                    set: set_by(&outs[..n])?,
                    since: set_by(&outs[n..])?,
                })
            }
            None => None,
        };
        let wf = codecs.writer(f.kind);
        let (doc, lost) = rebase(
            f.kind,
            wf,
            sent.as_ref(),
            base.as_ref(),
            f.canonical.as_ref(),
            theirs,
        );
        let settled = settled(&outs, &lost, wf, theirs, doc.as_ref())?;
        for p in &f.placements {
            w.conflicts.extend(lost.iter().map(|l| {
                let of = settled
                    .iter()
                    .filter(|(_, fields)| fields.contains(&l.field));
                let of: Vec<Pos> = of.map(|(pos, _)| *pos).collect();
                l.clone().row(st.entity, Some(p.id), now, &of)
            }));
        }
        out.stale.extend(settled.into_iter().map(|(pos, _)| pos));
        if upsert.is_some() && doc.as_ref().map(|d| d.get()) != theirs.map(|d| d.get()) {
            f.canonical = doc.clone();
            f.rev += 1; // the upsert's revision, written over
            let rev = f.rev;
            w.merged.push(f.into_projection(st.entity, index)?);
            out.merged.push((st.entity, doc, rev));
        }
    }
    Ok(out)
}

/// The mutations of `outs` that lost to theirs everything they still had to
/// deliver, each with the fields of `lost` it set: with ours lost whole, all
/// of them; else an update none of whose fields differs in `merged` from
/// `theirs` as the provider carries them. One that keeps a field delivers it.
fn settled(
    outs: &[Mutation],
    lost: &[merge::Lost],
    wf: Option<crate::WriteFn>,
    theirs: Option<&CanonicalJson>,
    merged: Option<&CanonicalJson>,
) -> Result<Vec<(Pos, Vec<String>)>, StoreError> {
    if lost.is_empty() {
        return Ok(Vec::new());
    }
    let fields = || lost.iter().map(|l| l.field.clone());
    if lost.iter().any(|l| l.field.is_empty()) {
        return Ok(outs.iter().map(|m| (m.pos, fields().collect())).collect());
    }
    let carried = |d: Option<&CanonicalJson>| {
        let v = d.and_then(value)?;
        match wf.and_then(|wf| (wf.project)(&v)).unwrap_or(v) {
            serde_json::Value::Object(m) => Some(m),
            _ => None,
        }
    };
    let (Some(t), Some(m)) = (carried(theirs), carried(merged)) else {
        return Ok(Vec::new());
    };
    let mut left = patch::diff(&t, &m);
    left.remove(merge::STAMP);
    let mut out = Vec::new();
    for m in outs.iter().filter(|m| m.op == MutationOp::Update) {
        let set = patch_of(m)?;
        let sets = |field: &str| set.keys().any(|k| merge::overlaps(k, field));
        let of: Vec<String> = fields().filter(|l| sets(l)).collect();
        if !of.is_empty() && !left.keys().any(|k| sets(k)) {
            out.push((m.pos, of));
        }
    }
    Ok(out)
}

/// Our write on its way: what it makes of the object, and the patch keys our
/// edits in it and those made since set.
#[derive(Debug)]
struct OurWrite {
    target: patch::Map,
    set: Vec<String>,
    since: Vec<String>,
}

impl OurWrite {
    /// Whether a value of `member` that is not `target`'s is an edit of ours
    /// made since, and one that is `target`'s an edit of ours at all.
    fn sets(&self, member: &str, sent: bool) -> bool {
        let over = |keys: &[String]| keys.iter().any(|k| merge::overlaps(k, member));
        over(&self.set) && (sent || over(&self.since))
    }
}

/// The patch keys the mutations `outs` set: a create sets every one.
fn set_by(outs: &[Mutation]) -> Result<Vec<String>, StoreError> {
    let mut keys = Vec::new();
    for m in outs {
        match m.op {
            MutationOp::Update => keys.extend(patch_of(m)?.keys().cloned()),
            MutationOp::Create { .. } => keys.push(String::new()),
            MutationOp::Delete => {}
        }
    }
    Ok(keys)
}

fn value(d: &CanonicalJson) -> Option<serde_json::Value> {
    serde_json::from_str(d.get()).ok()
}

/// The three-way merge of an incoming page ([`merge::merge3`]) over the base
/// [`echoed`] and [`uncarried`] adjust with the page's writer `wf`; `sent`
/// is our write on its way.
fn rebase(
    kind: EntityKind,
    wf: Option<crate::WriteFn>,
    sent: Option<&OurWrite>,
    base: Option<&CanonicalJson>,
    ours: Option<&CanonicalJson>,
    theirs: Option<&CanonicalJson>,
) -> (Option<CanonicalJson>, Vec<merge::Lost>) {
    let echo = match (&wf, sent, base, theirs) {
        (Some(wf), Some(s), Some(b), Some(t)) => echoed(wf, s, b, ours, t),
        _ => None,
    };
    let base = echo.as_ref().or(base);
    let base = match (&wf, base, ours, theirs) {
        (Some(wf), Some(b), None, Some(t)) if only_counted(wf, b, t) => theirs,
        _ => base,
    };
    let adjusted = match (&wf, base, ours, theirs) {
        (Some(wf), Some(b), Some(o), Some(t)) => uncarried(wf, b, o, t),
        _ => None,
    };
    merge::merge3(kind, adjusted.as_ref().or(base), ours, theirs)
}

/// Whether `theirs` differs from `base` only in what the provider counts
/// itself: `updated`, and `sequence` where the codec does not write it
/// (Google). No edit, so our deletion does not lose to it.
fn only_counted(wf: &crate::WriteFn, base: &CanonicalJson, theirs: &CanonicalJson) -> bool {
    const SEQUENCE: &str = "sequence";
    let (Some(mut b), Some(mut t)) = (value(base), value(theirs)) else {
        return false;
    };
    let written = |d: &serde_json::Value| (wf.project)(d).map(|p| p.get(SEQUENCE).cloned());
    let sequence = written(&b).is_some_and(|w| Some(w) == written(&t));
    for d in [&mut b, &mut t] {
        if let Some(m) = d.as_object_mut() {
            m.remove(merge::STAMP);
            if sequence {
                m.remove(SEQUENCE);
            }
        }
    }
    b == t
}

/// `base` with our write on its way in it, as far as `theirs` shows it: a
/// top-level member our edits set that has the value we `sent` is no edit of
/// theirs; any other the write only carried along. Where
/// ours still is what we sent, theirs stands for it (the provider may have
/// normalised it); an edit of ours made since is one over what we sent. Our
/// deletion stands over theirs when that is our write and nothing more.
/// `None` when theirs shows nothing of the write.
fn echoed(
    wf: &crate::WriteFn,
    write: &OurWrite,
    base: &CanonicalJson,
    ours: Option<&CanonicalJson>,
    theirs: &CanonicalJson,
) -> Option<CanonicalJson> {
    use serde_json::Value;
    let object = |v: Value| match v {
        Value::Object(m) => Some(m),
        _ => None,
    };
    let sent = &write.target;
    let (mut b, t) = (object(value(base)?)?, object(value(theirs)?)?);
    let project = |m: &patch::Map| object((wf.project)(&Value::Object(m.clone()))?);
    let (pb, pt) = (project(&b)?, project(&t)?);
    let members = || {
        let all = pb.keys().chain(sent.keys()).chain(pt.keys());
        all.filter(|k| *k != merge::STAMP)
    };
    let Some(ours) = ours else {
        return members()
            .all(|k| pt.get(k) == sent.get(k))
            .then(|| theirs.clone());
    };
    let o = object(value(ours)?)?;
    let po = project(&o)?;
    let mut shown = false;
    let echo = |k: &str| pb.get(k) != sent.get(k) && pt.get(k) == sent.get(k);
    let ours = |k: &str| write.sets(k, po.get(k) == sent.get(k));
    for k in members().filter(|k| echo(k) && ours(k)) {
        let from = if po.get(k) == sent.get(k) { &o } else { &t };
        match from.get(k) {
            Some(v) => b.insert(k.clone(), v.clone()),
            None => b.remove(k),
        };
        shown = true;
    }
    if !shown {
        return None;
    }
    serde_json::value::to_raw_value(&b).ok()
}

/// A top-level member where ours differs from `base` only in what the
/// provider cannot carry (`project` maps both to the same value: a pref,
/// the order of name components) is not an edit of ours. Where theirs
/// changed such a member, it is set to ours' value in the returned base, so
/// theirs wins it without a conflict, as on a plain incoming page
/// (docs/plan/phase3.md 5.2). `None` when no member qualifies.
///
/// shortcut: the page's codec alone decides what is uncarried; with several
/// placements (phase 4), use the union of what they carry, so a value only
/// another placement carries is not dropped.
fn uncarried(
    wf: &crate::WriteFn,
    base: &CanonicalJson,
    ours: &CanonicalJson,
    theirs: &CanonicalJson,
) -> Option<CanonicalJson> {
    use serde_json::Value;
    let val = |d: &CanonicalJson| serde_json::from_str::<Value>(d.get()).ok();
    let (b, o, t) = (val(base)?, val(ours)?, val(theirs)?);
    let (Value::Object(pb), Value::Object(po)) = ((wf.project)(&b)?, (wf.project)(&o)?) else {
        return None;
    };
    let (Value::Object(mut b), Value::Object(o), Value::Object(t)) = (b, o, t) else {
        return None;
    };
    let keys: Vec<String> = o
        .iter()
        .filter(|(k, v)| {
            b.get(*k) != Some(*v) && t.get(*k) != b.get(*k) && pb.get(*k) == po.get(*k)
        })
        .map(|(k, _)| k.clone())
        .collect();
    if keys.is_empty() {
        return None;
    }
    for k in keys {
        b.insert(k.clone(), o[&k].clone());
    }
    serde_json::value::to_raw_value(&b).ok()
}

/// What [`rebase_page`] decided.
#[derive(Debug, Default)]
pub(crate) struct Rebased {
    /// Mutations left with nothing to deliver.
    pub stale: Vec<Pos>,
    /// Merged entities with their new state and revision.
    pub merged: Vec<(EntityId, Option<CanonicalJson>, u64)>,
}

/// The `conflicts` rows of the mutation `m` that no longer applies to `f`:
/// per placement, one per member of its patch (`""` for a delete), with
/// the entity's value as theirs.
fn stale_rows(m: &Mutation, patch: &PatchObject, f: &Fold) -> Vec<ConflictRow> {
    let doc: Option<serde_json::Value> = f
        .canonical
        .as_ref()
        .and_then(|d| serde_json::from_str(d.get()).ok());
    let at = |k: &str| {
        doc.as_ref()
            .and_then(|d| d.pointer(&format!("/{k}")).cloned())
    };
    let lost: Vec<merge::Lost> = match m.op {
        MutationOp::Delete => vec![merge::Lost {
            field: String::new(),
            ours: None,
            theirs: doc.clone(),
            base: None,
        }],
        _ => patch
            .iter()
            .map(|(k, v)| merge::Lost {
                field: k.clone(),
                ours: (!v.is_null()).then(|| v.clone()),
                theirs: at(k),
                base: None,
            })
            .collect(),
    };
    // A deleted entity has no live placements: the rows name every one it
    // had (none for one that never had a placement, `ConflictRow::placement`).
    let placements: Vec<Option<PlacementId>> = match f.placements.as_slice() {
        [] => vec![None],
        ps => ps.iter().map(|p| Some(p.id)).collect(),
    };
    placements
        .iter()
        .flat_map(|p| {
            lost.iter()
                .map(|l| l.clone().row(m.entity, *p, m.accepted_at, &[m.pos]))
        })
        .collect()
}

/// The state of one entity while the mutations of a batch are folded in.
struct Fold {
    kind: EntityKind,
    rev: u64,
    canonical: Option<CanonicalJson>,
    placements: Vec<PlacementView>,
    /// Remote key and recurrence id of its primary item, for its index.
    key: Option<RemoteKey>,
    rid: Option<Timestamp>,
    created: Option<ProvisionalItem>,
}

impl Fold {
    /// Whether the update `m` with `patch` changes nothing but the
    /// occurrences of `rows`.
    fn only(
        &self,
        m: &Mutation,
        patch: &PatchObject,
        rows: &[PendingException],
    ) -> Result<bool, StoreError> {
        if m.op != MutationOp::Update {
            return Ok(false);
        }
        let before = self.canonical.as_ref();
        match merge::apply_op(self.kind, m.op, before, patch) {
            Ok(after) => exceptions::only(before, after, rows),
            // `recompute` makes a conflict of it.
            Err(_) => Ok(false),
        }
    }

    /// Applies `op` with `patch`; the state is unchanged on an error.
    fn apply(&mut self, op: MutationOp, patch: &PatchObject) -> Result<(), MutationError> {
        self.canonical = crate::merge::apply_op(self.kind, op, self.canonical.as_ref(), patch)?;
        self.rev += 1;
        Ok(())
    }

    fn into_projection(
        mut self,
        entity: EntityId,
        index: Index,
    ) -> Result<EntityProjection, StoreError> {
        if let (Some(c), Some(doc)) = (&mut self.created, &self.canonical) {
            c.raw = provisional_raw(doc);
            c.raw_hash = c.raw.hash();
            c.schema_version = ingest::versions(&Codecs::default(), self.kind).0;
        }
        let occurrences = match (&self.canonical, &self.key) {
            (Some(doc), Some(key)) => ingest::occurrences(self.kind, key, doc, self.rid, index)?,
            _ => Occurrences::default(),
        };
        Ok(EntityProjection {
            entity,
            kind: self.kind,
            rev: self.rev,
            canonical: self.canonical,
            occurrences,
            created: self.created,
        })
    }
}

/// The stored patch of `m`; one that does not parse was not written by us.
pub(crate) fn patch_of(m: &Mutation) -> Result<PatchObject, StoreError> {
    serde_json::from_str(m.patch.get())
        .map_err(|e| StoreError::Corrupt(format!("patch of mutation {}: {e}", m.pos.0)))
}

/// What the projection of a batch writes.
#[derive(Debug, Default)]
pub(crate) struct Batch {
    /// Step 1's deliveries.
    pub deliveries: Vec<DeliveryWrite>,
    /// Mutations that no longer apply; their deliveries are conflicts.
    pub stale: Vec<Pos>,
    /// Step 2's entities.
    pub entities: Vec<EntityProjection>,
    /// The losing values of the stale mutations.
    pub conflicts: Vec<ConflictRow>,
    /// Placements (with their collection) of the deliveries to make.
    pub due: Vec<(PlacementId, CollectionId)>,
}

/// The provider's key of a create of a kind in a collection under its
/// reserved key, where the provider derives it ([`crate::Codecs::created_key`]).
pub(crate) type Keys<'a> =
    &'a dyn Fn(&CollectionState, EntityKind, &RemoteKey) -> Result<Option<RemoteKey>, StoreError>;

/// Folds the mutations of a batch over their entities as `main.db` has them.
pub(crate) fn fold<T: TenantStore>(
    store: &T,
    tenant: TenantId,
    muts: &[Mutation],
    index: Index,
    keys: Keys<'_>,
) -> Result<Batch, StoreError> {
    let mut cols: Option<Vec<CollectionState>> = None;
    let mut order: Vec<EntityId> = Vec::new();
    let mut folds: HashMap<EntityId, Option<Fold>> = HashMap::new();
    let mut b = Batch::default();
    for m in muts {
        let patch = patch_of(m)?;
        if let std::collections::hash_map::Entry::Vacant(e) = folds.entry(m.entity) {
            order.push(m.entity);
            e.insert(load(store, m.entity)?);
        }
        let slot = folds.get_mut(&m.entity).expect("inserted above");
        let applied = match (m.op, slot.as_mut()) {
            (MutationOp::Create { collection }, None) => {
                let mut f = created(tenant, m, collection);
                let cols = match &mut cols {
                    Some(c) => c,
                    None => cols.insert(store.collections()?),
                };
                if let (Some(col), Some(c)) =
                    (cols.iter().find(|c| c.id == collection), &mut f.created)
                    && let Some(key) = keys(col, m.kind, &c.key)?
                {
                    c.key = key.clone();
                    f.key = Some(key);
                }
                f.apply(m.op, &patch).map(|()| *slot = Some(f))
            }
            (MutationOp::Update | MutationOp::Delete, Some(f)) => f.apply(m.op, &patch),
            _ => Err(MutationError::UnsupportedField { fields: Vec::new() }),
        };
        match applied {
            Ok(()) => {
                let f = slot.as_ref().expect("applied");
                for p in &f.placements {
                    b.due.push((p.id, p.collection));
                    b.deliveries.push(DeliveryWrite {
                        mutation: m.pos,
                        placement: p.id,
                        remote_key: f
                            .created
                            .as_ref()
                            .filter(|c| c.placement == p.id)
                            .map(|c| reserved_key(c.placement)),
                    });
                }
            }
            // The entity changed under it since it was accepted (an ingest
            // deleted it or removed the patched part). It is projected as no
            // change and its deliveries are conflicts, which keep its key,
            // show on its placements and record its losing values.
            Err(e) => {
                tracing::warn!(%tenant, entity = %m.entity, pos = m.pos.0, error = %e, "accepted mutation no longer applies");
                b.stale.push(m.pos);
                if let Some(f) = slot.as_ref() {
                    b.conflicts.extend(stale_rows(m, &patch, f));
                }
                for p in slot.iter().flat_map(|f| &f.placements) {
                    b.deliveries.push(DeliveryWrite {
                        mutation: m.pos,
                        placement: p.id,
                        remote_key: None,
                    });
                }
            }
        }
    }
    for id in order {
        if let Some(Some(f)) = folds.remove(&id) {
            b.entities.push(f.into_projection(id, index)?);
        }
    }
    Ok(b)
}

/// The entity as `main.db` has it; `None` if it has not.
fn load<T: TenantStore>(store: &T, id: EntityId) -> Result<Option<Fold>, StoreError> {
    let Some(v) = store.entity(
        id,
        Include {
            placements: true,
            raw: false,
        },
    )?
    else {
        return Ok(None);
    };
    let item = match v.placements.first() {
        Some(p) => store.item(p.item, Include::default())?,
        None => None,
    };
    Ok(Some(Fold {
        kind: v.kind,
        rev: v.rev,
        canonical: if v.tombstone { None } else { v.canonical },
        placements: v.placements,
        key: item.as_ref().map(|i| i.key.clone()),
        rid: item
            .and_then(|i| i.correlation)
            .and_then(|c| c.recurrence_id),
        created: None,
    }))
}

/// A new entity of the create `m` in `collection`, before its patch.
fn created(tenant: TenantId, m: &Mutation, collection: CollectionId) -> Fold {
    let placement = created_placement(tenant, m.pos, collection);
    let key = reserved_key(placement);
    Fold {
        kind: m.kind,
        rev: 0,
        canonical: None,
        placements: vec![overlay::created_view(tenant, m.pos, collection)],
        key: Some(key.clone()),
        rid: None,
        created: Some(ProvisionalItem {
            placement,
            item: created_item(tenant, m.pos, collection),
            collection,
            key,
            // Filled from the canonical form by `into_projection`.
            raw: Raw {
                media_type: MediaType::Json,
                body: Vec::new(),
            },
            raw_hash: musubi_model::RawHash([0; 32]),
            schema_version: 0,
            mapping_version: 0,
        }),
    }
}

/// The raw layer of a provisional item: our canonical form as JSON.
// shortcut: the canonical JSON stands in for the provider encoding until the delivery stores the provider's raw state; encode it with `WriteFn::encode` if anything reads it before then.
pub(crate) fn provisional_raw(doc: &RawValue) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: doc.get().as_bytes().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use musubi_model::provider::{Access, RemoteCollection};
    use musubi_model::remote::CollectionRef;
    use musubi_model::store::{AcceptBody, Cmd, CmdKind, DiscoveryWrite};
    use musubi_model::{AccountId, Storage};
    use musubi_store_sqlite::SqliteStorage;
    use musubi_store_sqlite::outbox::Outbox;
    use serde_json::json;

    use super::*;

    /// A writer that carries neither phone `pref` nor the order of name
    /// components (as People): its projection drops the one and sorts the
    /// other, surname first.
    fn writer() -> crate::WriteFn {
        crate::WriteFn {
            encode: |_, _| Err(musubi_model::write::Unsupported::new("not used")),
            project: |doc| {
                let mut d = doc.clone();
                for p in d["phones"].as_array_mut().into_iter().flatten() {
                    p.as_object_mut()?.remove("pref");
                }
                if let Some(c) = d
                    .pointer_mut("/name/components")
                    .and_then(|c| c.as_array_mut())
                {
                    c.sort_by_key(|p| p["kind"] != "surname");
                }
                Some(d)
            },
        }
    }

    fn doc(v: serde_json::Value) -> CanonicalJson {
        serde_json::value::to_raw_value(&v).unwrap()
    }

    fn name(full: &str, given: &str, surname_first: bool) -> serde_json::Value {
        let mut c = vec![
            json!({"kind": "given", "value": given}),
            json!({"kind": "surname", "value": "Lovelace"}),
        ];
        if surname_first {
            c.reverse();
        }
        json!({"full": full, "components": c})
    }

    /// `rebase` of a contact: (merged, conflicting fields).
    fn rebase_contact(
        base: serde_json::Value,
        ours: serde_json::Value,
        theirs: serde_json::Value,
    ) -> (serde_json::Value, Vec<String>) {
        let (b, o, t) = (doc(base), doc(ours), doc(theirs));
        let (merged, lost) = rebase(
            EntityKind::Contact,
            Some(writer()),
            None,
            Some(&b),
            Some(&o),
            Some(&t),
        );
        let merged = serde_json::from_str(merged.unwrap().get()).unwrap();
        (merged, lost.into_iter().map(|l| l.field).collect())
    }

    /// A page with our write on its way in it, by what became of ours since.
    /// The projection leaves out what the provider counts itself (Google's
    /// `sequence`), so that is no edit either.
    #[test]
    fn our_write_on_its_way_is_no_edit_of_theirs() {
        let wf = crate::WriteFn {
            encode: |_, _| Err(musubi_model::write::Unsupported::new("not used")),
            project: |doc| {
                let mut d = doc.clone();
                d.as_object_mut()?.remove("sequence");
                Some(d)
            },
        };
        let event = |v: serde_json::Value| {
            merge::apply_patch(EntityKind::Event, None, v.as_object().unwrap()).unwrap()
        };
        let titled = |t: &str, sequence: u32| {
            event(json!({
                "uid": "u", "title": t, "start": "2026-12-01T09:00:00",
                "duration": "PT30M", "sequence": sequence,
            }))
        };
        let sent = (wf.project)(&value(&titled("sent", 0)).unwrap()).unwrap();
        let moved = |wf| {
            let (b, t) = (titled("base", 0), titled("base", 1));
            let (kind, wf) = (EntityKind::Event, Some(wf));
            rebase(kind, wf, None, Some(&b), None, Some(&t)).1.len()
        };
        assert_eq!(moved(wf), 0, "the provider's count is no edit");
        assert_eq!(moved(writer()), 1, "one the codec writes is");
        let run = |set: &[&str], since: &[&str], ours: Option<&str>, theirs: &str| {
            let (b, t) = (titled("base", 0), titled(theirs, 1));
            let o = ours.map(|o| titled(o, 0));
            // Sent with the title "sent", which `ours` may have replaced since.
            let write = OurWrite {
                target: sent.as_object().unwrap().clone(),
                set: set.iter().map(|s| s.to_string()).collect(),
                since: since.iter().map(|s| s.to_string()).collect(),
            };
            let (kind, write) = (EntityKind::Event, Some(&write));
            let (m, lost) = rebase(kind, Some(wf), write, Some(&b), o.as_ref(), Some(&t));
            let title = m.map(|m| value(&m).unwrap()["title"].as_str().unwrap().to_owned());
            (title, lost.len())
        };
        let t = &["title"][..];
        assert_eq!(run(t, t, Some("newer"), "sent"), (Some("newer".into()), 0));
        assert_eq!(run(t, &[], None, "sent"), (None, 0), "our deletion stands");
        assert_eq!(
            run(t, t, Some("newer"), "foreign"),
            (Some("foreign".into()), 1)
        );
        assert_eq!(run(t, &[], None, "foreign"), (Some("foreign".into()), 1));
        // The title was theirs when the write carried it along.
        let along = run(&["description"], t, Some("newer"), "sent");
        assert_eq!(along, (Some("sent".into()), 1));
        // Another change replaced the sent title, and theirs is its undo.
        let undone = run(t, &[], Some("base"), "sent");
        assert_eq!(undone, (Some("sent".into()), 0));
    }

    #[test]
    fn a_carried_name_edit_still_conflicts() {
        let base = json!({"uid": "c", "name": name("Ada Lovelace", "Ada", true)});
        let ours = json!({"uid": "c", "name": name("Ada K. Lovelace", "Ada", false)});
        let theirs = json!({"uid": "c", "name": name("Augusta Lovelace", "Augusta", true)});
        let (merged, lost) = rebase_contact(base, ours, theirs.clone());
        assert_eq!(merged, theirs);
        assert_eq!(lost, ["name"]);
    }

    #[test]
    fn a_name_in_another_order_loses_to_theirs_without_a_conflict() {
        let base = json!({"uid": "c", "name": name("Ada Lovelace", "Ada", true)});
        let ours = json!({"uid": "c", "name": name("Ada Lovelace", "Ada", false), "nicknames": ["Countess"]});
        let theirs = json!({"uid": "c", "name": name("Augusta Lovelace", "Augusta", true)});
        let (merged, lost) = rebase_contact(base, ours, theirs);
        assert_eq!(merged["name"], name("Augusta Lovelace", "Augusta", true));
        assert_eq!(
            merged["nicknames"],
            json!(["Countess"]),
            "the carried edit stays"
        );
        assert!(lost.is_empty(), "{lost:?}");
    }

    #[test]
    fn an_uncarried_pref_loses_to_theirs_without_a_conflict() {
        let phone = |n: &str, pref: bool| {
            let mut p = json!({"number": n});
            if pref {
                p["pref"] = json!(1);
            }
            p
        };
        let base = json!({"uid": "c", "phones": [phone("1", false), phone("2", false)]});
        let ours = json!({"uid": "c", "phones": [phone("1", true), phone("2", false)]});
        let theirs = json!({"uid": "c", "phones": [phone("1", false), phone("3", false)]});
        let (merged, lost) = rebase_contact(base, ours, theirs.clone());
        assert_eq!(merged, theirs);
        assert!(lost.is_empty(), "{lost:?}");
        // Where theirs left the member alone, ours stays.
        let base = json!({"uid": "c", "phones": [phone("1", false)], "notes": ["a"]});
        let ours = json!({"uid": "c", "phones": [phone("1", true)], "notes": ["a"]});
        let theirs = json!({"uid": "c", "phones": [phone("1", false)], "notes": ["b"]});
        let (merged, lost) = rebase_contact(base, ours, theirs);
        assert_eq!(merged["phones"], json!([phone("1", true)]));
        assert!(lost.is_empty(), "{lost:?}");
    }

    const TENANT: TenantId = TenantId::from_u128(0x7e);
    const ENTITY: EntityId = EntityId::from_u128(0xe1);

    fn index() -> Index {
        let t: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
        Index {
            horizon: t,
            fallback: t,
            limit: 100,
        }
    }

    /// A tenant with one collection and a create and an update of
    /// [`ENTITY`] applied to its outbox, nothing projected.
    struct Node {
        dir: PathBuf,
        storage: SqliteStorage,
    }

    impl Node {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("musubi-project-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let storage = SqliteStorage::new(&dir, 2).unwrap();
            storage.create_tenant(TENANT).unwrap();
            let path = dir
                .join("tenants")
                .join(TENANT.to_string())
                .join("outbox.db");
            let outbox = Arc::new(Mutex::new(Outbox::open(&path).unwrap()));
            let w = outbox.clone();
            storage.set_outbox_writer(Arc::new(move |_, step| w.lock().unwrap().step(step)));
            let mut t = storage.open(TENANT).unwrap();
            t.apply_discovery(&DiscoveryWrite {
                account: AccountId::from_u128(0xacc),
                collections: vec![RemoteCollection::new(
                    CollectionRef("cal".into()),
                    EntityKind::Event,
                    "cal",
                    Access::Owner,
                )],
                complete: false,
            })
            .unwrap();
            let collection = t.collections().unwrap()[0].id;
            let at = Timestamp::UNIX_EPOCH;
            let body = |op, base_rev, patch: serde_json::Value, placements| Cmd {
                tenant: TENANT,
                kind: CmdKind::Accept {
                    idem_key: format!("{op:?}"),
                    request_hash: [0; 32],
                },
                body: AcceptBody {
                    entity: ENTITY,
                    kind: EntityKind::Event,
                    op,
                    base_rev,
                    patch: serde_json::value::to_raw_value(&patch).unwrap(),
                    edits: None,
                    placements,
                    at,
                }
                .encode()
                .unwrap(),
            };
            let create = body(
                MutationOp::Create { collection },
                None,
                json!({"uid": "u1", "start": "2026-12-01T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"}),
                Vec::new(),
            );
            // As `accept::prepare` lists them: the update goes to the created placement.
            let update = body(
                MutationOp::Update,
                Some(1),
                json!({"title": "renamed"}),
                vec![created_placement(TENANT, Pos(1), collection)],
            );
            outbox
                .lock()
                .unwrap()
                .apply(TENANT, &[(Pos(1), &create), (Pos(2), &update)])
                .unwrap();
            Self { dir, storage }
        }

        /// What the projection left: the entity, and per delivery its
        /// mutation and whether it is of the created placement with the
        /// item's reserved key (ids differ between nodes: the collection's
        /// is random).
        fn result(&self) -> (String, u64, Vec<(Pos, bool)>) {
            let t = self.storage.open(TENANT).unwrap();
            let e = t
                .entity(
                    ENTITY,
                    Include {
                        placements: true,
                        raw: false,
                    },
                )
                .unwrap()
                .unwrap();
            let item = t
                .item(e.placements[0].item, Include::default())
                .unwrap()
                .unwrap();
            let pl = e.placements[0].id;
            assert_eq!(item.key, reserved_key(pl));
            let due = t
                .due_deliveries(10)
                .unwrap()
                .into_iter()
                .map(|d| {
                    let ours = d.placement == pl && d.remote_key.as_ref() == Some(&item.key);
                    (d.mutation, ours)
                })
                .collect();
            assert_eq!(t.projection().unwrap().projected, Pos(2));
            (e.canonical.unwrap().get().to_owned(), e.rev, due)
        }
    }

    impl Drop for Node {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A provider that does not derive the key of a create.
    fn reserved(
        _: &CollectionState,
        _: EntityKind,
        _: &RemoteKey,
    ) -> Result<Option<RemoteKey>, StoreError> {
        Ok(None)
    }

    /// A provider that derives the key of a create (Google Calendar, DAV)
    /// gets the provisional item under that key: an ingest of the object
    /// before the delivery's answer finds our item there, and makes no
    /// second entity of it. The create still carries the reserved key.
    #[test]
    fn a_derived_create_key_is_where_ingest_finds_the_provisional_item() {
        let node = Node::new("derived");
        let derived = |c: &CollectionState, k: EntityKind, key: &RemoteKey| {
            assert_eq!((c.remote.remote.0.as_str(), k), ("cal", EntityKind::Event));
            Ok(Some(RemoteKey(format!("cal/{}.ics", key.0))))
        };
        let mut t = node.storage.open(TENANT).unwrap();
        project(
            &mut t,
            TENANT,
            &overlay::Tenant::default(),
            index(),
            &derived,
            &|_| Ok(None),
        )
        .unwrap();
        let col = t.collections().unwrap()[0].id;
        let pl = created_placement(TENANT, Pos(1), col);
        let key = RemoteKey(format!("cal/{}.ics", reserved_key(pl).0));
        let found = t.items_by_remote(col, std::slice::from_ref(&key)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].entity, ENTITY);
        assert!(
            t.items_by_remote(col, &[reserved_key(pl)])
                .unwrap()
                .is_empty()
        );
        let due = t.due_deliveries(10).unwrap();
        assert_eq!(due[0].remote_key, Some(reserved_key(pl)), "{due:?}");
    }

    /// A crash after step 1 (the real fold's deliveries are in the outbox,
    /// `main.db` has nothing) replays to what one uninterrupted projection
    /// writes.
    #[test]
    fn replay_after_step_one_matches_the_uninterrupted_projection() {
        let whole = Node::new("whole");
        project(
            &mut whole.storage.open(TENANT).unwrap(),
            TENANT,
            &overlay::Tenant::default(),
            index(),
            &reserved,
            &|_| Ok(None),
        )
        .unwrap();

        let crashed = Node::new("step1");
        {
            let mut t = crashed.storage.open(TENANT).unwrap();
            let muts = t.unprojected(Pos(0), BATCH).unwrap();
            let b = fold(&t, TENANT, &muts, index(), &reserved).unwrap();
            assert_eq!(
                b.deliveries.len(),
                2,
                "one per mutation on the created placement"
            );
            t.insert_deliveries(&[Pos(1), Pos(2)], &b.deliveries, &b.stale)
                .unwrap();
            assert!(t.entity(ENTITY, Include::default()).unwrap().is_none());
        }
        // The process dies: the overlay is gone, the stores stay.
        project(
            &mut crashed.storage.open(TENANT).unwrap(),
            TENANT,
            &overlay::Tenant::default(),
            index(),
            &reserved,
            &|_| Ok(None),
        )
        .unwrap();
        assert_eq!(crashed.result(), whole.result());
    }
}
