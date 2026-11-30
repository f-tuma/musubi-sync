// Accepting mutations, projection, replay and reading one's own writes
// (docs/plan/phase3.md ch. 4, K3). The log is a list here: a record reaches
// `outbox.db` only when a test applies it (the applier "held"), and the engine
// projects only when a test cues it (the applier's `on_applied`).

use musubi_engine::{EngineError, Proposal, Submitted};
use musubi_model::MutationError;
use musubi_model::placement::Delivery;
use musubi_model::store::{
    Cmd, CmdKind, DeliveryState, EntityView, Include, MutationOp, OutcomeBody, Pos, SentBody,
};

/// The accept log of one tenant: records in position order.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(Pos, Cmd)>>>);

impl Log {
    /// A submit function for [`Engine::accept`]: takes the body and appends.
    fn submit(
        &self,
    ) -> impl FnOnce(musubi_engine::Body<'_>) -> Result<Submitted<EngineError>, EngineError>
    + Send
    + 'static {
        let log = self.0.clone();
        move |body| {
            let body = body()?;
            let mut l = log.lock().unwrap();
            let pos = Pos(l.len() as u64 + 1);
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Accept {
                        idem_key: format!("k{}", pos.0),
                        request_hash: [0; 32],
                    },
                    body,
                },
            ));
            Ok(Submitted::New {
                pos,
                wait: Box::new(|| Ok(())),
            })
        }
    }

    /// Appends a `Sent` for every due delivery of `h`.
    fn sent(&self, h: &H) {
        let mut l = self.0.lock().unwrap();
        for d in h.store().due_deliveries(100).unwrap() {
            let pos = Pos(l.len() as u64 + 1);
            let body = SentBody {
                mutation: d.mutation,
                placement: d.placement,
                at: h.clock_now(),
                write: None,
            };
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Sent,
                    body: body.encode().unwrap(),
                },
            ));
        }
    }

    /// Appends an outcome `state` for every due delivery of `h`, after a
    /// `Sent` for a pending one (only a failure may skip it).
    fn outcome(&self, h: &H, state: DeliveryState) {
        if state != DeliveryState::Failed
            && h.store().due_deliveries(100).unwrap().iter().any(|d| d.state == DeliveryState::Pending)
        {
            self.sent(h);
        }
        let mut l = self.0.lock().unwrap();
        for d in h.store().due_deliveries(100).unwrap() {
            let pos = Pos(l.len() as u64 + 1);
            let body = OutcomeBody {
                mutation: d.mutation,
                placement: d.placement,
                state,
                outcome: None,
            };
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Outcome,
                    body: body.encode().unwrap(),
                },
            ));
        }
    }

    /// Applies every record to the tenant's outbox, as the applier does.
    fn apply(&self, h: &H) {
        let l = self.0.lock().unwrap();
        let recs: Vec<(Pos, &Cmd)> = l.iter().map(|(p, c)| (*p, c)).collect();
        h.outbox.lock().unwrap().apply(TENANT, &recs).unwrap();
    }
}

fn patch(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    match v {
        serde_json::Value::Object(m) => m,
        _ => unreachable!("patches are objects"),
    }
}

fn retitle(entity: EntityId, base: u64, title: &str) -> Proposal {
    Proposal {
        entity,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(base),
        patch: patch(json!({ "title": title })),
    }
}

fn title(v: &EntityView) -> String {
    let doc: serde_json::Value = serde_json::from_str(v.canonical.as_ref().unwrap().get()).unwrap();
    doc["title"].as_str().unwrap_or_default().to_owned()
}

/// The entity as `main.db` has it, placements included.
fn stored(h: &H, e: EntityId) -> EntityView {
    h.store()
        .entity(
            e,
            Include {
                placements: true,
                raw: false,
            },
        )
        .unwrap()
        .unwrap()
}

/// A synced event `a` and its entity's revision.
async fn synced() -> (H, EntityId, u64) {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let e = h.entity_of("cal1", "a");
    let rev = stored(&h, e).rev;
    (h, e, rev)
}

