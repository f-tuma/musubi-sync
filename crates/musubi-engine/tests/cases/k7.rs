// Delivery, conflicts and uncertainty (docs/plan/phase3.md ch. 5, K7). Uses
// the accept log of `k3.rs`; the worker's `Sent` and outcome records reach
// `outbox.db` as soon as they are written (the applier never lags here).

use musubi_engine::RecordLog;
use musubi_model::write::{ApplyOutcome, Rejection};

/// A record log appending to `log` and applying each record at once.
fn records(log: &Log, h: &H) -> RecordLog {
    let (log, outbox) = (log.0.clone(), h.outbox.clone());
    Arc::new(move |cmd: Cmd| {
        let mut l = log.lock().unwrap();
        let pos = Pos(l.len() as u64 + 1);
        outbox
            .lock()
            .unwrap()
            .apply(TENANT, &[(pos, &cmd)])
            .map_err(EngineError::Store)?;
        l.push((pos, cmd));
        Ok(pos)
    })
}

/// A synced event `a` whose engine delivers through `log`.
async fn delivering() -> (H, EntityId, u64, Log) {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    (h, e, rev, log)
}

/// Accepts `p`, applies it and projects it.
async fn projected(h: &H, log: &Log, p: Proposal) -> Pos {
    let acc = h.engine.accept(TENANT, p, log.submit()).await.unwrap();
    log.apply(h);
    h.engine.project(TENANT).await.unwrap();
    acc.pos
}

fn remote(h: &H, key: &str) -> serde_json::Value {
    let o = h.fake.object(&cal("cal1"), &RemoteKey(key.into())).expect("on the provider");
    serde_json::from_slice(&o.raw.body).unwrap()
}

/// The provider's copy of `key` changed by `f`, under validator `v`.
fn change_remote(h: &H, key: &str, v: &str, f: impl FnOnce(&mut serde_json::Value)) {
    let mut doc = remote(h, key);
    f(&mut doc);
    h.put("cal1", key, v, &ev(doc), None);
}

fn states(h: &H, m: Pos) -> Vec<DeliveryState> {
    h.store().deliveries_of(m).unwrap().into_iter().map(|d| d.state).collect()
}

fn delivery(h: &H, e: EntityId) -> Delivery {
    stored(h, e).placements[0].delivery
}

#[tokio::test]
async fn an_update_is_delivered_and_its_echo_is_no_change() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();

    assert_eq!(remote(&h, "a")["title"], "renamed");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(delivery(&h, e), Delivery::Synced);
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 0));
    let item = h.item("cal1", "a");
    let on_provider = h.fake.object(&cal("cal1"), &RemoteKey("a".into())).unwrap();
    assert_eq!(item.validator, on_provider.validator, "the stored state is the provider's");

    // The provider's echo of our write: nothing changes, nothing is journalled.
    let head = h.store().head().unwrap();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.fake.calls().deltas > calls.deltas, "the echo was read");
    assert_eq!(h.store().head().unwrap(), head, "the echo adds no journal entry");
}

#[tokio::test]
async fn pending_mutations_of_a_placement_leave_as_one_write() {
    let (h, e, rev, log) = delivering().await;
    let one = projected(&h, &log, retitle(e, rev, "one")).await;
    let two = projected(&h, &log, retitle(e, rev + 1, "two")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "coalesced");
    assert_eq!(remote(&h, "a")["title"], "two");
    assert_eq!(states(&h, one), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, two), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn placements_deliver_concurrently() {
    let h = H::new();
    h.put_at("a", 1);
    h.put_at("b", 2);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    for key in ["a", "b"] {
        let e = h.entity_of("cal1", key);
        projected(&h, &log, retitle(e, stored(&h, e).rev, "renamed")).await;
    }
    h.fake.hold(Op::Apply);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    // Both writes are at the provider at once.
    until(|| h.fake.calls().apply == 2).await;
    h.fake.release(Op::Apply);
    run.await.unwrap().unwrap();
    assert_eq!(remote(&h, "a")["title"], "renamed");
    assert_eq!(remote(&h, "b")["title"], "renamed");
}

#[tokio::test]
async fn different_fields_merge_and_are_sent_again() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    h.engine.deliver(TENANT).await.unwrap();

    assert_eq!(h.fake.calls().apply, 2, "a conflict, then the merged write");
    let doc = remote(&h, "a");
    assert_eq!((doc["title"].as_str(), doc["description"].as_str()), (Some("ours"), Some("theirs")));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert!(h.store().conflicts(e).unwrap().is_empty(), "nothing lost");
    let v = stored(&h, e);
    assert_eq!(title(&v), "ours");
}

#[tokio::test]
async fn the_same_field_keeps_theirs_and_records_ours() {
    let (h, e, rev, log) = delivering().await;
    projected(&h, &log, retitle(e, rev, "ours")).await;
    change_remote(&h, "a", "v2", |d| d["title"] = json!("theirs"));
    h.engine.deliver(TENANT).await.unwrap();

    assert_eq!(remote(&h, "a")["title"], "theirs");
    assert_eq!(title(&stored(&h, e)), "theirs");
    let rows = h.store().conflicts(e).unwrap();
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.field, "title");
    assert_eq!(r.ours.as_ref().map(|v| v.get()), Some("\"ours\""));
    assert_eq!(r.theirs.as_ref().map(|v| v.get()), Some("\"theirs\""));
}

