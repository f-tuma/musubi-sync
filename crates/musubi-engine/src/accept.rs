//! Accepting mutations and reading one's own writes (docs/plan/phase3.md
//! 4.1 and 4.4): the base revision check under the tenant's accept lock,
//! the overlay, projection on the applier's cue, and reads that wait for it.

use std::time::Duration;

use musubi_model::event::PatchObject;
use musubi_model::store::{
    AcceptBody, CanonicalJson, EntityView, Include, MutationOp, PlacementView, Pos,
    created_placement,
};
use musubi_model::{
    CollectionId, EntityId, EntityKind, MutationError, Storage, StoreError, TenantId, TenantStore,
};

use serde_json::Value;

use crate::attendee::{self, Attendance};
use crate::overlay::Entry;
use crate::{Engine, EngineError, blocking, merge, project, series};

/// A mutation a client asks for.
#[derive(Debug, Clone)]
pub struct Proposal {
    /// The entity; for a create a new id the caller drew.
    pub entity: EntityId,
    /// Its kind.
    pub kind: EntityKind,
    /// What the mutation does.
    pub op: MutationOp,
    /// The revision the client based it on; `None` for a create.
    pub base_rev: Option<u64>,
    /// The change (the whole document for a create, empty for a delete).
    pub patch: PatchObject,
}

/// What the accept log did with a mutation ([`Engine::accept`]).
pub enum Submitted<E> {
    /// A new record at `pos`; `wait` returns once it is durable.
    New {
        /// Its position.
        pos: Pos,
        /// Blocks until the log acknowledged it.
        wait: Box<dyn FnOnce() -> Result<(), E> + Send>,
    },
    /// The idempotency key holds the mutation at this position; `wait`
    /// returns once it is durable.
    Duplicate {
        /// Its position.
        pos: Pos,
        /// Blocks until the log acknowledged it.
        wait: Box<dyn FnOnce() -> Result<(), E> + Send>,
    },
}

/// The body producer handed to the submit function of [`Engine::accept`].
pub type Body<'a> = &'a mut dyn FnMut() -> Result<Vec<u8>, EngineError>;

/// An accepted mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acceptance {
    /// Its position: the mutation id.
    pub pos: Pos,
    /// The entity's revision after it; `None` for a repeated request, whose
    /// original answer the caller reads from the mutation at `pos`.
    pub rev: Option<u64>,
}