#[tokio::test]
async fn concurrent_accepts_of_one_base_revision_pass_once() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    // Neither reaches `outbox.db`: the overlay alone decides.
    let (a, b) = tokio::join!(
        h.engine.accept(TENANT, retitle(e, rev, "one"), log.submit()),
        h.engine.accept(TENANT, retitle(e, rev, "two"), log.submit()),
    );
    let (ok, refused) = match (a, b) {
        (Ok(ok), Err(r)) | (Err(r), Ok(ok)) => (ok, r),
        other => panic!("exactly one passes: {other:?}"),
    };
    assert_eq!(ok.rev, Some(rev + 1));
    assert!(
        matches!(
            refused,
            EngineError::Mutation(MutationError::StaleRevision { current }) if current == rev + 1
        ),
        "{refused:?}"
    );
    assert_eq!(log.0.lock().unwrap().len(), 1, "a refused accept logs nothing");
    // The next one bases on the overlay's revision.
    let next = h
        .engine
        .accept(TENANT, retitle(e, rev + 1, "three"), log.submit())
        .await
        .unwrap();
    assert_eq!(next.rev, Some(rev + 2));
}

#[tokio::test]
async fn reads_show_own_writes_before_and_after_projection() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    let acc = h
        .engine
        .accept(TENANT, retitle(e, rev, "renamed"), log.submit())
        .await
        .unwrap();

    // Accepted, not in `outbox.db`: the overlay shows it, delivery pending.
    let before = h.engine.entity(TENANT, e).await.unwrap().unwrap();
    assert_eq!((title(&before), before.rev), ("renamed".into(), rev + 1));
    assert!(!before.placements.is_empty());
    assert!(before.placements.iter().all(|p| p.delivery == Delivery::Pending));
    assert_eq!(stored(&h, e).rev, rev, "main.db does not have it yet");

    let engine = h.engine.clone();
    let wait = tokio::spawn(async move { engine.wait_projected(TENANT, acc.pos).await });
    log.apply(&h);
    assert_eq!(h.engine.project(TENANT).await.unwrap(), acc.pos);
    wait.await.unwrap().unwrap();

    // Projected: `main.db` has the same bytes and the overlay is empty.
    let after = h.engine.entity(TENANT, e).await.unwrap().unwrap();
    let main = stored(&h, e);
    assert_eq!(after.canonical.as_ref().unwrap().get(), before.canonical.as_ref().unwrap().get());
    assert_eq!(main.canonical.as_ref().unwrap().get(), before.canonical.as_ref().unwrap().get());
    assert_eq!((after.rev, main.rev), (rev + 1, rev + 1));
    assert!(main.placements.iter().all(|p| p.delivery == Delivery::Pending));
    let due = h.store().due_deliveries(100).unwrap();
    assert_eq!(due.len(), main.placements.len());
    assert!(due.iter().all(|d| d.mutation == acc.pos));
}

#[tokio::test]
async fn an_unprojected_position_is_projection_lagging() {
    let mut h = H::with(|c| c.projection_wait = Duration::ZERO);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let e = h.entity_of("cal1", "a");
    let log = Log::default();
    let acc = h
        .engine
        .accept(TENANT, retitle(e, stored(&h, e).rev, "x"), log.submit())
        .await
        .unwrap();
    let r = h.engine.wait_projected(TENANT, acc.pos).await;
    assert!(
        matches!(r, Err(EngineError::Mutation(MutationError::ProjectionLagging { .. }))),
        "{r:?}"
    );
    // A restarted engine replays the outbox when it opens the tenant.
    log.apply(&h);
    h.engine = h.restart();
    h.engine.wait_projected(TENANT, acc.pos).await.unwrap();
}

