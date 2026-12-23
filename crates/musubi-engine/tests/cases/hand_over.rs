// The hand-over of a series' exceptions after a delivered update
// (`deliver::hand_over`). Uses the delivery harness of `k7.rs`.

/// An engine whose provider makes exceptions of changed occurrences
/// ([`handed`]), with an accepted, projected update of `a` that makes a
/// series of it and changes its first occurrence: the update's position,
/// the entity and the occurrence's provider exception `a_x` (not stored).
async fn handing() -> (H, Log, Pos, EntityId, serde_json::Value) {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(h.vault.clone(), handing_codecs());
    h.engine.record_log(records(&log, &h));
    let a = remote(&h, "a");
    let rid = a["start"].as_str().unwrap().to_owned();
    let first = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(rev),
        patch: patch(json!({
            "recurrenceRules": ["FREQ=DAILY;COUNT=3"],
            "recurrenceOverrides": { &rid: { "title": "A" } },
        })),
    };
    let first = projected(&h, &log, first).await;
    let mut x = a;
    x["recurrenceId"] = json!(rid);
    x["title"] = json!("A");
    (h, log, first, e, x)
}

fn handing_codecs() -> Codecs {
    Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(musubi_engine::WriteFn::of::<Event, CanonicalCodec>()),
        exceptions: Some(handed),
        ..Codecs::default()
    }
}

/// A new engine over the same stores, as after a restart.
fn restarted(h: &mut H, log: &Log) {
    h.engine = h.engine_codecs(h.vault.clone(), handing_codecs());
    h.engine.record_log(records(log, h));
}

/// Whether `a_x` is an item of its own, and the series' overrides.
fn handed_state(h: &H, e: EntityId) -> (bool, Option<serde_json::Value>) {
    let items = h
        .store()
        .items_by_remote(h.col("cal1"), &[RemoteKey("a_x".into())])
        .unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(stored(h, e).canonical.unwrap().get()).unwrap();
    (!items.is_empty(), doc.get("recurrenceOverrides").cloned())
}

/// A hand-over that cannot finish (the read of its exception fails) leaves
/// the delivery `sent`; after a restart `locate` finds the write applied and
/// the exception is handed over from the write the log keeps, never left in
/// the series alone.
#[tokio::test]
async fn a_hand_over_left_unfinished_runs_again_once_the_write_is_located() {
    let (mut h, log, first, e, x) = handing().await;
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.fake.fail(Op::Fetch, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Sent]);

    restarted(&mut h, &log);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "located, not sent again");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(handed_state(&h, e), (true, None), "the exception is an item of its own");
}

/// An exception the provider does not have (its read finds nothing) blocks
/// no delivery: the write `locate` finds applied is delivered and the
/// occurrence stays in the series.
#[tokio::test]
async fn a_missing_exception_never_holds_the_delivery() {
    let (mut h, log, first, e, _) = handing().await;
    h.fake.fail(Op::Fetch, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Sent]);

    restarted(&mut h, &log);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "located, not sent again");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    let (item, overrides) = handed_state(&h, e);
    assert!(!item);
    assert!(overrides.is_some(), "the occurrence stays in the series");
}

/// A write whose answer is lost and that `locate` finds applied hands its
/// exceptions over like an answered one.
#[tokio::test]
async fn an_uncertain_write_located_applied_hands_its_exceptions_over() {
    let (h, _log, first, e, x) = handing().await;
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.fake.lose_apply_reply();
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 1));
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(handed_state(&h, e), (true, None), "the exception is an item of its own");
}

/// An expired token on the read of the exceptions is refreshed once, as for
/// `apply` and `locate`, and the hand-over finishes.
#[tokio::test]
async fn an_unauthorized_exception_read_refreshes_the_token_and_hands_over() {
    let (h, _log, first, e, x) = handing().await;
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.fake.fail(Op::Fetch, SyncError::Unauthorized);
    let before = h.fake.calls().refresh;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().refresh, before + 1);
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(handed_state(&h, e), (true, None), "the exception is an item of its own");
}

