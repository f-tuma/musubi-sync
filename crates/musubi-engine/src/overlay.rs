//! The overlay of accepted, unprojected mutations (docs/plan/phase3.md 4.4).
//!
//! The acknowledgement of a mutation comes before its row in `outbox.db` and
//! in `main.db`. Each tenant keeps here, per entity, the mutations accepted
//! and not yet projected with the entity's state after each: the base
//! revision check of an accept counts them, and a read of the entity shows
//! them. The tenant's accept lock is the lock of its [`State`]: an accept
//! holds it across the check and the submit to the log, a read across its
//! read of `main.db`, and the projection across its commit and the drain, so
//! a reader never sees a mutation in both or in neither. Empty after a
//! restart: the tenant writer replays the outbox when it opens the tenant,
//! before anything reads the overlay.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use musubi_model::placement::{Delivery, Direction, Origin, Projection, Role};
use musubi_model::store::{
    CanonicalJson, EntityView, MutationOp, PlacementView, Pos, created_item, created_placement,
};
use musubi_model::{EntityId, EntityKind, Seq, TenantId};
use tokio::sync::watch;

use crate::edits::Change;

/// Default cap of a tenant's overlay (plan 4.4).
pub const OVERLAY_CAP: usize = 10_000;

/// The overlays of all tenants.
#[derive(Default)]
pub(crate) struct Overlays(Mutex<HashMap<TenantId, Arc<Tenant>>>);

impl Overlays {
    /// The overlay of `t`, created empty on first use.
    pub(crate) fn of(&self, t: TenantId) -> Arc<Tenant> {
        lock(&self.0).entry(t).or_default().clone()
    }

    /// Forgets `t` (a deleted tenant).
    pub(crate) fn forget(&self, t: TenantId) {
        lock(&self.0).remove(&t);
    }
}

/// One tenant's overlay.
pub(crate) struct Tenant {
    state: Mutex<State>,
    /// The position the last projection passed: every record of the tenant
    /// at or below it is in `outbox.db` and every mutation among them is
    /// projected.
    projected: watch::Sender<Option<Pos>>,
}

impl Default for Tenant {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            projected: watch::Sender::new(None),
        }
    }
}

impl Tenant {
    /// The accept lock.
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Publishes the position a projection passed.
    pub(crate) fn projected(&self, p: Pos) {
        self.projected.send_replace(Some(p));
    }

    /// Watches the passed position; `None` until the tenant writer replayed.
    pub(crate) fn watch(&self) -> watch::Receiver<Option<Pos>> {
        self.projected.subscribe()
    }
}

/// The accepted, unprojected mutations of a tenant.
#[derive(Default)]
pub(crate) struct State {
    entities: HashMap<EntityId, Vec<Entry>>,
    len: usize,
}

/// One accepted mutation and the state of its entity after it.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub pos: Pos,
    pub kind: EntityKind,
    /// What it does, to apply it again over a new base ([`State::rebase`]).
    pub change: Arc<Change>,
    /// The entity's revision after it.
    pub rev: u64,
    /// The entity's canonical form after it; `None` for a delete.
    pub canonical: Option<CanonicalJson>,
    /// The log acknowledged it; until then a read does not show it.
    pub durable: bool,
}

impl State {
    /// Mutations in the overlay.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The position of the newest mutation, durable or not.
    pub(crate) fn newest(&self) -> Option<Pos> {
        self.entities.values().flatten().map(|x| x.pos).max()
    }

    /// The last mutation of `e`, durable or not.
    pub(crate) fn last(&self, e: EntityId) -> Option<&Entry> {
        self.entities.get(&e).and_then(|v| v.last())
    }

    /// The mutations of `e`, durable or not.
    pub(crate) fn changes(&self, e: EntityId) -> Vec<Arc<Change>> {
        let all = self.entities.get(&e).into_iter().flatten();
        all.map(|x| x.change.clone()).collect()
    }