/// Where a crash stops the projection of an applied mutation. A crash after
/// step 1 is `project::tests::replay_after_step_one_matches_the_uninterrupted_projection`
/// (it needs the engine's fold).
#[derive(Debug, Clone, Copy)]
enum Crash {
    /// After `apply_log`, before projection.
    Applied,
    /// After step 2's commit, before the overlay drained.
    Projected,
}

#[tokio::test]
async fn replay_after_a_crash_matches_the_uninterrupted_projection() {
    // Without a crash, the projection writes what the overlay showed
    // (`reads_show_own_writes_before_and_after_projection`).
    for crash in [Crash::Applied, Crash::Projected] {
        let (mut h, e, rev) = synced().await;
        let log = Log::default();
        let acc = h
            .engine
            .accept(TENANT, retitle(e, rev, "renamed"), log.submit())
            .await
            .unwrap();
        let want = h.engine.entity(TENANT, e).await.unwrap().unwrap();
        log.apply(&h);
        match crash {
            Crash::Applied => {}
            Crash::Projected => {
                h.engine.project(TENANT).await.unwrap();
            }
        }
        // The process dies: the overlay is gone, the stores stay.
        h.engine = h.restart();
        let got = h.engine.entity(TENANT, e).await.unwrap().unwrap();
        let main = stored(&h, e);
        assert_eq!(main.rev, want.rev, "{crash:?}");
        assert_eq!(main.canonical.as_ref().unwrap().get(), want.canonical.as_ref().unwrap().get(), "{crash:?}");
        assert_eq!(got.canonical.as_ref().unwrap().get(), want.canonical.as_ref().unwrap().get(), "{crash:?}");
        assert_eq!(h.store().projection().unwrap().projected, acc.pos, "{crash:?}");
        let due = h.store().due_deliveries(100).unwrap();
        assert_eq!(due.len(), want.placements.len(), "{crash:?}");
        assert!(due.iter().all(|d| d.state == DeliveryState::Pending), "{crash:?}");
    }
}

#[tokio::test]
async fn a_create_projects_a_provisional_item() {
    let (h, _, _) = synced().await;
    let col = h.col("cal1");
    let id = EntityId::from_u128(0xc0ffee);
    let doc = serde_json::to_value(single("new", h.clock_now())).unwrap();
    let log = Log::default();
    let acc = h
        .engine
        .accept(
            TENANT,
            Proposal {
                entity: id,
                kind: EntityKind::Event,
                op: MutationOp::Create { collection: col },
                base_rev: None,
                patch: patch(doc),
            },
            log.submit(),
        )
        .await
        .unwrap();
    assert_eq!(acc.rev, Some(1));
    let before = h.engine.entity(TENANT, id).await.unwrap().unwrap();
    assert_eq!(before.placements.len(), 1);

    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    let main = stored(&h, id);
    assert_eq!(main.canonical.as_ref().unwrap().get(), before.canonical.as_ref().unwrap().get());
    assert_eq!(main.placements, before.placements, "the overlay derives the same placement");
    let item = h.store().item(main.placements[0].item, Include::default()).unwrap().unwrap();
    assert!(item.validator.0.is_empty(), "provisional");
    // Every version differs: only the synced item is stale, not the provisional one.
    let stale = h
        .store()
        .stale_items(EntityKind::Event, &[col], u32::MAX, u32::MAX, None, 100)
        .unwrap();
    assert!(stale.iter().all(|i| i.id != item.id), "a provisional item is not redecoded");
    assert_eq!(stale.len(), 1);
    let due = h.store().due_deliveries(100).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].remote_key.as_ref(), Some(&item.key), "the reserved key");

    // A second create of the same id is refused.
    let again = h
        .engine
        .accept(
            TENANT,
            Proposal {
                entity: id,
                kind: EntityKind::Event,
                op: MutationOp::Create { collection: col },
                base_rev: None,
                patch: patch(json!({})),
            },
            log.submit(),
        )
        .await;
    assert!(matches!(again, Err(EngineError::Store(StoreError::AlreadyExists))), "{again:?}");
}