#[tokio::test]
async fn an_update_against_a_delete_is_a_conflict() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    h.engine.deliver(TENANT).await.unwrap();

    assert!(stored(&h, e).tombstone, "the deletion wins");
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    let rows = h.store().conflicts(e).unwrap();
    assert!(rows.iter().any(|r| r.field.is_empty()), "{rows:?}");
    assert!(h.store().due_deliveries(100).unwrap().is_empty());
}

#[tokio::test]
async fn conflicts_stop_after_three_rounds() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    for _ in 0..4 {
        h.fake.script_apply(ApplyOutcome::conflict(None));
    }
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 3);
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert_eq!(delivery(&h, e), Delivery::Conflict);
}

#[tokio::test]
async fn an_uncertain_write_is_located_not_sent_again() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 1));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

#[tokio::test]
async fn a_sent_delivery_after_a_restart_is_located_first() {
    // The write went through, the process died before the answer.
    let (mut h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    log.sent(&h);
    log.apply(&h);
    change_remote(&h, "a", "v9", |d| d["title"] = json!("renamed"));
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (0, 1), "found, not applied");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.item("cal1", "a").validator.0, "v9");

    // It did not go through: `locate` finds the old state, then `apply`.
    let rev = stored(&h, e).rev;
    let m = projected(&h, &log, retitle(e, rev, "again")).await;
    log.sent(&h);
    log.apply(&h);
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 2));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "again");
}

#[tokio::test]
async fn a_rejected_delivery_compensates() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "refused")).await;
    let head = h.store().head().unwrap();
    h.fake
        .script_apply(ApplyOutcome::rejected(Rejection::Other("no".into())));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    let v = stored(&h, e);
    assert_eq!(title(&v), "", "back to the provider's state");
    assert_eq!(v.placements[0].delivery, Delivery::Failed);
    let changed = h.store().changes(head, 100).unwrap().changes;
    assert!(
        changed.iter().any(|c| c.target == ChangeTarget::Entity(e)),
        "{changed:?}"
    );
}

#[tokio::test]
async fn a_create_carries_updated_from_the_clock() {
    let (h, _, _, log) = delivering().await;
    let id = EntityId::from_u128(0x7001);
    let doc = json!({
        "uid": "new", "start": "2026-01-02T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"
    });
    let m = projected(
        &h,
        &log,
        Proposal {
            entity: id,
            kind: EntityKind::Event,
            op: MutationOp::Create { collection: h.col("cal1") },
            base_rev: None,
            patch: patch(doc),
        },
    )
    .await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let key = h.store().deliveries_of(m).unwrap()[0]
        .remote_key
        .clone()
        .expect("a create names its key");
    let sent = remote(&h, &key.0);
    assert_eq!(sent["uid"], "new");
    assert_eq!(sent["updated"], json!(h.clock_now()));
    assert!(!h.item("cal1", &key.0).validator.0.is_empty(), "no longer provisional");
}

#[tokio::test]
async fn reauth_fails_the_delivery_until_a_new_sign_in() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.fail(
        Op::Apply,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    );
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(h.store().revivable(&["reauth_required"]).unwrap().len(), 1);
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    assert_ne!(state, musubi_model::control::AccountState::Active);

    // A new sign-in: the discovery activates the account and revives it.
    h.control
        .set_account_state(ACCOUNT, musubi_model::control::AccountState::Connecting)
        .unwrap();
    h.connect_and_sync().await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

#[tokio::test]
async fn the_worker_wakes_on_projection() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let inner = records(&log, &h);
    h.engine.record_log(Arc::new(move |cmd: Cmd| {
        let outcome = matches!(cmd.kind, CmdKind::Outcome);
        let pos = inner(cmd)?;
        if outcome {
            let _ = tx.send(std::time::Instant::now());
        }
        Ok(pos)
    }));
    let _worker = h.engine.start_delivery();
    let acc = h.engine.accept(TENANT, retitle(e, rev, "woken"), log.submit()).await.unwrap();
    log.apply(&h);
    let start = std::time::Instant::now();
    h.engine.project(TENANT).await.unwrap();
    let done = rx.recv().await.unwrap();
    // The recovery pass runs every 15 s: this is the wake.
    assert!(done - start < Duration::from_secs(5), "{:?}", done - start);
    assert_eq!(states(&h, acc.pos), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn an_incoming_change_before_delivery_merges_with_ours() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    // The provider's change arrives before the delivery: it must not
    // replace ours, and ours must not undo it.
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let v = stored(&h, e);
    assert_eq!(title(&v), "ours", "the incoming page kept ours");
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "based on the provider's new state");
    let doc = remote(&h, "a");
    assert_eq!((doc["title"].as_str(), doc["description"].as_str()), (Some("ours"), Some("theirs")));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn the_first_exception_is_sent_as_a_whole_member() {
    let (h, _, _, log) = delivering().await;
    h.put(
        "cal1",
        "r",
        "v1",
        &ev(json!({
            "uid": "r", "start": "2026-12-01T09:00:00", "timeZone": "Etc/UTC",
            "duration": "PT1H", "recurrenceRules": ["FREQ=DAILY"]
        })),
        None,
    );
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let e = h.entity_of("cal1", "r");
    let p = Proposal {
        patch: patch(json!({ "recurrenceOverrides": { "2026-12-02T09:00:00": { "title": "Moved" } } })),
        ..retitle(e, stored(&h, e).rev, "")
    };
    let m = projected(&h, &log, p).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "r")["recurrenceOverrides"]["2026-12-02T09:00:00"]["title"], "Moved");
}
