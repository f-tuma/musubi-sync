//! The outbox's deliveries through the applier's commands and projection
//! step 1 (docs/plan/phase3.md 4.1-4.3, K3), on a hand-made outbox: in phase 3
//! a recomputation never drops a placement by itself. The test holds the
//! outbox's one writer, as the applier does, and step 1 goes through it.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{TENANT, TempDir, all, collection, event, page, prune, storage, t};
use musubi_model::placement::Delivery;
use musubi_model::store::{
    AcceptBody, Answer, Cmd, CmdKind, ConflictRow, DeliveryState, DeliveryWrite, EntityProjection,
    Include, MutationOp, Occurrences, OutcomeBody, PlacementWrite, Pos, ProjectionWrite,
    ProvisionalItem, SentBody, Settled, StoredObject,
};
use musubi_model::{EntityId, EntityKind, ItemId, PlacementId, ReadId, RemoteKey, TenantStore};
use musubi_store_sqlite::outbox::{Outbox, OutboxStep};
use musubi_store_sqlite::{SqliteStorage, SqliteTenant};

const P1: PlacementId = PlacementId::from_u128(1);
const P2: PlacementId = PlacementId::from_u128(2);

/// An update of entity 1 delivered to `placements`.
fn accept(key: &str, placements: Vec<PlacementId>) -> Cmd {
    let body = AcceptBody {
        entity: EntityId::from_u128(1),
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(1),
        patch: serde_json::value::to_raw_value(&serde_json::json!({ "title": key })).unwrap(),
        edits: None,
        placements,
        at: t(0),
    };
    Cmd {
        tenant: TENANT,
        kind: CmdKind::Accept {
            idem_key: key.into(),
            request_hash: [0; 32],
        },
        body: body.encode().unwrap(),
    }
}

fn sent(mutation: Pos, placement: PlacementId) -> Cmd {
    let body = SentBody {
        mutation,
        placement,
        at: t(1),
        write: None,
    };
    Cmd {
        tenant: TENANT,
        kind: CmdKind::Sent,
        body: body.encode().unwrap(),
    }
}

fn outcome(mutation: Pos, placement: PlacementId, state: DeliveryState) -> Cmd {
    let body = OutcomeBody {
        mutation,
        placement,
        state,
        outcome: None,
    };
    Cmd {
        tenant: TENANT,
        kind: CmdKind::Outcome,
        body: body.encode().unwrap(),
    }
}

/// The outbox's one writer, as the applier holds it.
#[derive(Clone)]
struct Applier(Arc<Mutex<Outbox>>, PathBuf);

impl Applier {
    fn apply(&self, records: &[(Pos, &Cmd)]) -> Result<usize, musubi_model::StoreError> {
        self.0.lock().unwrap().apply(TENANT, records)
    }

    /// The state of the delivery of `m` to `p`, whatever it is.
    fn state(&self, m: Pos, p: PlacementId) -> DeliveryState {
        let s: String = rusqlite::Connection::open(&self.1)
            .unwrap()
            .query_row(
                "SELECT state FROM deliveries WHERE mutation = ?1 AND placement = ?2",
                rusqlite::params![m.0 as i64, p.to_bytes()],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_value(serde_json::Value::String(s)).unwrap()
    }
}

/// The storage with step 1 going through the test's applier, the tenant and
/// the applier.
fn open(dir: &TempDir) -> (SqliteStorage, SqliteTenant, Applier) {
    attach(storage(dir.path()), dir)
}

/// The tenant of `s`, with its outbox writer held as the applier holds it.
fn attach(s: SqliteStorage, dir: &TempDir) -> (SqliteStorage, SqliteTenant, Applier) {
    use musubi_model::Storage as _;
    let path = dir
        .path()
        .join("tenants")
        .join(TENANT.to_string())
        .join("outbox.db");
    let a = Applier(Arc::new(Mutex::new(Outbox::open(&path).unwrap())), path);
    let w = a.0.clone();
    s.set_outbox_writer(Arc::new(move |tenant, step| {
        assert_eq!(tenant, TENANT);
        w.lock().unwrap().step(step)
    }));
    let tenant = s.open(TENANT).unwrap();
    (s, tenant, a)
}

/// The state of every delivery of `m`, by placement.
fn states(tenant: &SqliteTenant, m: Pos) -> Vec<(PlacementId, DeliveryState)> {
    let mut v: Vec<_> = tenant
        .due_deliveries(100)
        .unwrap()
        .into_iter()
        .filter(|d| d.mutation == m)
        .map(|d| (d.placement, d.state))
        .collect();
    v.sort_by_key(|(p, _)| *p);
    v
}

fn watermark(tenant: &mut SqliteTenant, through: Pos) {
    tenant
        .project(&ProjectionWrite {
            through: Some(through),
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: Vec::new(),
        })
        .unwrap();
}

#[test]
fn sent_and_settled_deliveries_survive_recomputation() {
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let (m1, m2) = (Pos(1), Pos(2));
    let a1 = accept("a", vec![P1, P2]);
    let a2 = accept("b", vec![P1, P2]);
    let s1 = sent(m1, P1);
    let s2 = sent(m2, P1);
    let o2 = outcome(m2, P1, DeliveryState::Synced);
    let recs = [
        (m1, &a1),
        (m2, &a2),
        (Pos(3), &s1),
        (Pos(4), &s2),
        (Pos(5), &o2),
    ];
    assert_eq!(o.apply(&recs).unwrap(), 5);
    // A replay of the same records applies nothing.
    assert_eq!(o.apply(&recs).unwrap(), 0);
    watermark(&mut tenant, m2);
    assert_eq!(
        states(&tenant, m1),
        [(P1, DeliveryState::Sent), (P2, DeliveryState::Pending)]
    );
    assert_eq!(states(&tenant, m2), [(P2, DeliveryState::Pending)]);

    // The recomputation lists neither placement: the sent and the synced
    // delivery stay, the pending ones are cancelled.
    tenant.insert_deliveries(&[m1, m2], &[], &[]).unwrap();
    assert_eq!(states(&tenant, m1), [(P1, DeliveryState::Sent)]);
    assert!(states(&tenant, m2).is_empty());

    // Listing a delivery again does not revive or reset it.
    let again = [
        DeliveryWrite {
            mutation: m1,
            placement: P1,
            remote_key: None,
        },
        DeliveryWrite {
            mutation: m1,
            placement: P2,
            remote_key: None,
        },
    ];
    tenant.insert_deliveries(&[m1], &again, &[]).unwrap();
    assert_eq!(states(&tenant, m1), [(P1, DeliveryState::Sent)]);
    // A stale mutation's pending deliveries become conflicts and stay so.
    let stale = [DeliveryWrite {
        mutation: m1,
        placement: P2,
        remote_key: None,
    }];
    let m3 = Pos(6);
    let a3 = accept("c", vec![P2]);
    assert_eq!(o.apply(&[(m3, &a3)]).unwrap(), 1);
    let stale3 = [DeliveryWrite {
        mutation: m3,
        placement: P2,
        remote_key: None,
    }];
    for _ in 0..2 {
        tenant.insert_deliveries(&[m3], &stale3, &[m3]).unwrap();
        assert_eq!(o.state(m3, P2), DeliveryState::Conflict);
    }
    // A delivery apply did not create (phase 5's derived ones, risk R10) is
    // refused: the cancelled one counts as created, a new placement does not.
    tenant.insert_deliveries(&[m1], &stale, &[]).unwrap();
    let derived = [DeliveryWrite {
        mutation: m2,
        placement: PlacementId::from_u128(3),
        remote_key: None,
    }];
    let e = tenant.insert_deliveries(&[m2], &derived, &[]).unwrap_err();
    assert!(matches!(e, musubi_model::StoreError::Corrupt(_)), "{e}");
    assert!(states(&tenant, m2).is_empty());

    // An outcome of a settled delivery is overtaken: it applies and changes nothing.
    let late = outcome(m2, P1, DeliveryState::Failed);
    assert_eq!(o.apply(&[(Pos(7), &late)]).unwrap(), 1);
    assert_eq!(o.state(m2, P1), DeliveryState::Synced);
    // A record of a delivery the outbox does not have cannot be of this log.
    let stray = sent(m2, PlacementId::from_u128(9));
    assert!(o.apply(&[(Pos(8), &stray)]).is_err());
    // A delivery of a mutation the outbox does not have is not inserted.
    let ghost = DeliveryWrite {
        mutation: Pos(9),
        placement: P1,
        remote_key: None,
    };
    tenant.insert_deliveries(&[], &[ghost], &[]).unwrap();
    watermark(&mut tenant, Pos(9));
    assert!(states(&tenant, Pos(9)).is_empty());
}

/// An outcome with the JSON `o`.
fn outcome_with(m: Pos, state: DeliveryState, o: serde_json::Value) -> Cmd {
    let body = OutcomeBody {
        mutation: m,
        placement: P1,
        state,
        outcome: Some(serde_json::value::to_raw_value(&o).unwrap()),
    };
    Cmd {
        tenant: TENANT,
        kind: CmdKind::Outcome,
        body: body.encode().unwrap(),
    }
}

#[test]
fn stale_deliveries_follow_what_reached_the_provider() {
    use serde_json::json;
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let m: Vec<Pos> = (1..=5).map(Pos).collect();
    let acc: Vec<Cmd> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|k| accept(k, vec![P1]))
        .collect();
    let (s2, s3, s4, s5) = (
        sent(m[1], P1),
        sent(m[2], P1),
        sent(m[3], P1),
        sent(m[4], P1),
    );
    let scope = outcome_with(
        m[2],
        DeliveryState::Failed,
        json!({ "reason": "missing_scope" }),
    );
    let rejected = outcome_with(m[3], DeliveryState::Failed, json!({ "reason": "rejected" }));
    let ambiguous = json!({ "reason": "ambiguous", "candidates": ["x"] });
    let unsure = outcome_with(m[4], DeliveryState::Uncertain, ambiguous);
    let mut recs: Vec<(Pos, &Cmd)> = m.iter().copied().zip(acc.iter()).collect();
    for (i, c) in [&s2, &s3, &s4, &s5, &scope, &rejected, &unsure]
        .into_iter()
        .enumerate()
    {
        recs.push((Pos(6 + i as u64), c));
    }
    o.apply(&recs).unwrap();
    watermark(&mut tenant, Pos(5));
    // A failure a sign-in revives is still on its way; a rejection is not.
    let out: Vec<Pos> = tenant
        .outstanding(EntityId::from_u128(1))
        .unwrap()
        .iter()
        .map(|x| x.pos)
        .collect();
    assert_eq!(out, [m[0], m[1], m[2], m[4]]);