impl<S: Storage + 'static> Engine<S> {
    /// Accepts `p` for `tenant` (plan 4.1). Under the tenant's accept lock
    /// it calls `submit`, which runs the log's idempotency check and calls
    /// the body producer only for a new key: the producer checks the base
    /// revision against `main.db` and the overlay, applies the patch
    /// (refusing what it cannot carry) and encodes the record. An edit that
    /// moves a series takes its exceptions along ([`series::follow`]): the
    /// accepted patch names them too. The new
    /// mutation joins the overlay reserved; the lock is released before
    /// waiting for the log, and the mutation shows in reads once durable.
    ///
    /// Refusals: `StaleRevision`, `UnsupportedField` (also a move of a
    /// series, or another rule of one, whose provider keeps its exceptions apart, `movable`),
    /// `NotOwnAttendee`
    /// (a reply other than the account's own, [`crate::Codecs::own_address`]),
    /// `NoSchedulingChannel` (a new attendee where nobody delivers invitations),
    /// `AcceptBackpressure`
    /// ([`crate::Config::overlay_cap`]), `NotFound` (no such live entity or
    /// collection), `AlreadyExists` (a create of a known id).
    pub async fn accept<E>(
        &self,
        tenant: TenantId,
        p: Proposal,
        submit: impl FnOnce(Body<'_>) -> Result<Submitted<E>, E> + Send + 'static,
    ) -> Result<Acceptance, E>
    where
        E: From<EngineError> + Send + 'static,
    {
        self.replay(tenant).await?;
        let ov = self.inner.overlays.of(tenant);
        let (inner, storage, cap, entity) = (
            self.inner.clone(),
            self.inner.storage.clone(),
            self.inner.config.overlay_cap,
            p.entity,
        );
        let locked = ov.clone();
        let submitted = blocking(move || {
            let mut st = locked.lock();
            let store = storage.open(tenant)?;
            let mut prepared = None;
            let mut body = || {
                if st.len() >= cap {
                    return Err(MutationError::AcceptBackpressure.into());
                }
                let own = |cols: &[CollectionId]| inner.attendance(&store, cols);
                let apart = |at: &[PlacementView]| inner.exceptions_apart(&store, at);
                let (entry, body) = prepare(&store, &st, tenant, &p, &own, &apart)?;
                prepared = Some(entry);
                Ok(body.encode()?)
            };
            let r = submit(&mut body);
            Ok(match r {
                Ok(Submitted::New { pos, wait }) => match prepared {
                    Some(mut entry) => {
                        entry.pos = pos;
                        let rev = entry.rev;
                        st.reserve(entity, entry);
                        Ok((pos, wait, Some(rev)))
                    }
                    None => Err(E::from(
                        StoreError::Corrupt(format!(
                            "record at position {} submitted without its body",
                            pos.0
                        ))
                        .into(),
                    )),
                },
                // The original request may have given up before marking it
                // durable: the retry marks it once the log has it.
                Ok(Submitted::Duplicate { pos, wait }) => Ok((pos, wait, None)),
                Err(e) => Err(e),
            })
        })
        .await
        .map_err(E::from)??;
        let (pos, wait, rev) = submitted;
        // Outside the lock: no fdatasync is waited for under it (plan 4.1).
        let r = blocking(move || Ok(wait())).await.map_err(E::from)?;
        let mut st = ov.lock();
        match r {
            Ok(()) => {
                st.acked(entity, pos);
                Ok(Acceptance { pos, rev })
            }
            Err(e) => {
                if rev.is_some() {
                    st.remove(entity, pos);
                }
                Err(e)
            }
        }
    }

    /// The entity as a client that wrote it sees it (plan 4.4): `main.db`
    /// with the durable mutations of the overlay applied and delivery
    /// `pending` on its placements. `None` if neither knows it.
    pub async fn entity(
        &self,
        tenant: TenantId,
        id: EntityId,
    ) -> Result<Option<EntityView>, EngineError> {
        self.replay(tenant).await?;
        let ov = self.inner.overlays.of(tenant);
        let storage = self.inner.storage.clone();
        blocking(move || {
            let st = ov.lock();
            let base = storage.open(tenant)?.entity(id, PLACEMENTS)?;
            Ok(st.view(tenant, id, base))
        })
        .await
    }

    /// Waits until the projection of `tenant` passed `after` (`?after=`,
    /// plan 4.4), at most [`crate::Config::projection_wait`]; then
    /// `ProjectionLagging`. Passed means every record of the tenant up to
    /// `after` is in `outbox.db` and its mutations are projected, so a
    /// position of another record of the tenant (a `Sent`, an `Outcome`)
    /// returns too. A position settled by a restore (`meta.restored_at_pos`)
    /// is reached at once. Meant for positions of the tenant's own records.
    pub async fn wait_projected(&self, tenant: TenantId, after: Pos) -> Result<(), EngineError> {
        self.replay(tenant).await?;
        let st = self.read(tenant, |s| s.projection()).await?;
        if after <= st.projected || after <= st.restored_at_pos {
            return Ok(());
        }
        let mut rx = self.inner.overlays.of(tenant).watch();
        let wait = self.inner.config.projection_wait;
        match tokio::time::timeout(wait, rx.wait_for(|p| p.is_some_and(|p| p >= after))).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err(EngineError::Stopped),
            Err(_) => Err(MutationError::ProjectionLagging {
                retry_after: RETRY_AFTER,
            }
            .into()),
        }
    }

    /// Projects the tenant's applied mutations now: the cue of the applier's
    /// commit (`AcceptorOptions::on_applied` of `musubi-store-sqlite`).
    /// Returns the watermark.
    pub async fn project(&self, tenant: TenantId) -> Result<Pos, EngineError> {
        let (ov, index, inner) = (
            self.inner.overlays.of(tenant),
            self.index(),
            self.inner.clone(),
        );
        let (pos, due) = self
            .write(tenant, move |s| {
                let keys = |c: &_, k, key: &_| inner.created_key(c, k, key);
                project::project(s, tenant, &ov, index, &keys, &|c| inner.codecs(c))
            })
            .await?;
        if !due.is_empty() {
            self.wake_delivery(tenant);
        }
        Ok(pos)
    }

    /// The compensating projection of `entity` after a `Rejected` outcome
    /// (plan K3): its state from its last raw state again, with its
    /// mutations still on their way applied over it.
    pub async fn compensate(&self, tenant: TenantId, entity: EntityId) -> Result<(), EngineError> {
        self.compensate_settled(tenant, entity, Vec::new()).await
    }

    /// [`Engine::compensate`] without the mutations in `settled`.
    pub(crate) async fn compensate_settled(
        &self,
        tenant: TenantId,
        entity: EntityId,
        settled: Vec<Pos>,
    ) -> Result<(), EngineError> {
        let accounts = self.ctl(move |c| c.accounts(tenant)).await?;
        let cols = self.collections(tenant).await?;
        let (ov, index, inner) = (
            self.inner.overlays.of(tenant),
            self.index(),
            self.inner.clone(),
        );
        self.write(tenant, move |s| {
            let decode = |item: musubi_model::store::ItemView| {
                let codecs = cols
                    .iter()
                    .find(|c| c.id == item.collection)
                    .and_then(|c| accounts.iter().find(|a| a.id == c.account))
                    .and_then(|a| inner.providers.get(&a.provider))
                    .map(|(_, c)| *c)?;
                crate::ingest::redecode_write(item, &codecs, index)?.canonical
            };
            project::compensate(s, tenant, entity, &settled, decode, &ov, index)
        })
        .await
    }

    /// Opens the tenant's writer once, which replays its outbox, so the
    /// overlay is complete before it is read or checked. Accepts, reads of
    /// one's own writes and mutation lookups call it first; the API answers
    /// `503` while it runs (plan K9).
    pub async fn replay(&self, tenant: TenantId) -> Result<(), EngineError> {
        if self.inner.overlays.of(tenant).watch().borrow().is_none() {
            self.write(tenant, |_| Ok(())).await?;
        }
        Ok(())
    }
}