#[tokio::test]
async fn compensation_rebuilds_from_the_raw_state() {
    let (h, e, rev) = synced().await;
    let original = stored(&h, e);
    let log = Log::default();
    h.engine
        .accept(TENANT, retitle(e, rev, "renamed"), log.submit())
        .await
        .unwrap();
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    // The provider rejected it: its outcome settles the delivery, so no
    // mutation of the entity is outstanding any more.
    log.sent(&h);
    log.apply(&h);
    log.outcome(&h, DeliveryState::Conflict);
    log.apply(&h);
    assert!(h.store().due_deliveries(100).unwrap().is_empty());
    h.engine.compensate(TENANT, e).await.unwrap();
    let main = stored(&h, e);
    assert_eq!(main.canonical.as_ref().unwrap().get(), original.canonical.as_ref().unwrap().get());
    assert_eq!(main.rev, rev + 2);
    assert_eq!(h.store().projection().unwrap().projected, Pos(1), "no watermark moves");
}

#[tokio::test]
async fn a_full_overlay_refuses_with_backpressure() {
    let h = H::with(|c| c.overlay_cap = 1);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let e = h.entity_of("cal1", "a");
    let rev = stored(&h, e).rev;
    let log = Log::default();
    h.engine.accept(TENANT, retitle(e, rev, "one"), log.submit()).await.unwrap();
    let r = h.engine.accept(TENANT, retitle(e, rev + 1, "two"), log.submit()).await;
    assert!(matches!(r, Err(EngineError::Mutation(MutationError::AcceptBackpressure))), "{r:?}");
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    h.engine.accept(TENANT, retitle(e, rev + 1, "two"), log.submit()).await.unwrap();
}

/// An error of the accept path over the real log (shown by `unwrap`).
#[derive(Debug)]
#[expect(dead_code, reason = "the fields are read through Debug only")]
enum AcceptErr {
    Engine(EngineError),
    Log(musubi_store_sqlite::acceptlog::AcceptLogError),
}

impl From<EngineError> for AcceptErr {
    fn from(e: EngineError) -> Self {
        AcceptErr::Engine(e)
    }
}

impl From<musubi_store_sqlite::acceptlog::AcceptLogError> for AcceptErr {
    fn from(e: musubi_store_sqlite::acceptlog::AcceptLogError) -> Self {
        AcceptErr::Log(e)
    }
}

#[tokio::test]
async fn the_applier_cues_the_projection() {
    use musubi_store_sqlite::acceptlog::{Accepted, Acceptor, AcceptorOptions};
    let (h, e, rev) = synced().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut o = AcceptorOptions::new(
        h._dir.0.join("accept-log"),
        h._dir.0.join("tenants/tenants"),
    );
    o.on_applied = Some(Arc::new(move |t, pos| tx.send((t, pos)).unwrap()));
    let acceptor = Arc::new(Acceptor::open(h.control.clone(), o).unwrap());
    h.storage.set_outbox_writer(acceptor.outbox_writer());

    let submit = |key: &'static str| {
        let acceptor = acceptor.clone();
        move |body: musubi_engine::Body<'_>| -> Result<Submitted<AcceptErr>, AcceptErr> {
            match acceptor.accept(TENANT, key.into(), [1; 32], || body().map_err(AcceptErr::from))? {
                Accepted::New(t) => Ok(Submitted::New {
                    pos: t.pos(),
                    wait: Box::new(move || t.wait().map(|_| ()).map_err(AcceptErr::from)),
                }),
                Accepted::Duplicate(pos) => {
                    let acceptor = acceptor.clone();
                    Ok(Submitted::Duplicate {
                        pos,
                        wait: Box::new(move || {
                            acceptor.log()?.wait_acked(pos).map_err(AcceptErr::from)
                        }),
                    })
                }
            }
        }
    };
    let acc = h
        .engine
        .accept(TENANT, retitle(e, rev, "renamed"), submit("k1"))
        .await
        .unwrap();
    assert_eq!(acc.rev, Some(rev + 1));
    // The same key again: the log answers it without checking the base revision.
    let again = h
        .engine
        .accept(TENANT, retitle(e, rev, "renamed"), submit("k1"))
        .await
        .unwrap();
    assert_eq!((again.pos, again.rev), (acc.pos, None));

    let (t, through) = rx.recv().await.unwrap();
    assert_eq!((t, through), (TENANT, acc.pos));
    assert_eq!(h.engine.project(t).await.unwrap(), acc.pos);
    let main = stored(&h, e);
    assert_eq!((title(&main), main.rev), ("renamed".into(), rev + 1));
    Arc::into_inner(acceptor).unwrap().close().unwrap();
}

