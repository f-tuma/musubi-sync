// What the API reads of a mutation and how the application resolves an
// `uncertain` delivery (docs/plan/phase3.md K9). Uses the accept log of
// `k3.rs` and the delivering engine of `k7.rs`.

use musubi_engine::{Resolve, Resolved};
use musubi_model::remote::RemoteRef;
use musubi_model::write::Located;

/// An update of `a` whose reply is lost and whose `locate` finds `a` and `b`:
/// the delivery is `uncertain` with both as candidates.
async fn ambiguous() -> (H, Log, Pos) {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    let at = |k: &str| RemoteRef {
        collection: cal("cal1"),
        key: RemoteKey(k.into()),
    };
    h.fake.script_locate(Located::ambiguous(vec![at("a"), at("b")]));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
    (h, log, m)
}

#[tokio::test]
async fn a_mutation_shows_its_deliveries_until_they_end() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    let s = h.engine.mutation(TENANT, m).await.unwrap().expect("known");
    assert_eq!((s.entity, s.applied), (e, true));
    assert_eq!(s.deliveries[0].state, DeliveryState::Pending);
    assert!(!s.delivered(&[]));
    h.engine.deliver(TENANT).await.unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let s = h.engine.wait_delivered(TENANT, m, &[], until).await.unwrap();
    let s = s.expect("known");
    assert_eq!(s.deliveries[0].state, DeliveryState::Synced);
    assert!(s.delivered(&[]));
    assert!(h.engine.mutation(TENANT, Pos(m.0 + 1000)).await.unwrap().is_none());
}

#[tokio::test]
async fn an_uncertain_delivery_adopts_a_candidate() {
    let (h, _log, m) = ambiguous().await;
    let s = h.engine.mutation(TENANT, m).await.unwrap().expect("known");
    let outcome = s.deliveries[0].outcome.as_deref();
    assert_eq!(musubi_engine::candidates(outcome), ["a", "b"]);
    let adopt = |k: &str| Resolve::Adopt(RemoteKey(k.into()));
    let r = h.engine.resolve(TENANT, m, adopt("c")).await.unwrap();
    assert_eq!(r, Resolved::NoSuchCandidate, "not a candidate");
    let r = h.engine.resolve(TENANT, m, adopt("a")).await.unwrap();
    assert_eq!(r, Resolved::Done);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "adopted, not sent again");
    let r = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(r, Resolved::NotUncertain);
}

#[tokio::test]
async fn an_uncertain_delivery_is_sent_again_on_request() {
    let (h, _log, m) = ambiguous().await;
    let r = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(r, Resolved::Done);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (2, 1), "sent again without asking");
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// The applier lags behind a `Resend`: the outbox still shows the delivery
/// `uncertain`, and the worker sends it again at once, not at the recovery pass.
#[tokio::test(start_paused = true)]
async fn a_resend_is_sent_before_the_applier_applies_it() {
    let (h, log, m) = ambiguous().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let held = log.clone();
    h.engine.record_log(Arc::new(move |cmd: Cmd| {
        let outcome = matches!(cmd.kind, CmdKind::Outcome);
        let mut l = held.0.lock().unwrap();
        let pos = Pos(l.len() as u64 + 1);
        l.push((pos, cmd));
        if outcome {
            let _ = tx.send(tokio::time::Instant::now());
        }
        Ok(pos)
    }));
    let _worker = h.engine.start_delivery();
    let start = tokio::time::Instant::now();
    // The worker's first pass may hold the placement a moment: asked again,
    // as `Busy` says, once it let go.
    let mut asks = 0..1000;
    let r = loop {
        match h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap() {
            Resolved::Busy if asks.next().is_some() => tokio::task::yield_now().await,
            Resolved::Busy => panic!("the worker held the placement for 1000 asks"),
            r => break r,
        }
    };
    assert_eq!(r, Resolved::Done);
    let done = rx.recv().await.unwrap();
    // Paused time moves only to a due timer: the recovery pass (15 s) did not run.
    assert!(done - start < Duration::from_secs(15), "{:?}", done - start);
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain], "nothing applied yet");
    log.apply(&h);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, 2);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// A create the provider names itself (Google Tasks) is answered lost and