/// Suggested wait after `ProjectionLagging`.
const RETRY_AFTER: Duration = Duration::from_secs(1);

const PLACEMENTS: Include = Include {
    placements: true,
    raw: false,
};

/// Checks `p` against the entity's current state (the overlay's last
/// mutation, else `main.db`) and builds its overlay entry and record body.
/// `own` gives what the account may write of participants in the entity's
/// collections, `apart` whether the provider holds exceptions of the series
/// at these placements as objects of their own.
fn prepare<T: TenantStore>(
    store: &T,
    st: &crate::overlay::State,
    tenant: TenantId,
    p: &Proposal,
    own: &dyn Fn(&[CollectionId]) -> Result<Attendance, StoreError>,
    apart: &dyn Fn(&[PlacementView]) -> Result<Apart, StoreError>,
) -> Result<(Entry, AcceptBody), EngineError> {
    let main = store.entity(p.entity, PLACEMENTS)?;
    let last = st.last(p.entity);
    let (rev, doc, known) = match (last, &main) {
        (Some(e), _) => (e.rev, e.canonical.clone(), true),
        (None, Some(m)) => (m.rev, m.canonical.clone().filter(|_| !m.tombstone), true),
        (None, None) => (0, None, false),
    };
    let (placements, cols) = match p.op {
        MutationOp::Create { collection } => {
            if known {
                return Err(StoreError::AlreadyExists.into());
            }
            if !store
                .collections()?
                .iter()
                .any(|c| c.id == collection && !c.gone)
            {
                return Err(StoreError::NotFound.into());
            }
            if p.base_rev.is_some() {
                return Err(MutationError::StaleRevision { current: 0 }.into());
            }
            (Vec::new(), vec![collection])
        }
        MutationOp::Update | MutationOp::Delete => {
            let kind = last.map(|e| e.kind).or(main.as_ref().map(|m| m.kind));
            if doc.is_none() || kind != Some(p.kind) {
                return Err(StoreError::NotFound.into());
            }
            if p.base_rev != Some(rev) {
                return Err(MutationError::StaleRevision { current: rev }.into());
            }
            match st.create_of(p.entity) {
                Some(c) => match c.op {
                    MutationOp::Create { collection } => (
                        vec![created_placement(tenant, c.pos, collection)],
                        vec![collection],
                    ),
                    _ => unreachable!("create_of finds creates"),
                },
                None => main
                    .as_ref()
                    .map(|m| {
                        let pl = &m.placements;
                        (
                            pl.iter().map(|pl| pl.id).collect(),
                            pl.iter().map(|pl| pl.collection).collect(),
                        )
                    })
                    .unwrap_or_default(),
            }
        }
    };
    let own = || own(&cols);
    let (patch, canonical) = match (p.op, &doc) {
        (MutationOp::Update, Some(doc)) => {
            let at = main.as_ref().map_or(&[][..], |m| &m.placements);
            let (patch, new) = edited(p.kind, doc, &p.patch, own, || apart(at))?;
            (patch, Some(new))
        }
        (MutationOp::Delete, _) if !p.patch.is_empty() => {
            return Err(MutationError::UnsupportedField {
                fields: p.patch.keys().cloned().collect(),
            }
            .into());
        }
        _ => {
            let new = merge::apply_op(p.kind, p.op, doc.as_ref(), &p.patch)?;
            if attendee::touches(&p.patch) {
                attendee::check(doc.as_ref(), new.as_ref(), &own()?)?;
            }
            (p.patch.clone(), new)
        }
    };
    let raw =
        serde_json::value::to_raw_value(&patch).map_err(|e| StoreError::Backend(Box::new(e)))?;
    Ok((
        Entry {
            pos: Pos::default(),
            kind: p.kind,
            op: p.op,
            rev: rev + 1,
            patch,
            canonical,
            durable: false,
        },
        AcceptBody {
            entity: p.entity,
            kind: p.kind,
            op: p.op,
            base_rev: p.base_rev,
            patch: raw,
            placements,
            at: jiff::Timestamp::now(),
        },
    ))
}