/// A retry whose original request gave up before the log acknowledged it
/// (the client went away) makes the change visible once the log has it.
#[tokio::test]
async fn a_retry_after_a_dropped_request_reads_its_write() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    let (submitted, on_submit) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let submit = log.submit();
    let first = h.engine.clone();
    let original = tokio::spawn(async move {
        first
            .accept(TENANT, retitle(e, rev, "renamed"), move |body: musubi_engine::Body<'_>| -> Result<Submitted<EngineError>, EngineError> {
                let Submitted::New { pos, .. } = submit(body)? else {
                    unreachable!("the list log never answers a duplicate")
                };
                submitted.send(pos).unwrap();
                Ok(Submitted::New {
                    pos,
                    wait: Box::new(move || {
                        released.recv().unwrap();
                        Ok(())
                    }),
                })
            })
            .await
    });
    let pos = on_submit.await.unwrap();
    original.abort();
    assert!(original.await.unwrap_err().is_cancelled());
    // Its wait may never have started: the request gave up before it.
    release.send(()).ok();
    let unseen = h.engine.entity(TENANT, e).await.unwrap().unwrap();
    assert_eq!(unseen.rev, rev, "never acknowledged, not shown");

    let retry = h
        .engine
        .accept(TENANT, retitle(e, rev, "renamed"), move |_body| {
            Ok::<_, EngineError>(Submitted::Duplicate {
                pos,
                wait: Box::new(|| Ok(())),
            })
        })
        .await
        .unwrap();
    assert_eq!((retry.pos, retry.rev), (pos, None));
    let seen = h.engine.entity(TENANT, e).await.unwrap().unwrap();
    assert_eq!((title(&seen), seen.rev), ("renamed".into(), rev + 1));
}

/// `?after=` with the position of a record that is no mutation (an
/// outcome) returns once the projection passed it.
#[tokio::test]
async fn after_an_outcome_position_returns_once_projected() {
    let mut h = H::with(|c| c.projection_wait = Duration::ZERO);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let e = h.entity_of("cal1", "a");
    let log = Log::default();
    h.engine
        .accept(TENANT, retitle(e, stored(&h, e).rev, "x"), log.submit())
        .await
        .unwrap();
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    log.outcome(&h, DeliveryState::Synced);
    let last = Pos(log.0.lock().unwrap().len() as u64);
    assert!(last > Pos(1), "outcomes follow the mutation");
    log.apply(&h);
    assert_eq!(h.engine.project(TENANT).await.unwrap(), Pos(1), "no mutation above it");
    h.engine.wait_projected(TENANT, last).await.unwrap();
    let r = h.engine.wait_projected(TENANT, Pos(last.0 + 1)).await;
    assert!(
        matches!(r, Err(EngineError::Mutation(MutationError::ProjectionLagging { .. }))),
        "{r:?}"
    );
    h.engine = h.restart();
    h.engine.wait_projected(TENANT, last).await.unwrap();
}