/// `locate` finds two candidates; an ingest sees ours first and makes an
/// entity of it, which a client then edits. Adopting the candidate records
/// our create there: that entity goes, and its edit, which never reached the
/// provider, fails `absorbed` and is not reported `synced`.
#[tokio::test]
async fn adopting_a_candidate_an_ingest_saw_first_fails_the_edits_of_its_echo() {
    let (h, _, _, log) = delivering().await;
    let id = EntityId::from_u128(0x7a01);
    let created = single("new", h.clock_now());
    let create = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(serde_json::to_value(&created).unwrap()),
    };
    let m = projected(&h, &log, create).await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    let at = |k: &str| RemoteRef {
        collection: cal("cal1"),
        key: RemoteKey(k.into()),
    };
    h.fake.script_locate(Located::ambiguous(vec![at("srv"), at("other")]));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
    // The provider stored it under a key of its own; an ingest sees it.
    h.put("cal1", "srv", "v1", &created, None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let echo = h.item("cal1", "srv").entity;
    assert_ne!(echo, id, "the ingest made its own entity");
    let edit = projected(&h, &log, retitle(echo, stored(&h, echo).rev, "echo edit")).await;
    let r = h.engine.resolve(TENANT, m, Resolve::Adopt(RemoteKey("srv".into()))).await;
    assert_eq!(r.unwrap(), Resolved::Done);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, edit), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, edit).as_deref(), Some("absorbed"));
    assert_eq!(h.item("cal1", "srv").entity, id, "the key is ours");
    assert!(stored(&h, echo).tombstone);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, edit), vec![DeliveryState::Failed]);
    assert_ne!(remote(&h, "srv")["title"], "echo edit", "never sent");
}

/// As above, but the echo's edit is mid-send (in `apply`) while adopting
/// absorbs its entity: its late answer, for a placement that is gone, takes
/// nothing from our entity, which stays live on `srv`.
#[tokio::test]
async fn a_late_answer_for_an_absorbed_echo_leaves_our_entity() {
    let (h, _, _, log) = delivering().await;
    let id = EntityId::from_u128(0x7a03);
    let created = single("new", h.clock_now());
    let create = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(serde_json::to_value(&created).unwrap()),
    };
    let m = projected(&h, &log, create).await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    let at = |k: &str| RemoteRef {
        collection: cal("cal1"),
        key: RemoteKey(k.into()),
    };
    h.fake.script_locate(Located::ambiguous(vec![at("srv"), at("other")]));
    h.engine.deliver(TENANT).await.unwrap();
    h.put("cal1", "srv", "v1", &created, None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let echo = h.item("cal1", "srv").entity;
    assert_ne!(echo, id, "the ingest made its own entity");
    let edit = projected(&h, &log, retitle(echo, stored(&h, echo).rev, "echo edit")).await;
    h.fake.hold(Op::Apply);
    let engine = h.engine.clone();
    let sending = tokio::spawn(async move { engine.deliver(TENANT).await });
    h.fake.reached(Op::Apply, 1).await;
    let r = h.engine.resolve(TENANT, m, Resolve::Adopt(RemoteKey("srv".into()))).await;
    assert_eq!(r.unwrap(), Resolved::Done);
    assert!(stored(&h, echo).tombstone);
    h.fake.release(Op::Apply);
    sending.await.unwrap().unwrap();
    assert!(!stored(&h, id).tombstone, "our entity was taken");
    assert_eq!(h.item("cal1", "srv").entity, id, "the key is ours");
    assert_ne!(states(&h, edit), vec![DeliveryState::Synced]);
}

/// A create the provider names itself (`srv`) and that someone changes
/// before its read back: the change comes in on our entity, recorded under
/// the provider's key first, and makes no second entity.
#[tokio::test]
async fn a_named_create_changed_before_its_read_back_stays_one_entity() {
    let (h, _, _, log) = delivering().await;
    let id = EntityId::from_u128(0x7a02);
    let created = single("named", h.clock_now());
    let create = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(serde_json::to_value(&created).unwrap()),
    };
    let m = projected(&h, &log, create).await;
    let ours = event_object("srv", "v1", &created, None);
    let mut answer = ApplyOutcome::applied(ours);
    if let ApplyOutcome::Applied { refetch, .. } = &mut answer {
        *refetch = true;
    }
    h.fake.script_apply(answer);
    let mut theirs = created.clone();
    theirs.title = "theirs".into();
    h.put("cal1", "srv", "v2", &theirs, None);
    let creates = h.entity_changes(ChangeOp::Created).len();
    h.engine.deliver(TENANT).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.item("cal1", "srv").entity, id);
    let doc = stored(&h, id).canonical.unwrap();
    assert!(format!("{doc:?}").contains("theirs"), "{doc:?}");
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), creates, "a second entity");
}
