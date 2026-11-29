//! Projection of accepted mutations from `outbox.db` into `main.db`
//! (docs/plan/phase3.md 4.1), run by the tenant writer: as a replay when it
//! opens the tenant, and when the applier committed new mutations.
//!
//! Step 1 recomputes each mutation's deliveries and writes them through the
//! outbox (an existing delivery wins; a `pending` one the recomputation no
//! longer lists is cancelled; one of a mutation that no longer applies is a
//! `conflict`). Step 2 writes the entities' new state, the
//! journal, the provisional items of creates and the watermark
//! `meta.projected` in one `main.db` transaction. A crash anywhere repeats
//! both steps on the next open; step 1 is idempotent and step 2 skips a batch
//! at or below the watermark.

use std::collections::HashMap;

use jiff::Timestamp;
use musubi_model::event::PatchObject;
use musubi_model::remote::MediaType;
use musubi_model::store::{
    CanonicalJson, DeliveryWrite, EntityProjection, Include, ItemView, Mutation, MutationOp,
    Occurrences, PlacementView, Pos, ProjectionWrite, ProvisionalItem, created_item,
    created_placement, reserved_key,
};
use musubi_model::{
    EntityId, EntityKind, MutationError, Raw, RemoteKey, StoreError, TenantId, TenantStore,
};
use serde_json::value::RawValue;

use crate::ingest::{self, Index};
use crate::{Codecs, overlay};

/// Mutations read and projected per transaction.
const BATCH: u32 = 256;

/// Projects every mutation above the stored watermark, in batches, and
/// publishes the position it passed. Returns the watermark.
pub(crate) fn project<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    overlay: &overlay::Tenant,
    index: Index,
) -> Result<Pos, StoreError> {
    loop {
        let ps = store.projection()?;
        let muts = store.unprojected(ps.projected, BATCH)?;
        let Some(through) = muts.last().map(|m| m.pos) else {
            // The outbox had every record up to `applied` before this read
            // and holds no mutation above the watermark.
            overlay.projected(ps.projected.max(ps.applied));
            return Ok(ps.projected);
        };
        let b = fold(store, tenant, &muts, index)?;
        let recomputed: Vec<Pos> = muts.iter().map(|m| m.pos).collect();
        store.insert_deliveries(&recomputed, &b.deliveries, &b.stale)?;
        let w = ProjectionWrite {
            through: Some(through),
            entities: b.entities,
            conflicts: b.conflicts,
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
/// tombstoned. Moves no watermark.
pub(crate) fn compensate<T: TenantStore>(
    store: &mut T,
    tenant: TenantId,
    entity: EntityId,
    decode: impl FnOnce(ItemView) -> Option<CanonicalJson>,
    overlay: &overlay::Tenant,
    index: Index,
) -> Result<(), StoreError> {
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
    for m in store.outstanding(entity)? {
        if m.pos > projected {
            break;
        }
        if let Err(err) = e.apply(m.op, &patch_of(&m)?) {
            tracing::warn!(%tenant, %entity, pos = m.pos.0, error = %err, "outstanding mutation no longer applies");
        }
    }
    e.rev = rev + 1;
    let (doc, rev) = (e.canonical.clone(), e.rev);
    let w = ProjectionWrite {
        through: None,
        entities: vec![e.into_projection(entity, index)?],
        conflicts: Vec::new(),
    };
    let mut st = overlay.lock();
    store.project(&w)?;
    st.rebase(entity, doc, rev);
    Ok(())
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
fn patch_of(m: &Mutation) -> Result<PatchObject, StoreError> {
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
    /// The entities of the stale mutations.
    pub conflicts: Vec<EntityId>,
}

/// Folds the mutations of a batch over their entities as `main.db` has them.
pub(crate) fn fold<T: TenantStore>(
    store: &T,
    tenant: TenantId,
    muts: &[Mutation],
    index: Index,
) -> Result<Batch, StoreError> {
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
                f.apply(m.op, &patch).map(|()| *slot = Some(f))
            }
            (MutationOp::Update | MutationOp::Delete, Some(f)) => f.apply(m.op, &patch),
            _ => Err(MutationError::UnsupportedField { fields: Vec::new() }),
        };
        match applied {
            Ok(()) => {
                let f = slot.as_ref().expect("applied");
                for p in &f.placements {
                    b.deliveries.push(DeliveryWrite {
                        mutation: m.pos,
                        placement: p.id,
                        remote_key: f
                            .created
                            .as_ref()
                            .filter(|c| c.placement == p.id)
                            .map(|c| c.key.clone()),
                    });
                }
            }
            // The entity changed under it since it was accepted (an ingest
            // deleted it or removed the patched part). It is projected as no
            // change and its deliveries are conflicts, which keep its key and
            // show on its placements.
            // shortcut: no `conflicts` row with the losing value yet; K7 writes it (plan 5.2).
            Err(e) => {
                tracing::warn!(%tenant, entity = %m.entity, pos = m.pos.0, error = %e, "accepted mutation no longer applies");
                b.stale.push(m.pos);
                b.conflicts.push(m.entity);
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
fn created(tenant: TenantId, m: &Mutation, collection: musubi_model::CollectionId) -> Fold {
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
// shortcut: the canonical JSON stands in for the provider encoding until K5/K6 add `CodecWrite::encode`; the echo replaces it.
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
            storage.set_outbox_writer(Arc::new(move |_, recomputed, d, stale| {
                w.lock().unwrap().insert_deliveries(recomputed, d, stale)
            }));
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
            let body = |op, base_rev, patch: serde_json::Value| Cmd {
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
                    placements: Vec::new(),
                    at,
                }
                .encode()
                .unwrap(),
            };
            let create = body(
                MutationOp::Create { collection },
                None,
                json!({"uid": "u1", "start": "2026-12-01T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"}),
            );
            let update = body(MutationOp::Update, Some(1), json!({"title": "renamed"}));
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
        )
        .unwrap();

        let crashed = Node::new("step1");
        {
            let mut t = crashed.storage.open(TENANT).unwrap();
            let muts = t.unprojected(Pos(0), BATCH).unwrap();
            let b = fold(&t, TENANT, &muts, index()).unwrap();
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
        )
        .unwrap();
        assert_eq!(crashed.result(), whole.result());
    }
}