    /// The create of `e` still in the overlay.
    pub(crate) fn create_of(&self, e: EntityId) -> Option<&Entry> {
        self.entities.get(&e).and_then(|v| {
            v.iter()
                .find(|x| matches!(x.change.op, MutationOp::Create { .. }))
        })
    }

    /// The durable mutation at `pos`, with its entity.
    pub(crate) fn find(&self, pos: Pos) -> Option<(EntityId, &Entry)> {
        self.entities.iter().find_map(|(e, v)| {
            v.iter()
                .find(|x| x.pos == pos && x.durable)
                .map(|x| (*e, x))
        })
    }

    /// Adds a mutation the log reserved.
    pub(crate) fn reserve(&mut self, e: EntityId, entry: Entry) {
        self.entities.entry(e).or_default().push(entry);
        self.len += 1;
    }

    /// Marks the mutation at `pos` durable.
    pub(crate) fn acked(&mut self, e: EntityId, pos: Pos) {
        if let Some(x) = self
            .entities
            .get_mut(&e)
            .and_then(|v| v.iter_mut().find(|x| x.pos == pos))
        {
            x.durable = true;
        }
    }

    /// Drops the mutation at `pos` (its acknowledgement failed).
    pub(crate) fn remove(&mut self, e: EntityId, pos: Pos) {
        if let Some(v) = self.entities.get_mut(&e) {
            let before = v.len();
            v.retain(|x| x.pos != pos);
            self.len -= before - v.len();
            if v.is_empty() {
                self.entities.remove(&e);
            }
        }
    }

    /// Applies the mutations of `id` again over `doc` at revision `rev` (its
    /// new state in `main.db` after a compensating projection). A mutation
    /// that no longer applies is no change, as its projection makes it.
    pub(crate) fn rebase(&mut self, id: EntityId, mut doc: Option<CanonicalJson>, mut rev: u64) {
        for x in self.entities.get_mut(&id).into_iter().flatten() {
            if let Ok(next) =
                crate::merge::apply_op(x.kind, x.change.op, doc.as_ref(), &x.change.patch)
            {
                doc = next;
                rev += 1;
            }
            x.canonical = doc.clone();
            x.rev = rev;
        }
    }

    /// Drops every mutation at or below `through`: `main.db` has them.
    pub(crate) fn drain(&mut self, through: Pos) {
        let mut len = 0;
        self.entities.retain(|_, v| {
            v.retain(|x| x.pos > through);
            len += v.len();
            !v.is_empty()
        });
        self.len = len;
    }

    /// `base` (the entity as `main.db` has it, `None` if it has not) with its
    /// durable mutations applied: their state, and delivery `pending` on its
    /// placements. `None` when neither knows the entity.
    pub(crate) fn view(
        &self,
        tenant: TenantId,
        id: EntityId,
        base: Option<EntityView>,
    ) -> Option<EntityView> {
        let Some(last) = self
            .entities
            .get(&id)
            .and_then(|v| v.iter().rev().find(|x| x.durable))
        else {
            return base;
        };
        let (seq, mut placements) = match base {
            Some(b) => (b.seq, b.placements),
            None => (Seq::default(), Vec::new()),
        };
        if let Some(c) = self.create_of(id).filter(|c| c.durable)
            && let MutationOp::Create { collection } = c.change.op
        {
            placements = vec![created_view(tenant, c.pos, collection)];
        }
        for p in &mut placements {
            p.delivery = Delivery::Pending;
        }
        Some(EntityView {
            id,
            kind: last.kind,
            rev: last.rev,
            seq,
            tombstone: last.canonical.is_none(),
            canonical: last.canonical.clone(),
            placements,
        })
    }
}

/// The placement a create at `pos` makes, as the projection writes it.
pub(crate) fn created_view(
    tenant: TenantId,
    pos: Pos,
    collection: musubi_model::CollectionId,
) -> PlacementView {
    PlacementView {
        id: created_placement(tenant, pos, collection),
        item: created_item(tenant, pos, collection),
        collection,
        role: Role::Primary,
        direction: Direction::Both,
        projection: Projection::Full,
        origin: Origin::Manual,
        delivery: Delivery::Pending,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