    tenant.insert_deliveries(&[], &[], &m).unwrap();
    // Nothing of these reached the provider: lost now.
    assert_eq!(o.state(m[0], P1), DeliveryState::Conflict);
    assert_eq!(o.state(m[2], P1), DeliveryState::Conflict);
    assert_eq!(o.state(m[3], P1), DeliveryState::Failed);
    // These may have: flagged, settled once resolved.
    let due = tenant.due_deliveries(10).unwrap();
    let flags: Vec<(Pos, DeliveryState, bool)> =
        due.iter().map(|d| (d.mutation, d.state, d.stale)).collect();
    assert_eq!(
        flags,
        [
            (m[1], DeliveryState::Sent, true),
            (m[4], DeliveryState::Uncertain, true)
        ]
    );
    // The flag keeps what the application needs of an uncertain delivery.
    let kept: String = rusqlite::Connection::open(&o.1)
        .unwrap()
        .query_row(
            "SELECT CAST(outcome AS TEXT) FROM deliveries WHERE mutation = 5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(kept["candidates"], json!(["x"]));
    // A `sent` one found ambiguous stays flagged; its settlement replaces the flag.
    let unsure = outcome_with(
        m[1],
        DeliveryState::Uncertain,
        json!({ "reason": "ambiguous" }),
    );
    let settled = outcome(m[1], P1, DeliveryState::Conflict);
    o.apply(&[(Pos(13), &unsure)]).unwrap();
    assert!(tenant.due_deliveries(10).unwrap().iter().all(|d| d.stale));
    o.apply(&[(Pos(14), &settled)]).unwrap();
    assert_eq!(o.state(m[1], P1), DeliveryState::Conflict);
}

#[test]
fn due_deliveries_stop_at_the_projection_watermark() {
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let (a1, a2) = (accept("a", vec![P1]), accept("b", vec![P2]));
    o.apply(&[(Pos(1), &a1), (Pos(2), &a2)]).unwrap();
    assert!(tenant.due_deliveries(100).unwrap().is_empty());
    watermark(&mut tenant, Pos(1));
    let due: Vec<Pos> = tenant
        .due_deliveries(100)
        .unwrap()
        .iter()
        .map(|d| d.mutation)
        .collect();
    assert_eq!(due, [Pos(1)]);
    // A projection at or below the watermark changes nothing.
    watermark(&mut tenant, Pos(1));
    assert_eq!(tenant.projection().unwrap().projected, Pos(1));
    watermark(&mut tenant, Pos(2));
    assert_eq!(tenant.due_deliveries(100).unwrap().len(), 2);
}

/// The delivery state machine of docs/plan/phase3.md 4.2, every edge: each
/// starting state is reached through records (`cancelled` through step 1),
/// then each record applies to a delivery of its own.
#[test]
fn delivery_transitions_follow_the_table() {
    use DeliveryState::*;
    #[derive(Clone, Copy, Debug)]
    enum Rec {
        Sent,
        Outcome(DeliveryState),
    }
    let records = [
        Rec::Sent,
        Rec::Outcome(Synced),
        Rec::Outcome(Conflict),
        Rec::Outcome(Failed),
        Rec::Outcome(Uncertain),
    ];
    // Per starting state, the state after each of `records`; `None`: the
    // record cannot be of this log (an outcome of an unsent delivery other
    // than `failed`) and is refused as corrupt.
    let s = Some;
    let table = [
        (Pending, [s(Sent), None, None, s(Failed), None]),
        (Sent, [Sent, Synced, Conflict, Failed, Uncertain].map(s)),
        (
            Uncertain,
            [Sent, Synced, Conflict, Failed, Uncertain].map(s),
        ),
        (Failed, [Sent, Failed, Failed, Failed, Failed].map(s)),
        (Synced, [s(Synced); 5]),
        (Conflict, [s(Conflict); 5]),
        (Cancelled, [s(Cancelled); 5]),
    ];
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let mut next = 0;
    let mut pos = || {
        next += 1;
        Pos(next)
    };
    let to = |m: Pos, r: Rec| match r {
        Rec::Sent => sent(m, P1),
        Rec::Outcome(s) => outcome(m, P1, s),
    };
    let mut cases = Vec::new();
    for (from, after) in table {
        for (r, want) in records.into_iter().zip(after) {
            let m = pos();
            o.apply(&[(m, &accept(&format!("k{}", m.0), vec![P1]))])
                .unwrap();
            let path: &[Rec] = match from {
                Pending | Cancelled => &[],
                Sent => &[Rec::Sent],
                Failed => &[Rec::Outcome(Failed)],
                s => &[Rec::Sent, Rec::Outcome(s)],
            };
            for &p in path {
                o.apply(&[(pos(), &to(m, p))]).unwrap();
            }
            if from == Cancelled {
                tenant.insert_deliveries(&[m], &[], &[]).unwrap();
            }
            assert_eq!(o.state(m, P1), from, "{from:?} reached");
            cases.push((m, from, r, want));
        }
    }
    for (m, from, r, want) in cases {
        let applied = o.apply(&[(pos(), &to(m, r))]);
        match want {
            Some(want) => {
                assert_eq!(applied.unwrap(), 1);
                assert_eq!(o.state(m, P1), want, "{r:?} from {from:?}");
            }
            None => {
                assert!(applied.is_err(), "{r:?} from {from:?} is refused");
                assert_eq!(o.state(m, P1), from, "a refused record moves nothing");
            }
        }
    }
    // An outcome state no delivery ends in cannot be of this log.
    let m = pos();
    o.apply(&[(m, &accept("bad", vec![P1]))]).unwrap();
    assert!(o.apply(&[(pos(), &outcome(m, P1, Pending))]).is_err());
}

/// An update of an entity without placements has nothing to deliver: it is
/// settled from the start and its key is freed after the window.
#[test]
fn an_update_without_placements_settles_at_once() {
    let dir = TempDir::new();
    let (_s, _tenant, o) = open(&dir);
    o.apply(&[(Pos(1), &accept("a", Vec::new()))]).unwrap();
    let mut w = o.0.lock().unwrap();
    assert!(w.idem_lookup("a").unwrap().is_some());
    assert_eq!(w.prune(t(1)).unwrap(), 1);
    assert!(w.idem_lookup("a").unwrap().is_none());
}

/// A projected create, `provisional` until the provider echoes it.
fn project_create(tenant: &mut SqliteTenant) -> (musubi_model::CollectionId, EntityId) {
    let col = collection(tenant, "cal");
    let entity = EntityId::from_u128(0xc0);
    let w = event("new", "ours", 0);
    tenant
        .project(&ProjectionWrite {
            through: Some(Pos(1)),
            entities: vec![EntityProjection {
                entity,
                kind: EntityKind::Event,
                rev: 1,
                canonical: w.canonical.clone(),
                occurrences: Occurrences::default(),
                created: Some(ProvisionalItem {
                    placement: PlacementId::from_u128(0xc1),
                    item: ItemId::from_u128(0xc2),
                    collection: col,
                    key: RemoteKey("new".into()),
                    raw: w.raw.clone(),
                    raw_hash: w.raw_hash,
                    schema_version: w.schema_version,
                    mapping_version: w.mapping_version,
                }),
            }],
            conflicts: Vec::new(),
            placements: Vec::new(),
        })
        .unwrap();
    (col, entity)
}

fn live(tenant: &SqliteTenant, e: EntityId) -> bool {
    let v = tenant.entity(e, Default::default()).unwrap().unwrap();
    !v.tombstone
}

/// A tombstoned entity stays while its live item refers to it (a delete the
/// provider has not confirmed), however old it is.
#[test]
fn prune_keeps_a_tombstone_a_live_item_refers_to() {
    let dir = TempDir::new();
    let (_s, mut tenant, _o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    tenant
        .project(&ProjectionWrite {
            through: Some(Pos(2)),
            entities: vec![EntityProjection {
                entity,
                kind: EntityKind::Event,
                rev: 2,
                canonical: None,
                occurrences: Occurrences::default(),
                created: None,
            }],
            conflicts: Vec::new(),
            placements: Vec::new(),
        })
        .unwrap();
    assert_eq!(prune(&mut tenant, all()).tombstones, 0);
    assert!(!live(&tenant, entity));

    // The provider confirms: placement, item and entity go together.
    let mut p = page(col, Vec::new());
    p.removals = vec![RemoteKey("new".into())];
    tenant.apply_page(&p).unwrap();
    assert_eq!(prune(&mut tenant, all()).tombstones, 3);
    let gone = tenant.entity(entity, Default::default()).unwrap();
    assert!(gone.is_none());
}

/// A full read that never saw the projected create (the provider has not
/// echoed it yet) does not tombstone it.
#[test]
fn a_full_read_keeps_a_provisional_item() {
    let dir = TempDir::new();
    let (_s, mut tenant, _o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    let mut p = page(col, Vec::new());
    p.read = Some(ReadId(1));
    p.last = true;
    tenant.apply_page(&p).unwrap();
    assert_eq!(tenant.unseen_count(col, ReadId(1)).unwrap(), 0);
    assert!(tenant.unseen(col, ReadId(1), None, 10).unwrap().is_empty());
    tenant.finish_full_read(col, ReadId(1)).unwrap();
    assert!(live(&tenant, entity), "the acknowledged create survives");
}

/// A create delivered while a full read runs, whose listing was taken
/// before the write, is not tombstoned when the read finishes.
#[test]
fn a_full_read_keeps_a_create_delivered_during_it() {
    let dir = TempDir::new();
    let (_s, mut tenant, _o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    let mut p = page(col, Vec::new());
    p.read = Some(ReadId(1));
    tenant.apply_page(&p).unwrap();
    let w = event("new", "ours", 0);
    let delivered = PlacementWrite {
        placement: PlacementId::from_u128(0xc1),
        stored: Some(StoredObject {
            key: RemoteKey("new".into()),
            validator: w.validator,
            raw: w.raw,
            schema_version: w.schema_version,
            mapping_version: w.mapping_version,
        }),
        gone: false,
        versions: None,
        delivered_hash: None,
        delivery: Some(Delivery::Synced),
        settled: Vec::new(),
    };
    tenant
        .project(&ProjectionWrite {
            through: None,
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: vec![delivered],
        })
        .unwrap();
    p.last = true;
    tenant.apply_page(&p).unwrap();
    assert_eq!(tenant.unseen_count(col, ReadId(1)).unwrap(), 0);
    tenant.finish_full_read(col, ReadId(1)).unwrap();
    assert!(live(&tenant, entity), "the delivered create survives");
}

/// The provider's echo of the create fills the provisional item in and
/// makes it the provider's: a re-decode sees it again.
#[test]
fn the_echo_clears_provisional() {
    let dir = TempDir::new();
    let (_s, mut tenant, _o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    let stale = |t: &SqliteTenant| {
        t.stale_items(EntityKind::Event, &[col], 99, 99, None, 10)
            .unwrap()
            .len()
    };
    assert_eq!(stale(&tenant), 0, "provisional items are not re-decoded");
    tenant
        .apply_page(&page(col, vec![event("new", "theirs", 0)]))
        .unwrap();
    assert_eq!(stale(&tenant), 1, "the echoed item is the provider's");
    assert!(live(&tenant, entity));
}

/// A conflict row of a projection is stored with the mutations it settles,
/// and its placement shows `conflict`, journalled.
#[test]
fn a_conflict_placement_is_journalled() {
    let dir = TempDir::new();
    let (_s, mut tenant, _o) = open(&dir);
    let (_col, entity) = project_create(&mut tenant);
    let inc = Include {
        placements: true,
        raw: false,
    };
    let placement = tenant.entity(entity, inc).unwrap().unwrap().placements[0].id;
    let before = tenant.head().unwrap();
    let row = ConflictRow {
        entity,
        placement: Some(placement),
        field: "title".into(),
        ours: Some(serde_json::value::to_raw_value("ours").unwrap()),
        theirs: Some(serde_json::value::to_raw_value("theirs").unwrap()),
        base: None,
        at: jiff::Timestamp::from_second(1).unwrap(),
        mutations: vec![Pos(1), Pos(2)],
    };
    let w = ProjectionWrite {
        through: Some(Pos(2)),
        entities: Vec::new(),
        conflicts: vec![row],
        placements: Vec::new(),
    };
    let after = tenant.project(&w).unwrap();
    assert!(after > before, "the conflict has a journal entry");
    let v = tenant.entity(entity, inc).unwrap().unwrap();
    assert_eq!(v.placements[0].delivery, Delivery::Conflict);
    let rows = tenant.conflicts(entity).unwrap();
    assert_eq!(rows.len(), 1);
    let (id, row) = &rows[0];
    assert_eq!(
        (row.field.as_str(), row.ours.as_ref().map(|v| v.get())),
        ("title", Some("\"ours\""))
    );
    assert!(row.base.is_none());
    assert_eq!(row.mutations, [Pos(1), Pos(2)]);
    assert_eq!(
        tenant.conflicted(&[Pos(3), Pos(2), Pos(1)]).unwrap(),
        [Pos(2), Pos(1)]
    );
    // Resolved once: then closed, and no longer listed.
    assert!(matches!(tenant.conflict(*id).unwrap(), Some((_, false))));
    assert!(tenant.resolve_conflict(*id).unwrap());
    assert!(!tenant.resolve_conflict(*id).unwrap());
    assert!(matches!(tenant.conflict(*id).unwrap(), Some((_, true))));
    assert!(tenant.conflicts(entity).unwrap().is_empty());
    assert_eq!(
        tenant.conflicted(&[Pos(1)]).unwrap(),
        [Pos(1)],
        "resolved too"
    );
    assert!(tenant.conflict(id + 1).unwrap().is_none());
}

/// The storage and the applier may both create the first outbox of a tenant
/// from before phase 3: both succeed (a new file switched to WAL in place would
/// fail the other with `Busy`) and leave nothing but the outbox behind.
#[test]
fn concurrent_creations_of_an_outbox() {
    let d = TempDir::new();
    for i in 0..200 {
        let dir = d.path().join(i.to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("outbox.db");
        let go = Arc::new(std::sync::Barrier::new(2));
        let creations: Vec<_> = (0..2)
            .map(|_| {
                let (path, go) = (path.clone(), go.clone());
                std::thread::spawn(move || {
                    go.wait();
                    Outbox::create(&path).map(drop)
                })
            })
            .collect();
        for o in creations {
            o.join().unwrap().unwrap();
        }
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with("outbox.db"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(Outbox::read_meta(&path).unwrap(), Default::default());
    }
}

/// Every row of every table of the tenant's `main.db`, by table name.
fn main_rows(dir: &TempDir) -> Vec<(String, Vec<Vec<rusqlite::types::Value>>)> {
    let path = dir
        .path()
        .join("tenants")
        .join(TENANT.to_string())
        .join("main.db");
    let c = rusqlite::Connection::open(path).unwrap();
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    names
        .into_iter()
        .map(|t| {
            let mut q = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let n = q.column_count();
            let mut rows: Vec<Vec<rusqlite::types::Value>> = q
                .query_map([], |r| (0..n).map(|i| r.get(i)).collect())
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
            (t, rows)
        })
        .collect()
}

/// Leaves a `MAIN_V4` `main.db` in `dir`, checkpointed and closed, with an
/// entity, its placement, occurrences, journal and an open conflict on
/// `title`. Returns its path and the entity.
fn main_v4_file(dir: &TempDir) -> (PathBuf, EntityId) {
    let entity = {
        let (_s, mut tenant, _o) = open(dir);
        let (col, entity) = project_create(&mut tenant);
        tenant
            .apply_page(&page(col, vec![event("e", "1", 1)]))
            .unwrap();
        tenant.set_push_resource(col, "res").unwrap();
        tenant
            .project(&ProjectionWrite {
                through: Some(Pos(2)),
                entities: Vec::new(),
                conflicts: vec![conflict(entity, "title", vec![Pos(2)])],
                placements: Vec::new(),
            })
            .unwrap();
        entity
    };
    let path = dir
        .path()
        .join("tenants")
        .join(TENANT.to_string())
        .join("main.db");
    // The `MAIN_V4` file: no `conflict_mutations`, no item versions, no
    // deliveries `main.db` ends, no pending exceptions, schema 4.
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(
        "DROP TABLE refused_deliveries;
         DROP TABLE pending_exceptions;
         DROP TABLE settled_deliveries;
         DROP INDEX items_check;
         ALTER TABLE items DROP COLUMN check_at;
         ALTER TABLE items DROP COLUMN versions;
         DROP TABLE conflict_mutations;
         UPDATE meta SET v = 4 WHERE k = 'schema';",
    )
    .unwrap();
    let busy: i64 = c
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(busy, 0);
    (path, entity)
}

/// docs/plan/phase3.md R10: a `MAIN_V4` file with an entity, its placement,
/// occurrences, journal and an open conflict migrates to `MAIN_V9` on open
/// and keeps every row; the old conflict names no mutation, and a new
/// conflict stores and reports the mutations it settles.
#[test]
fn main_v4_file_with_a_conflict_migrates_to_v9() {
    let dir = TempDir::new();
    let (_path, entity) = main_v4_file(&dir);
    let mut v4 = main_rows(&dir);
    for (t, rows) in &v4 {
        assert!(!rows.is_empty() || t == "sqlite_sequence", "{t} has data");
    }

    let (_s, mut tenant, _o) = attach(SqliteStorage::new(dir.path(), 8).unwrap(), &dir);
    let old = tenant.conflicts(entity).unwrap();
    let mut v9 = main_rows(&dir);
    for new in [
        "conflict_mutations",
        "settled_deliveries",
        "pending_exceptions",
        "refused_deliveries",
    ] {
        let (t, rows) = v9.remove(v9.iter().position(|(t, _)| t == new).unwrap());
        assert!(rows.is_empty(), "{t}: the migration names no mutation");
    }
    for (t, rows) in &mut v4 {
        if t == "meta" {
            for r in rows
                .iter_mut()
                .filter(|r| r[0] == "schema".to_owned().into())
            {
                r[1] = 9.into();
            }
        }
        if t == "items" {
            // `versions` and `check_at`.
            for r in rows.iter_mut() {
                r.extend([rusqlite::types::Value::Null, rusqlite::types::Value::Null]);
            }
        }
    }
    assert_eq!(v9, v4, "migration keeps every row");

    assert_eq!(old.len(), 1);
    assert_eq!(old[0].1.field, "title");
    assert!(old[0].1.mutations.is_empty());
    assert!(tenant.conflicted(&[Pos(2)]).unwrap().is_empty());

    tenant
        .project(&ProjectionWrite {
            through: Some(Pos(3)),
            entities: Vec::new(),
            conflicts: vec![conflict(entity, "location", vec![Pos(3)])],
            placements: Vec::new(),
        })
        .unwrap();
    let rows = tenant.conflicts(entity).unwrap();
    let fields: Vec<_> = rows
        .iter()
        .map(|(_, r)| (r.field.as_str(), r.mutations.clone()))
        .collect();
    assert_eq!(fields, [("title", vec![]), ("location", vec![Pos(3)])]);
    assert_eq!(tenant.conflicted(&[Pos(2), Pos(3)]).unwrap(), [Pos(3)]);
    assert!(tenant.resolve_conflict(old[0].0).unwrap());
    assert_eq!(tenant.conflicts(entity).unwrap().len(), 1);
}

/// A file stamped `MAIN_V4` on which the `MAIN_V5` step fails half-way (it
/// already holds an index named `conflict_mutations_conflict`, so the table
/// is created and its index is not) is an error on every open, not a file
/// adopted half-migrated: the step rolls back, and the file keeps schema 4,
/// every row and no `conflict_mutations`.
#[test]
fn main_v4_file_that_fails_the_v5_step_is_refused_and_stays_v4() {
    use musubi_model::Storage as _;
    let dir = TempDir::new();
    let (path, _entity) = main_v4_file(&dir);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE INDEX conflict_mutations_conflict ON conflicts(at);")
        .unwrap();
    let before = main_rows(&dir);
    assert!(before.iter().all(|(t, _)| t != "conflict_mutations"));

    let s = SqliteStorage::new(dir.path(), 8).unwrap();
    for _ in 0..2 {
        let err = s.open(TENANT).err().expect("a damaged file opens");
        assert!(
            matches!(err, musubi_model::error::StoreError::Backend(_)),
            "{err:?}"
        );
    }
    assert_eq!(main_rows(&dir), before, "nothing of the migration stays");
}

/// A `MAIN_V4` file cut off in the middle is an error on open, never a
/// tenant that starts empty: the bytes that are left stay as they were and
/// no new file appears beside them.
#[test]
fn truncated_main_v4_file_is_an_error_and_stays_untouched() {
    use musubi_model::Storage as _;
    let dir = TempDir::new();
    let (path, _entity) = main_v4_file(&dir);
    let whole = std::fs::read(&path).unwrap();
    let wal = path.with_extension("db-wal");
    assert_eq!(std::fs::metadata(&wal).map_or(0, |m| m.len()), 0);
    let _ = std::fs::remove_file(&wal);
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
    let cut = &whole[..whole.len() / 2];
    std::fs::write(&path, cut).unwrap();

    let s = SqliteStorage::new(dir.path(), 8).unwrap();
    let err = s.open(TENANT).err().expect("a truncated file opens");
    assert!(
        matches!(err, musubi_model::error::StoreError::Backend(_)),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), cut, "file untouched");
    assert_eq!(std::fs::metadata(&wal).map_or(0, |m| m.len()), 0);
}

/// A conflict of every placement of `entity` on `field`, settling `mutations`.
fn conflict(entity: EntityId, field: &str, mutations: Vec<Pos>) -> ConflictRow {
    ConflictRow {
        entity,
        placement: None,
        field: field.into(),
        ours: Some(serde_json::value::to_raw_value("ours").unwrap()),
        theirs: None,
        base: None,
        at: t(1),
        mutations,
    }
}

/// A final outcome with its reason.
fn failed(mutation: Pos, placement: PlacementId, reason: &str) -> Cmd {
    let o = serde_json::json!({ "reason": reason });
    let body = OutcomeBody {
        mutation,
        placement,
        state: DeliveryState::Failed,
        outcome: Some(serde_json::value::to_raw_value(&o).unwrap()),
    };
    Cmd {
        tenant: TENANT,
        kind: CmdKind::Outcome,
        body: body.encode().unwrap(),
    }
}

/// A revival that fails for good without a send is no longer revivable.
#[test]
fn a_later_failure_gives_the_reason() {
    let dir = TempDir::new();
    let (_s, tenant, o) = open(&dir);
    o.apply(&[
        (Pos(1), &accept("a", vec![P1])),
        (Pos(2), &failed(Pos(1), P1, "reauth_required")),
    ])
    .unwrap();
    let revivable = || tenant.revivable().unwrap().len();
    assert_eq!(revivable(), 1);
    o.apply(&[(Pos(3), &failed(Pos(1), P1, "placement_gone"))])
        .unwrap();
    assert_eq!(revivable(), 0);
    assert_eq!(o.state(Pos(1), P1), DeliveryState::Failed);
}

/// Mutations that ended in a conflict or a final failure go after the
/// retention, counted from the last end however old the write is, unless one of
/// their deliveries may still be sent. Those that ended well are the accept
/// log's.
#[test]
fn prune_removes_mutations_that_ended_badly() {
    use DeliveryState::*;
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let both = || vec![P1, P2];
    let cases: Vec<(&str, Vec<PlacementId>, Vec<Cmd>, bool)> = vec![
        (
            "conflict",
            vec![P1],
            vec![outcome(Pos(1), P1, Conflict)],
            true,
        ),
        (
            "final",
            vec![P1],
            vec![failed(Pos(2), P1, "rejected")],
            true,
        ),
        (
            "no reason",
            vec![P1],
            vec![outcome(Pos(3), P1, Failed)],
            true,
        ),
        (
            "sign-in",
            vec![P1],
            vec![failed(Pos(4), P1, "reauth_required")],
            false,
        ),
        (
            "consent",
            vec![P1],
            vec![failed(Pos(5), P1, "missing_scope")],
            false,
        ),
        ("synced", vec![P1], vec![outcome(Pos(6), P1, Synced)], false),
        (
            "uncertain",
            vec![P1],
            vec![outcome(Pos(7), P1, Uncertain)],
            false,
        ),
        ("half", both(), vec![outcome(Pos(8), P1, Conflict)], false),
        (
            "half revivable",
            both(),
            vec![
                outcome(Pos(9), P1, Conflict),
                failed(Pos(9), P2, "missing_scope"),
            ],
            false,
        ),
        (
            "half synced",
            both(),
            vec![
                outcome(Pos(10), P1, Synced),
                failed(Pos(10), P2, "rejected"),
            ],
            true,
        ),
    ];
    let start = jiff::Timestamp::now();
    let mut next = cases.len() as u64;
    for (i, (key, placements, ..)) in cases.iter().enumerate() {
        o.apply(&[(Pos(i as u64 + 1), &accept(key, placements.clone()))])
            .unwrap();
    }
    for (i, (_, placements, ends, _)) in cases.iter().enumerate() {
        let m = Pos(i as u64 + 1);
        for (p, end) in placements.iter().zip(ends) {
            for c in [&sent(m, *p), end] {
                next += 1;
                o.apply(&[(Pos(next), c)]).unwrap();
            }
        }
    }
    let left = |o: &Applier| -> Vec<&str> {
        let w = o.0.lock().unwrap();
        let has = |k: &&str| w.idem_lookup(k).unwrap().is_some();
        cases.iter().map(|c| c.0).filter(has).collect()
    };
    // Accepted and sent long before the cut, ended after it.
    assert_eq!(prune(&mut tenant, start).mutations, 0);
    assert_eq!(left(&o).len(), cases.len());

    let gone = cases.iter().filter(|c| c.3).count() as u64;
    assert_eq!(prune(&mut tenant, all()).mutations, gone);
    let kept: Vec<&str> = cases.iter().filter(|c| !c.3).map(|c| c.0).collect();
    assert_eq!(left(&o), kept);
    assert_eq!(prune(&mut tenant, all()).mutations, 0);
}

/// A write that never reached the provider and was lost or cancelled by a
/// merge ends then: it stays for the retention from there.
#[test]
fn prune_counts_from_the_end_a_merge_gave() {
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    o.apply(&[
        (Pos(1), &accept("lost", vec![P1, P2])),
        (Pos(2), &accept("half", vec![P1, P2])),
        (Pos(3), &sent(Pos(2), P1)),
        (Pos(4), &outcome(Pos(2), P1, DeliveryState::Conflict)),
    ])
    .unwrap();
    let start = jiff::Timestamp::now();
    o.0.lock()
        .unwrap()
        .step(OutboxStep::Deliveries {
            recomputed: vec![Pos(2)],
            deliveries: vec![],
            stale: vec![Pos(1)],
        })
        .unwrap();
    assert_eq!(o.state(Pos(1), P1), DeliveryState::Conflict);
    assert_eq!(o.state(Pos(2), P2), DeliveryState::Cancelled);
    assert_eq!(prune(&mut tenant, start).mutations, 0);
    assert_eq!(prune(&mut tenant, all()).mutations, 2);
}

/// A resolved conflict goes with its links after the retention once its
/// mutations are settled; an open one stays, also without its entity.
#[test]
fn prune_removes_resolved_conflicts() {
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    for m in [1, 2, 3] {
        o.apply(&[(Pos(m), &accept(&format!("k{m}"), vec![P1]))])
            .unwrap();
    }
    let lost = |at: u64, m: Pos| {
        let end = outcome(m, P1, DeliveryState::Conflict);
        o.apply(&[(Pos(at), &sent(m, P1)), (Pos(at + 1), &end)])
            .unwrap();
    };
    lost(4, Pos(1));
    let conflicts = [("settled", 1), ("waiting", 2), ("open", 1)];
    tenant
        .project(&ProjectionWrite {
            through: Some(Pos(3)),
            entities: Vec::new(),
            conflicts: conflicts
                .iter()
                .map(|(f, m)| conflict(entity, f, vec![Pos(*m)]))
                .collect(),
            placements: Vec::new(),
        })
        .unwrap();
    let ids: Vec<u64> = tenant
        .conflicts(entity)
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    let before = jiff::Timestamp::now();
    assert!(tenant.resolve_conflict(ids[0]).unwrap());
    assert!(tenant.resolve_conflict(ids[1]).unwrap());
    let mut p = page(col, Vec::new());
    p.removals = vec![RemoteKey("new".into())];
    tenant.apply_page(&p).unwrap();
    let left = |tenant: &SqliteTenant| -> Vec<&str> {
        let has = |i: &usize| tenant.conflict(ids[*i]).unwrap().is_some();
        (0..3).filter(has).map(|i| conflicts[i].0).collect()
    };

    assert_eq!(prune(&mut tenant, before).conflicts, 0, "resolved since");
    assert_eq!(prune(&mut tenant, all()).conflicts, 1);
    assert_eq!(left(&tenant), ["waiting", "open"]);
    assert_eq!(tenant.conflicted(&[Pos(2)]).unwrap(), [Pos(2)]);

    lost(6, Pos(2));
    assert_eq!(prune(&mut tenant, all()).conflicts, 1);
    assert_eq!(left(&tenant), ["open"]);
    assert_eq!(tenant.conflicted(&[Pos(1), Pos(2)]).unwrap(), [Pos(1)]);
    // `accept` is of entity 1: nothing holds this one.
    assert!(tenant.entity(entity, Include::default()).unwrap().is_none());
    assert_eq!(tenant.conflicts(entity).unwrap().len(), 1);
}

/// How long one prune step holds the tenant's writer: 100k items written
/// twice, half of them deleted, 20k resolved conflicts of 20k ended mutations.
/// Prints the longest step of each stage; set `TMPDIR` to a real disk.
#[test]
#[ignore = "benchmark: run on demand in release, prints the times"]
fn prune_hold_of_100k_items() {
    const ITEMS: usize = 100_000;
    const LOST: u64 = 20_000;
    let dir = TempDir::new();
    let (_s, mut tenant, o) = open(&dir);
    let (col, entity) = project_create(&mut tenant);
    let names: Vec<String> = (0..ITEMS).map(|i| format!("k{i}")).collect();
    for v in ["1", "2"] {
        for c in names.chunks(1000) {
            let items = c.iter().map(|k| event(k, v, 0)).collect();
            tenant.apply_page(&page(col, items)).unwrap();
        }
    }
    for c in names[..ITEMS / 2].chunks(1000) {
        let mut p = page(col, Vec::new());
        p.removals = c.iter().map(|k| RemoteKey(k.clone())).collect();
        tenant.apply_page(&p).unwrap();
    }
    let mut records = Vec::new();
    for m in 1..=LOST {
        records.push((Pos(m), accept(&format!("m{m}"), vec![P1])));
    }
    for m in 1..=LOST {
        let at = LOST + 2 * m;
        records.push((Pos(at - 1), sent(Pos(m), P1)));
        records.push((Pos(at), outcome(Pos(m), P1, DeliveryState::Conflict)));
    }
    let records: Vec<(Pos, &Cmd)> = records.iter().map(|(p, c)| (*p, c)).collect();
    for c in records.chunks(1000) {
        o.apply(c).unwrap();
    }
    let rows = (1..=LOST).map(|m| conflict(entity, "title", vec![Pos(m)]));
    tenant
        .project(&ProjectionWrite {
            through: Some(Pos(LOST)),
            entities: Vec::new(),
            conflicts: rows.collect(),
            placements: Vec::new(),
        })
        .unwrap();
    rusqlite::Connection::open(dir.path().join(format!("tenants/{TENANT}/main.db")))
        .unwrap()
        .execute("UPDATE conflicts SET resolved = at", [])
        .unwrap();

    for run in ["full", "no-op"] {
        let mut stages: Vec<(_, u32, std::time::Duration)> = Vec::new();
        let mut total = musubi_model::store::PruneInfo::default();
        let mut next = Some(musubi_model::store::PruneStep::default());
        let cut = all();
        while let Some(step) = next {
            let t0 = std::time::Instant::now();
            let info = tenant.prune(cut, step).unwrap();
            let took = t0.elapsed();
            match stages.last_mut().filter(|s| s.0 == step.stage) {
                Some(s) => (s.1, s.2) = (s.1 + 1, s.2.max(took)),
                None => stages.push((step.stage, 1, took)),
            }
            total = total.and(info);
            next = info.next;
        }
        println!("{run}: {total:?}");
        for (stage, steps, longest) in stages {
            println!("  {stage:?}: {steps} steps, longest {longest:.1?}");
        }
    }
}

/// What a mutation changed of its patch is stored with it. A record without
/// it (an older version, or a patch that is all change) has none, and one
/// that cannot be read is an error, never "all of it".
#[test]
fn a_mutation_keeps_its_edits() {
    let dir = TempDir::new();
    let (_s, tenant, o) = open(&dir);
    let with = |edits: Option<Vec<String>>| {
        let mut cmd = accept("k", vec![P1]);
        let mut body = AcceptBody::decode(&cmd.body).unwrap();
        body.edits = edits;
        cmd.body = body.encode().unwrap();
        cmd
    };
    let some = Some(vec!["emails/1/pref".to_owned(), "emails/-".to_owned()]);
    let (mut a, mut b, mut c) = (with(some.clone()), with(None), with(Some(Vec::new())));
    for (i, x) in [&mut a, &mut b, &mut c].into_iter().enumerate() {
        x.kind = CmdKind::Accept {
            idem_key: format!("k{i}"),
            request_hash: [0; 32],
        };
    }
    assert!(!String::from_utf8_lossy(&b.body).contains("edits"));
    o.apply(&[(Pos(1), &a), (Pos(2), &b), (Pos(3), &c)])
        .unwrap();
    let edits = |p| tenant.mutation(Pos(p)).unwrap().unwrap().edits;
    assert_eq!(edits(1), some);
    assert_eq!(edits(2), None);
    assert_eq!(edits(3), Some(Vec::new()));

    rusqlite::Connection::open(&o.1)
        .unwrap()
        .execute("UPDATE mutations SET edits = '{' WHERE pos = 1", [])
        .unwrap();
    let r = tenant.mutation(Pos(1));
    assert!(
        matches!(&r, Err(musubi_model::StoreError::Corrupt(m)) if m.contains("edits")),
        "{r:?}"
    );
}

/// Commits the provider's answer to the `Sent` of `m` to `p` made at `at`.
fn confirm(tenant: &mut SqliteTenant, m: Pos, p: PlacementId, at: i64) {
    let w = PlacementWrite {
        placement: p,
        stored: None,
        gone: false,
        versions: None,
        delivered_hash: None,
        delivery: None,
        settled: vec![Settled {
            mutation: m,
            answer: Answer::Applied { sent_at: t(at) },
        }],
    };
    tenant
        .project(&ProjectionWrite {
            through: None,
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: vec![w],
        })
        .unwrap();
}

/// The deliveries only `main.db` has the end of.
fn unrecorded(s: &SqliteTenant) -> Vec<(Pos, PlacementId)> {
    let rows = s.unrecorded().unwrap();
    rows.iter().map(|d| (d.mutation, d.placement)).collect()
}

/// The mutations of `settled_deliveries`.
fn markers(dir: &TempDir) -> Vec<i64> {
    let path = (dir.path().join("tenants"))
        .join(TENANT.to_string())
        .join("main.db");
    let c = rusqlite::Connection::open(path).unwrap();
    let mut st = c
        .prepare("SELECT mutation FROM settled_deliveries ORDER BY mutation")
        .unwrap();
    let rows = st.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// What `main.db` holds of a delivery whose outcome the outbox does not have
/// ends it for every read, and only for the send the provider answered: not
/// for another send of it, nor while the outbox has none. It stays until the
/// outbox needs it no more.
#[test]
fn main_db_ends_only_the_send_it_names() {
    let dir = TempDir::new();
    let (_s, mut tenant, applier) = open(&dir);
    project_create(&mut tenant);
    let p = PlacementId::from_u128(0xc1);
    for m in 1..=4 {
        let a = accept(&format!("k{m}"), vec![p]);
        applier.apply(&[(Pos(m), &a)]).unwrap();
    }
    watermark(&mut tenant, Pos(4));
    // 1: this send. 2: an earlier one. 3: its `Sent` is not in the outbox.
    applier
        .apply(&[(Pos(5), &sent(Pos(1), p)), (Pos(6), &sent(Pos(2), p))])
        .unwrap();
    confirm(&mut tenant, Pos(1), p, 1);
    confirm(&mut tenant, Pos(2), p, 0);
    confirm(&mut tenant, Pos(3), p, 1);

    let due = |s: &SqliteTenant| -> Vec<(u64, DeliveryState)> {
        let rows = s.due_deliveries(100).unwrap();
        rows.iter().map(|d| (d.mutation.0, d.state)).collect()
    };
    use DeliveryState::{Pending, Sent, Synced};
    assert_eq!(due(&tenant), [(2, Sent), (3, Pending), (4, Pending)]);
    assert_eq!(unrecorded(&tenant), [(Pos(1), p)]);
    assert_eq!(tenant.deliveries_of(Pos(1)).unwrap()[0].state, Synced);
    assert_eq!(applier.state(Pos(1), p), Sent);
    let of_kind = tenant.sent_deliveries(EntityKind::Event).unwrap();
    assert_eq!(of_kind.len(), 1, "{of_kind:?}");
    assert_eq!(of_kind[0].mutation, Pos(2));
    let outstanding = tenant.outstanding(EntityId::from_u128(1)).unwrap();
    let outstanding: Vec<u64> = outstanding.iter().map(|m| m.pos.0).collect();
    assert_eq!(outstanding, [2, 3, 4]);

    // The replay brings the `Sent` of 3 and the outcome of 1.
    let done = outcome(Pos(1), p, Synced);
    applier
        .apply(&[(Pos(7), &sent(Pos(3), p)), (Pos(8), &done)])
        .unwrap();
    assert_eq!(due(&tenant), [(2, Sent), (4, Pending)]);
    assert_eq!(unrecorded(&tenant), [(Pos(3), p)]);
    assert_eq!(markers(&dir), [1, 2, 3]);
    // The next one written removes what the outbox has.
    applier.apply(&[(Pos(9), &sent(Pos(4), p))]).unwrap();
    confirm(&mut tenant, Pos(4), p, 1);
    assert_eq!(markers(&dir), [2, 3, 4]);
    assert_eq!(due(&tenant), [(2, Sent)]);
}

/// An answer that arrived for a send the outbox has since ended otherwise, or
/// is no longer sure of, does not change what the outbox says: only a delivery
/// still `sent` waits for it.
#[test]
fn main_db_ends_no_delivery_the_outbox_moved_on_from() {
    use DeliveryState::{Failed, Uncertain};
    let dir = TempDir::new();
    let (_s, mut tenant, applier) = open(&dir);
    project_create(&mut tenant);
    let p = PlacementId::from_u128(0xc1);
    let ended = [
        outcome(Pos(1), p, Uncertain),
        failed(Pos(2), p, "invalid"),
        outcome(Pos(3), p, DeliveryState::Conflict),
    ];
    for m in 1..=3 {
        let a = accept(&format!("k{m}"), vec![p]);
        applier.apply(&[(Pos(m), &a)]).unwrap();
    }
    for (m, end) in (1..=3).zip(&ended) {
        let at = 2 + 2 * m;
        applier
            .apply(&[(Pos(at), &sent(Pos(m), p)), (Pos(at + 1), end)])
            .unwrap();
    }
    watermark(&mut tenant, Pos(3));
    for m in 1..=3 {
        confirm(&mut tenant, Pos(m), p, 1);
    }
    let want = [Uncertain, Failed, DeliveryState::Conflict];
    for (m, state) in (1..).map(Pos).zip(want) {
        assert_eq!(applier.state(m, p), state);
        assert_eq!(tenant.deliveries_of(m).unwrap()[0].state, state);
    }
    let due = tenant.due_deliveries(100).unwrap();
    let due: Vec<_> = due.iter().map(|d| (d.mutation, d.state)).collect();
    assert_eq!(due, [(Pos(1), Uncertain)]);
    assert_eq!(unrecorded(&tenant), []);
}

/// A refusal in `main.db` ends its delivery for every read whatever the outbox
/// has of it: never sent, sent, or failed for a reason a login revives. It
/// stays until the outbox has that end.
#[test]
fn main_db_ends_a_refused_delivery() {
    use serde_json::json;
    let dir = TempDir::new();
    let (_s, mut tenant, applier) = open(&dir);
    project_create(&mut tenant);
    let p = PlacementId::from_u128(0xc1);
    for m in 1..=3 {
        let a = accept(&format!("k{m}"), vec![p]);
        applier.apply(&[(Pos(m), &a)]).unwrap();
    }
    watermark(&mut tenant, Pos(3));
    let failed = |m: u64, reason: &str| {
        let body = OutcomeBody {
            mutation: Pos(m),
            placement: p,
            state: DeliveryState::Failed,
            outcome: Some(serde_json::value::to_raw_value(&json!({ "reason": reason })).unwrap()),
        };
        Cmd {
            tenant: TENANT,
            kind: CmdKind::Outcome,
            body: body.encode().unwrap(),
        }
    };
    applier
        .apply(&[
            (Pos(4), &sent(Pos(2), p)),
            (Pos(5), &failed(3, "reauth_required")),
        ])
        .unwrap();
    assert_eq!(tenant.revivable().unwrap().len(), 1);

    let refusal = r#"{"reason":"rejected"}"#;
    let refuse = |tenant: &mut SqliteTenant, ms: &[u64]| {
        let settled = ms.iter().map(|m| Settled {
            mutation: Pos(*m),
            answer: Answer::Refused {
                outcome: refusal.into(),
            },
        });
        let w = PlacementWrite {
            placement: p,
            stored: None,
            gone: false,
            versions: None,
            delivered_hash: None,
            delivery: None,
            settled: settled.collect(),
        };
        let w = ProjectionWrite {
            through: None,
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: vec![w],
        };
        tenant.project(&w).unwrap();
    };
    refuse(&mut tenant, &[1, 2, 3]);
    let ended = |s: &SqliteTenant| {
        assert_eq!(s.due_deliveries(100).unwrap(), []);
        assert_eq!(s.revivable().unwrap(), []);
        assert_eq!(s.sent_deliveries(EntityKind::Event).unwrap(), []);
        assert!(s.outstanding(EntityId::from_u128(1)).unwrap().is_empty());
        for m in 1..=3 {
            let d = s.deliveries_of(Pos(m)).unwrap().remove(0);
            assert_eq!(d.state, DeliveryState::Failed);
            assert_eq!(d.outcome.as_deref(), Some(refusal));
        }
    };
    ended(&tenant);
    assert_eq!(unrecorded(&tenant), [(Pos(1), p), (Pos(2), p), (Pos(3), p)]);

    let marks = || -> i64 {
        let tenant = dir.path().join("tenants").join(TENANT.to_string());
        let c = rusqlite::Connection::open(tenant.join("main.db")).unwrap();
        c.query_row("SELECT count(*) FROM refused_deliveries", [], |r| r.get(0))
            .unwrap()
    };
    // The outcome of the first alone: the others still wait.
    applier.apply(&[(Pos(6), &failed(1, "rejected"))]).unwrap();
    refuse(&mut tenant, &[2]);
    assert_eq!(marks(), 2);
    ended(&tenant);
    applier
        .apply(&[
            (Pos(7), &failed(2, "rejected")),
            (Pos(8), &failed(3, "rejected")),
        ])
        .unwrap();
    assert_eq!(unrecorded(&tenant), []);
    confirm(&mut tenant, Pos(1), p, 1);
    assert_eq!(marks(), 0);
    ended(&tenant);
}