/// The patch an update of `doc` by `patch` is accepted as, and the document
/// after it: every refusal an edit of a known revision can meet at accept.
/// `own` and `apart` are asked only where the edit needs them.
pub fn edited(
    kind: EntityKind,
    doc: &CanonicalJson,
    patch: &PatchObject,
    own: impl FnOnce() -> Result<Attendance, StoreError>,
    apart: impl FnOnce() -> Result<Apart, StoreError>,
) -> Result<(PatchObject, CanonicalJson), EngineError> {
    movable(doc, patch, apart)?;
    let followed = series::follow(kind, doc, patch)?;
    let new = merge::apply_patch(kind, Some(doc), &followed)?;
    if attendee::touches(patch) {
        // The replies the client gives: an exception that only follows its
        // series takes the replies it has to another key and gives none.
        let asked = merge::apply_patch(kind, Some(doc), patch)?;
        attendee::check(Some(doc), Some(&asked), &own()?)?;
    }
    Ok((followed, new))
}

/// Where the provider of a series keeps its exceptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apart {
    /// In the series itself.
    No,
    /// As objects of their own; `held`: this series has some.
    Objects {
        /// The series has exceptions of its own there.
        held: bool,
    },
}

/// Refuses an edit of when a series is (its `start`, `timeZone`,
/// `showWithoutTime` or rules) whose provider keeps changed and cancelled
/// occurrences as objects of their own, where it has any: what the provider
/// makes of them when their series moves or repeats by another rule is not
/// known, so that the user's own changes of them stay cannot be promised.
/// Names the changed members and `recurrenceOverrides`.
fn movable(
    doc: &CanonicalJson,
    patch: &PatchObject,
    apart: impl FnOnce() -> Result<Apart, StoreError>,
) -> Result<(), EngineError> {
    let was = series::object(doc)?;
    let times = ["start", "timeZone", "showWithoutTime"].into_iter();
    let mut fields: Vec<String> = times
        .chain(series::RULES)
        .filter(|k| {
            // An all-day flag that is off and an empty list are not stored.
            let unset = |v: &Value| match v {
                Value::Array(a) => a.is_empty(),
                v => matches!(v, Value::Null | Value::Bool(false)),
            };
            let set = |v: Option<&Value>| v.filter(|v| !unset(v)).cloned();
            patch.contains_key(*k) && set(patch.get(*k)) != set(was.get(*k))
        })
        .map(str::to_owned)
        .collect();
    if fields.is_empty() {
        return Ok(());
    }
    let held = match apart()? {
        Apart::No => false,
        // An override with content is on its way to become such an object.
        Apart::Objects { held } => held || series::changed(&was),
    };
    if !held {
        return Ok(());
    }
    fields.push(series::OVERRIDES.to_owned());
    Err(MutationError::UnsupportedField { fields }.into())
}