/// A mutation that no longer applies when it is projected (the provider
/// deleted the entity meanwhile) is no change, and its deliveries are
/// conflicts: visible on the placements, journalled, its key kept.
#[tokio::test]
async fn a_stale_mutation_becomes_a_conflict() {
    let (h, e, rev) = synced().await;
    let placements = stored(&h, e).placements;
    let log = Log::default();
    let acc = h
        .engine
        .accept(TENANT, retitle(e, rev, "renamed"), log.submit())
        .await
        .unwrap();
    h.fake.hide_from_reads(&cal("cal1"), &RemoteKey("a".into()));
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    h.fake.full_on_next_delta();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let deleted = stored(&h, e);
    assert!(deleted.tombstone);
    let head = h.store().head().unwrap();

    log.apply(&h);
    assert_eq!(h.engine.project(TENANT).await.unwrap(), acc.pos);
    let main = stored(&h, e);
    assert!(main.tombstone, "no change");
    assert_eq!(main.rev, deleted.rev);
    let changed: Vec<_> = h
        .store()
        .changes(head, 100)
        .unwrap()
        .changes
        .into_iter()
        .filter(|c| c.op == ChangeOp::Updated)
        .map(|c| c.target)
        .collect();
    for p in &placements {
        assert!(changed.contains(&ChangeTarget::Placement(p.id)), "{changed:?}");
    }
    assert!(h.store().due_deliveries(100).unwrap().is_empty());
    assert_eq!(h.outbox.lock().unwrap().prune(h.clock_now() + Duration::from_secs(365 * 86_400)).unwrap(), 0, "the key stays taken");
}

/// A compensating projection applies only the projected mutations still on
/// their way: one applied above the watermark is the next projection's, and
/// the overlay shows it over the compensated state, once.
#[tokio::test]
async fn compensation_leaves_unprojected_mutations_to_the_projection() {
    for delete in [false, true] {
        let (h, e, rev) = synced().await;
        let original = stored(&h, e);
        let log = Log::default();
        h.engine
            .accept(TENANT, retitle(e, rev, "rejected"), log.submit())
            .await
            .unwrap();
        log.apply(&h);
        h.engine.project(TENANT).await.unwrap();
        log.sent(&h);
        log.apply(&h);
        log.outcome(&h, DeliveryState::Conflict);
        let next = if delete {
            Proposal {
                entity: e,
                kind: EntityKind::Event,
                op: MutationOp::Delete,
                base_rev: Some(rev + 1),
                patch: patch(json!({})),
            }
        } else {
            retitle(e, rev + 1, "second")
        };
        let acc = h.engine.accept(TENANT, next, log.submit()).await.unwrap();
        log.apply(&h);

        h.engine.compensate(TENANT, e).await.unwrap();
        let main = stored(&h, e);
        assert_eq!(main.canonical.as_ref().unwrap().get(), original.canonical.as_ref().unwrap().get(), "{delete}");
        assert_eq!(main.rev, rev + 2, "{delete}");
        let shown = h.engine.entity(TENANT, e).await.unwrap().unwrap();
        assert_eq!((shown.tombstone, shown.rev), (delete, rev + 3), "{delete}");
        if !delete {
            assert_eq!(title(&shown), "second");
        }

        assert_eq!(h.engine.project(TENANT).await.unwrap(), acc.pos);
        let main = stored(&h, e);
        assert_eq!((main.tombstone, main.rev), (delete, rev + 3), "{delete}: applied once");
        if !delete {
            assert_eq!(title(&main), "second");
        }
        let due = h.store().due_deliveries(100).unwrap();
        assert!(!due.is_empty() && due.iter().all(|d| d.mutation == acc.pos && d.state == DeliveryState::Pending), "{delete}: {due:?}");
    }
}