/// A read of the exceptions that will not pass leaves the applied write
/// delivered, never sent again: its occurrences stay in the series, as for
/// an exception the provider does not have.
#[tokio::test]
async fn a_permanent_exception_read_error_delivers_the_write_without_its_exceptions() {
    let (h, _log, first, e, x) = handing().await;
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.fake.fail(Op::Fetch, SyncError::Permanent("forbidden".into()));
    h.engine.deliver(TENANT).await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "not sent again");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    let (item, overrides) = handed_state(&h, e);
    assert!(!item);
    assert!(overrides.is_some(), "the occurrence stays in the series");
}

/// An exception a sync recorded newer while the hand-over read it is read
/// again: its recorded state never moves back.
#[tokio::test]
async fn an_exception_changed_during_its_hand_over_keeps_the_newer_state() {
    let (h, _log, first, e, mut x) = handing().await;
    h.put("cal1", "a_x", "x1", &ev(x.clone()), Some("a"));
    h.fake.hold(Op::Fetch);
    let engine = h.engine.clone();
    let mut run = tokio::spawn(async move { engine.deliver(TENANT).await });
    tokio::select! {
        () = h.fake.reached(Op::Fetch, 1) => {}
        r = &mut run => panic!("the exception is not read: {r:?}"),
    }
    x["title"] = json!("Z");
    h.put("cal1", "a_x", "x2", &ev(x), Some("a"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let engine = h.engine.clone();
    let sync = tokio::spawn(async move { engine.run_until_idle().await });
    // The sync may need a read of its own; its page is stored before or after.
    until(|| !h.store().items_by_remote(h.col("cal1"), &[RemoteKey("a_x".into())]).unwrap().is_empty()).await;
    h.fake.release(Op::Fetch);
    sync.await.unwrap().unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(h.item("cal1", "a_x").validator.0, "x2");
    assert_eq!(handed_state(&h, e), (true, None));
}

fn daily(e: EntityId, rev: u64, p: serde_json::Value) -> Proposal {
    Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(rev),
        patch: patch(p),
    }
}

/// The fields a refused edit names; nothing of it is accepted.
async fn refused(h: &H, log: &Log, p: Proposal) -> Vec<String> {
    match h.engine.accept(TENANT, p, log.submit()).await {
        Err(EngineError::Mutation(MutationError::UnsupportedField { fields })) => fields,
        r => panic!("{r:?}"),
    }
}

/// Where the provider holds changed occurrences as objects of their own, a
/// move of the series is refused, before their hand-over and after it: what
/// the provider makes of them is not known. Other edits stay accepted.
#[tokio::test]
async fn a_series_with_exceptions_of_their_own_does_not_move() {
    let (h, log, _, e, x) = handing().await;
    let fields = ["start", "recurrenceOverrides"];
    let later = || json!({ "start": "2030-01-01T10:00:00" });
    let rev = stored(&h, e).rev;
    assert_eq!(refused(&h, &log, daily(e, rev, later())).await, fields);

    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(handed_state(&h, e), (true, None));
    let rev = stored(&h, e).rev;
    assert_eq!(refused(&h, &log, daily(e, rev, later())).await, fields);
    let rename = daily(e, rev, json!({ "title": "still ours" }));
    projected(&h, &log, rename).await;
}

/// Excluded dates are in the series itself: they move with it.
#[tokio::test]
async fn a_series_with_excluded_dates_only_moves_with_them() {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(h.vault.clone(), handing_codecs());
    h.engine.record_log(records(&log, &h));
    let day = |d: i8, h: i8| format!("2030-01-{:02}T{:02}:00:00", 7 + d, 9 + h);
    let series = json!({
        "start": day(0, 0),
        "recurrenceRules": ["FREQ=DAILY;COUNT=3"],
        "recurrenceOverrides": { day(1, 0): { "excluded": true } },
    });
    projected(&h, &log, daily(e, rev, series)).await;
    let rev = stored(&h, e).rev;
    projected(&h, &log, daily(e, rev, json!({ "start": day(0, 1) }))).await;
    let doc: serde_json::Value =
        serde_json::from_str(stored(&h, e).canonical.unwrap().get()).unwrap();
    assert_eq!(doc["recurrenceOverrides"], json!({ day(1, 1): { "excluded": true } }));
}