#[tokio::test]
async fn the_echo_of_an_undelivered_create_is_no_conflict() {
    let (h, _, _) = synced().await;
    let col = h.col("cal1");
    let id = EntityId::from_u128(0xec40);
    let created = single("new", h.clock_now());
    let log = Log::default();
    let doc = serde_json::to_value(&created).unwrap();
    let p = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: col },
        base_rev: None,
        patch: patch(doc),
    };
    h.engine.accept(TENANT, p, log.submit()).await.unwrap();
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    // Sent, the answer lost: the provider has it, the item is still provisional.
    log.sent(&h);
    log.apply(&h);
    // A later edit of ours, not yet sent: the echo differs from the entity.
    let rev = stored(&h, id).rev;
    h.engine.accept(TENANT, retitle(id, rev, "later"), log.submit()).await.unwrap();
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    let item = h.store().item(stored(&h, id).placements[0].item, Include::default()).unwrap().unwrap();
    h.put("cal1", &item.key.0, "v1", &created, None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.store().conflicts(id).unwrap().is_empty(), "the echo is ours, not a loss");
    assert_eq!(title(&stored(&h, id)), "later", "ours stands over the echo");
    let due = h.store().due_deliveries(100).unwrap();
    assert_eq!(due.len(), 2);
    assert!(due.iter().all(|d| !d.stale), "both still settle by delivery");
}

/// A delivery that failed for want of consent still carries its edit: an
/// incoming change merges with it instead of overwriting it.
#[tokio::test]
async fn an_edit_waiting_for_consent_survives_an_incoming_change() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    h.engine.accept(TENANT, retitle(e, rev, "renamed"), log.submit()).await.unwrap();
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    {
        let d = &h.store().due_deliveries(1).unwrap()[0];
        let body = OutcomeBody {
            mutation: d.mutation,
            placement: d.placement,
            state: DeliveryState::Failed,
            outcome: Some(serde_json::value::to_raw_value(&json!({ "reason": "missing_scope" })).unwrap()),
        };
        let mut l = log.0.lock().unwrap();
        let pos = Pos(l.len() as u64 + 1);
        l.push((pos, Cmd { tenant: TENANT, kind: CmdKind::Outcome, body: body.encode().unwrap() }));
    }
    log.apply(&h);
    assert!(h.store().due_deliveries(100).unwrap().is_empty());
    assert_eq!(h.store().outstanding(e).unwrap().len(), 1, "revivable is outstanding");

    // The provider moves the event: a field we did not touch.
    let moved = single("a", h.clock_now() + SignedDuration::from_hours(48));
    h.put("cal1", "a", "v2", &moved, None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let after = stored(&h, e);
    assert_eq!(title(&after), "renamed", "our edit stays for the revival");
    let doc: serde_json::Value = serde_json::from_str(after.canonical.as_ref().unwrap().get()).unwrap();
    let theirs = serde_json::to_value(&moved).unwrap();
    assert_eq!(doc["start"], theirs["start"], "theirs merged in");
    assert!(h.store().conflicts(e).unwrap().is_empty());
}

/// Z6 (plan 12.2): opening a tenant replays its outbox. A full overlay
/// (`OVERLAY_CAP` applied but unprojected updates of one event), then a
/// restart: the time of the first read, which replays and projects them.
/// Prints it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark Z6: run on demand, prints the time"]
async fn z6_replay_of_a_full_overlay() {
    let (mut h, e, rev) = synced().await;
    let log = Log::default();
    let n = musubi_engine::OVERLAY_CAP as u64;
    for i in 0..n {
        let p = retitle(e, rev + i, &format!("t{i}"));
        h.engine.accept(TENANT, p, log.submit()).await.unwrap();
    }
    log.apply(&h);
    h.engine = h.restart();
    let before = h.store().projection().unwrap().projected;
    let t0 = std::time::Instant::now();
    let got = h.engine.entity(TENANT, e).await.unwrap().unwrap();
    let took = t0.elapsed();
    assert_eq!(title(&got), format!("t{}", n - 1));
    assert_eq!(before, Pos(0), "nothing projected before the restart");
    assert_eq!(h.store().projection().unwrap().projected, Pos(n), "the read projected all");
    println!(
        "Z6 first read after a restart over {n} unprojected mutations: {:.0} ms",
        took.as_secs_f64() * 1e3
    );
}
