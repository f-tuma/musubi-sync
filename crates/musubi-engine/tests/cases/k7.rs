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
    h.fake.reached(Op::Apply, 2).await;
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
    let r = &rows[0].1;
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
    assert!(rows.iter().any(|(_, r)| r.field.is_empty()), "{rows:?}");
    assert!(h.store().due_deliveries(100).unwrap().is_empty());
}

#[tokio::test]
async fn conflicts_stop_after_three_rounds() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    for round in 1..=4 {
        let d = json!(format!("theirs {round}"));
        change_remote(&h, "a", &format!("v1{round}"), |doc| doc["description"] = d);
        let now = h.fake.object(&cal("cal1"), &RemoteKey("a".into()));
        h.fake.script_apply(ApplyOutcome::conflict(now));
    }
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 3);
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert_eq!(delivery(&h, e), Delivery::Conflict);
}

/// Refused over the very version the provider still shows, as beside a
/// lagging answer: the write waits, and it ends once it never goes through.
#[tokio::test]
async fn a_write_refused_over_the_version_shown_is_tried_later() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    h.fake.script_apply(ApplyOutcome::conflict(None));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!((h.fake.calls().apply, delivery(&h, e)), (1, Delivery::Pending));
    h.advance(Duration::from_secs(1000));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "ours");

    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    for _ in 0..20 {
        h.fake.script_apply(ApplyOutcome::conflict(None));
    }
    for _ in 0..20 {
        h.engine.deliver(TENANT).await.unwrap();
        h.advance(Duration::from_secs(1000));
    }
    assert_eq!(h.fake.calls().apply, 9, "bounded");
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
    sent_and_unresolved(&h).await;
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 2), "found, not applied again");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let on_provider = h.fake.object(&cal("cal1"), &RemoteKey("a".into())).unwrap();
    assert_eq!(h.item("cal1", "a").validator, on_provider.validator);

    // It did not go through: `locate` finds the old state, then `apply`.
    let rev = stored(&h, e).rev;
    let m = projected(&h, &log, retitle(e, rev, "again")).await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    h.fake.fail(Op::Locate, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (3, 4));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "again");
}

/// A durable `Sent` without a write (`settle`'s, before its outcome) handed
/// nothing to the provider: after a restart there is nothing to locate.
#[tokio::test]
async fn a_sent_without_a_write_is_not_located() {
    let (mut h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    log.sent(&h);
    log.apply(&h);
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 0));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// The process dies between `settle`'s `Sent` and its outcome: the delivery
/// is `sent` without a write, and is settled after the restart without
/// `locate` or a write.
#[tokio::test]
async fn a_crash_between_a_synthetic_sent_and_its_outcome() {
    let (mut h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    // The provider has our title already: nothing to send, settled at once.
    change_remote(&h, "a", "v2", |d| d["title"] = json!("renamed"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let inner = records(&log, &h);
    h.engine.record_log(Arc::new(move |cmd: Cmd| match cmd.kind {
        CmdKind::Outcome => Err(EngineError::Stopped),
        _ => inner(cmd),
    }));
    h.engine.deliver(TENANT).await.unwrap();
    let row = h.store().deliveries_of(m).unwrap().remove(0);
    assert_eq!((row.state, row.sent), (DeliveryState::Sent, None), "no outcome");

    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (0, 0));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

/// The `reason` of the last outcome recorded for `m`.
fn reason(log: &Log, m: Pos) -> Option<String> {
    let l = log.0.lock().unwrap();
    let o = l
        .iter()
        .rev()
        .filter(|(_, c)| c.kind == CmdKind::Outcome)
        .map(|(_, c)| OutcomeBody::decode(&c.body).unwrap())
        .find(|o| o.mutation == m)?;
    let v: serde_json::Value = serde_json::from_str(o.outcome?.get()).unwrap();
    v["reason"].as_str().map(str::to_owned)
}

fn sents(log: &Log) -> usize {
    log.0.lock().unwrap().iter().filter(|(_, c)| c.kind == CmdKind::Sent).count()
}

/// A write whose body `locate` could not be asked about after a restart
/// fails before anything is recorded or sent.
#[tokio::test]
async fn a_write_that_cannot_be_kept_fails_unsupported() {
    let (mut h, e, rev, log) = delivering().await;
    let canonical = musubi_engine::WriteFn::of::<Event, CanonicalCodec>();
    let binary = musubi_engine::WriteFn {
        encode: |_, _| {
            Ok(Raw {
                media_type: musubi_model::remote::MediaType::Json,
                body: vec![0xff, 0xfe],
            })
        },
        project: canonical.project,
    };
    let codecs = Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(binary),
        ..Codecs::default()
    };
    h.engine = h.engine_codecs(h.vault.clone(), codecs);
    h.engine.record_log(records(&log, &h));
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, m).as_deref(), Some("unsupported"));
    assert_eq!(sents(&log), 0, "nothing recorded");
    assert_eq!(h.fake.calls().apply, 0, "nothing sent");
}

/// A write the accept log would refuse as a `Sent` fails visibly instead of
/// waiting forever.
#[tokio::test]
async fn a_write_too_large_to_record_fails_unsupported() {
    let (h, e, _, log) = delivering().await;
    // A large provider object (an inline attachment, say): our small edit
    // goes out as its whole body.
    let big = "x".repeat(musubi_model::store::MAX_CMD_BODY);
    change_remote(&h, "a", "v2", |d| d["description"] = json!(big));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, m).as_deref(), Some("unsupported"));
    assert_eq!(sents(&log), 0, "nothing recorded");
    assert_eq!(h.fake.calls().apply, 0, "nothing sent");
}

/// A field the codec's projection drops is refused before anything is
/// logged. If a mutation accepted earlier (by a codec that kept the field)
/// meets it only at delivery, the mutation fails visibly and the entity goes
/// back to the provider's state: it never ends synced without the field.
#[tokio::test]
async fn a_field_the_projection_drops_is_refused_and_never_synced() {
    let (mut h, e, rev, log) = delivering().await;
    let described = |rev| Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(rev),
        patch: patch(json!({ "description": "lost", "title": "kept" })),
    };
    let m = projected(&h, &log, described(rev)).await;
    let canonical = musubi_engine::WriteFn::of::<Event, CanonicalCodec>();
    let codecs = Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(musubi_engine::WriteFn {
            encode: canonical.encode,
            project: |v| {
                let mut v = v.clone();
                v.as_object_mut()?.remove("description");
                Some(v)
            },
        }),
        ..Codecs::default()
    };
    h.engine = h.engine_codecs(h.vault.clone(), codecs);
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, m).as_deref(), Some("unsupported"));
    assert_eq!(h.fake.calls().apply, 0, "nothing sent");
    let v = stored(&h, e);
    assert_eq!(title(&v), "", "back to the provider's state");

    let r = h
        .engine
        .accept(TENANT, described(v.rev), |body| -> Result<musubi_engine::Submitted<EngineError>, EngineError> {
            body()?;
            panic!("a body to log")
        })
        .await;
    match r {
        Err(EngineError::Mutation(MutationError::UnsupportedField { fields })) => {
            assert_eq!(fields, ["description"]);
        }
        r => panic!("{r:?}"),
    }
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
    // To the second: iCalendar's DTSTAMP holds no fraction.
    let second = jiff::Timestamp::from_second(h.clock_now().as_second()).unwrap();
    assert_eq!(sent["updated"], json!(second));
    assert!(!h.item("cal1", &key.0).validator.0.is_empty(), "no longer provisional");
}

/// A create delivered after a full read started, which its listing does not
/// show, survives the read below the deletion guard's threshold.
#[tokio::test]
async fn a_full_read_listed_before_a_delivered_create_keeps_it() {
    let h = H::with(|c| c.guard_threshold = 20);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    h.fake.hold_full_reads();
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 2).await;

    let id = EntityId::from_u128(0x7002);
    let doc = json!({
        "uid": "new", "start": "2026-01-02T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"
    });
    let create = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(doc),
    };
    let m = projected(&h, &log, create).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let key = h.store().deliveries_of(m).unwrap()[0].remote_key.clone().unwrap();
    // The held read's listing was taken before the write.
    h.fake.hide_from_reads(&cal("cal1"), &key);
    h.fake.release_full_reads();
    run.await.unwrap().unwrap();

    assert!(h.collection("cal1").unwrap().active_read.is_none(), "the read finished");
    assert!(!stored(&h, id).tombstone, "the delivered create survives");
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}

#[tokio::test]
async fn reauth_after_sent_waits_and_resumes_with_locate() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.fail(
        Op::Apply,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    );
    h.engine.deliver(TENANT).await.unwrap();
    // `Sent` is durable: the delivery never fails, the account is marked.
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    assert_ne!(state, musubi_model::control::AccountState::Active);

    // A new sign-in: the discovery activates the account; `locate` first.
    sign_in_again(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (2, 1));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// Edits accepted while the account needs a sign-in: told so at once, never
/// left `pending`, and sent once by the sign-in. A write that may have
/// reached the provider keeps waiting for its `locate`.
#[tokio::test]
async fn an_edit_accepted_without_a_sign_in_fails_until_the_sign_in() {
    let (h, e, rev, log) = delivering().await;
    let sent = projected(&h, &log, retitle(e, rev, "renamed")).await;
    let refused = SyncError::ReauthRequired {
        reason: ReauthReason::Rejected,
    };
    h.fake.fail(Op::Apply, refused);
    h.engine.deliver(TENANT).await.unwrap();
    let edit = projected(&h, &log, retitle(e, stored(&h, e).rev, "again")).await;
    h.engine.deliver(TENANT).await.unwrap();
    let records = log.0.lock().unwrap().len();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(log.0.lock().unwrap().len(), records, "failed once, not on each pass");
    assert_eq!(states(&h, sent), vec![DeliveryState::Sent]);
    let d = h.store().deliveries_of(edit).unwrap().remove(0);
    assert_eq!(d.state, DeliveryState::Failed);
    let outcome: serde_json::Value =
        serde_json::from_str(&d.outcome.expect("a reason")).unwrap();
    assert_eq!(outcome["reason"], "reauth_required");
    assert_eq!(delivery(&h, e), Delivery::Failed);
    assert_eq!(h.fake.calls().apply, 1, "nothing more was tried");

    sign_in_again(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, sent), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, edit), vec![DeliveryState::Synced]);
    assert_eq!(delivery(&h, e), Delivery::Synced);
    assert_eq!(remote(&h, "a")["title"], "again");
    assert_eq!(h.fake.calls().apply, 2, "the sign-in sends one write");
}

async fn sign_in_again(h: &H) {
    h.control
        .set_account_state(ACCOUNT, musubi_model::control::AccountState::Connecting)
        .unwrap();
    h.connect_and_sync().await;
}

/// The write went through and its answer was lost; `locate` could not tell
/// yet: the delivery stays `sent`, its write in the accept log.
async fn sent_and_unresolved(h: &H) {
    h.fake.lose_apply_reply();
    h.fake.fail(Op::Locate, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
}

#[tokio::test]
async fn a_locate_error_never_fails_the_delivery() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    h.fake.fail(
        Op::Locate,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    );
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    assert_ne!(state, musubi_model::control::AccountState::Active, "marked like apply");
    sign_in_again(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 2), "found, never applied again");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn locate_asks_about_the_write_that_was_sent() {
    let (mut h, e, rev, log) = delivering().await;
    let first = projected(&h, &log, retitle(e, rev, "renamed")).await;
    sent_and_unresolved(&h).await;
    let sent = h.store().deliveries_of(first).unwrap().remove(0);
    assert!(sent.sent.is_some(), "the write is in the accept log");
    // A newer edit before the restart: the entity no longer is what was sent.
    let second = projected(&h, &log, retitle(e, stored(&h, e).rev, "again")).await;
    h.advance(Duration::from_secs(60));
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    // Found as sent, then the newer edit goes out: no second write of the first.
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (2, 2));
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, second), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "again");
}

#[tokio::test]
async fn a_revert_of_a_sent_edit_is_sent() {
    let (h, e, rev, log) = delivering().await;
    let edit = projected(&h, &log, retitle(e, rev, "renamed")).await;
    sent_and_unresolved(&h).await;
    assert_eq!(remote(&h, "a")["title"], "renamed", "it went through");
    let revert = projected(&h, &log, retitle(e, stored(&h, e).rev, "")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(remote(&h, "a")["title"], "", "the revert reached the provider");
    assert_eq!(states(&h, edit), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, revert), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn a_sent_create_deleted_since_is_deleted_on_the_provider() {
    let (h, _, _, log) = delivering().await;
    let id = EntityId::from_u128(0x7002);
    let doc = serde_json::to_value(single("new", h.clock_now())).unwrap();
    let create = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(doc),
    };
    let m = projected(&h, &log, create).await;
    let key = h.store().deliveries_of(m).unwrap()[0].remote_key.clone().unwrap();
    sent_and_unresolved(&h).await;
    assert!(h.fake.object(&cal("cal1"), &key).is_some(), "it went through");
    let delete = Proposal {
        entity: id,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(stored(&h, id).rev),
        patch: serde_json::Map::new(),
    };
    let d = projected(&h, &log, delete).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert!(h.fake.object(&cal("cal1"), &key).is_none(), "deleted on the provider");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
}

#[tokio::test]
async fn a_stale_sent_delivery_is_a_conflict_once_resolved() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    h.fake.fail(Op::Locate, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    // The provider deletes the event: our update no longer applies.
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let flagged = h.store().deliveries_of(m).unwrap().remove(0);
    assert_eq!((flagged.state, flagged.stale), (DeliveryState::Sent, true));
    h.engine.deliver(TENANT).await.unwrap();
    // The object is gone: nothing to locate, and never sent again.
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 1));
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert!(!h.store().conflicts(e).unwrap().is_empty());
}

#[tokio::test]
async fn an_applied_write_not_read_back_stays_sent() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    // Answered without a body (not written here), and the read back fails.
    h.fake.script_apply(ApplyOutcome::applied_without_body(None));
    h.fake.fail(Op::Fetch, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Sent], "not settled blind");
    // `locate` finds the old state: sent again.
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// An expired token on the read back of an applied write is refreshed once,
/// as for `apply` and `locate`, and the write is delivered.
#[tokio::test]
async fn an_unauthorized_read_back_refreshes_the_token_and_delivers() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::applied_without_body(None));
    change_remote(&h, "a", "v2", |d| d["title"] = json!("renamed"));
    h.fake.fail(Op::Fetch, SyncError::Unauthorized);
    let before = h.fake.calls().refresh;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().refresh, before + 1);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 0));
}

/// A read back of an applied write that will not pass delivers the write,
/// never sends it again nor leaves it waiting.
#[tokio::test]
async fn a_permanent_read_back_error_delivers_the_applied_write() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::applied_without_body(None));
    h.fake.fail(Op::Fetch, SyncError::Permanent("forbidden".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 0), "not sent again");
}

/// `locate` failing for good never fails the delivery, and does not hide it
/// either: it is left to the application as `uncertain`, with the error.
#[tokio::test]
async fn a_permanent_locate_error_leaves_the_delivery_uncertain() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    h.fake.fail(Op::Locate, SyncError::Permanent("no".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
    assert_eq!(reason(&log, m).as_deref(), Some("locate_failed"));
    assert_eq!(delivery(&h, e), Delivery::Uncertain);
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (1, 1));
}

/// A rate limit on the read back after a `Conflict` blocks the account like
/// one from any other call.
#[tokio::test]
async fn a_rate_limited_read_back_after_a_conflict_blocks_the_account() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::conflict(None));
    let retry_after = Some(Duration::from_secs(60));
    h.fake.fail(Op::Fetch, SyncError::RateLimited { retry_after });
    h.engine.deliver(TENANT).await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "blocked until the limit passes");
    h.advance(Duration::from_secs(61));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// A read back after a `Conflict` that fails for good is not a refusal of
/// our write: the edit is kept and the delivery waits, never compensated.
#[tokio::test]
async fn a_permanent_read_back_after_a_conflict_keeps_the_edit() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::conflict(None));
    h.fake.fail(Op::Fetch, SyncError::Permanent("no".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Sent], "not failed");
    assert_eq!(title(&stored(&h, e)), "renamed", "not compensated");
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

#[tokio::test]
async fn a_permanent_error_compensates_like_a_rejection() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "refused")).await;
    h.fake.fail(Op::Apply, SyncError::Permanent("no".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(title(&stored(&h, e)), "", "back to the provider's state");
}

/// An edit that failed for want of consent survives a provider change and
/// goes out on revival (docs/plan/phase3.md 5.2, the `failed → sent` move).
#[tokio::test]
async fn a_revived_edit_is_sent_after_an_incoming_change() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    let failed = OutcomeBody {
        mutation: m,
        placement: stored(&h, e).placements[0].id,
        state: DeliveryState::Failed,
        outcome: Some(serde_json::value::to_raw_value(&json!({ "reason": "missing_scope" })).unwrap()),
    };
    records(&log, &h)(Cmd {
        tenant: TENANT,
        kind: CmdKind::Outcome,
        body: failed.encode().unwrap(),
    })
    .unwrap();
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let doc = remote(&h, "a");
    assert_eq!((doc["title"].as_str(), doc["description"].as_str()), (Some("renamed"), Some("theirs")));
}

#[tokio::test(start_paused = true)]
async fn the_worker_wakes_on_projection() {
    let (h, e, rev) = synced().await;
    let log = Log::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let inner = records(&log, &h);
    h.engine.record_log(Arc::new(move |cmd: Cmd| {
        let outcome = matches!(cmd.kind, CmdKind::Outcome);
        let pos = inner(cmd)?;
        if outcome {
            let _ = tx.send(tokio::time::Instant::now());
        }
        Ok(pos)
    }));
    let _worker = h.engine.start_delivery();
    let acc = h.engine.accept(TENANT, retitle(e, rev, "woken"), log.submit()).await.unwrap();
    log.apply(&h);
    let start = tokio::time::Instant::now();
    h.engine.project(TENANT).await.unwrap();
    let done = rx.recv().await.unwrap();
    // Paused time moves only to a due timer: the recovery pass (15 s) did not run.
    assert!(done - start < Duration::from_secs(15), "{:?}", done - start);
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

/// `Codecs::exceptions` of a provider naming each changed occurrence
/// `<series>_x`, as Google names its instances.
fn handed(req: &musubi_model::write::WriteRequest) -> Vec<(RemoteKey, String)> {
    let musubi_model::write::WriteOp::Update { target, body, .. } = &req.op else {
        return Vec::new();
    };
    let doc: serde_json::Value = serde_json::from_slice(&body.body).unwrap();
    let rids = doc["recurrenceOverrides"].as_object().cloned().unwrap_or_default();
    rids.into_iter()
        .map(|(rid, _)| (RemoteKey(format!("{}_x", target.key.0)), rid))
        .collect()
}

/// An edit of an occurrence accepted but not yet projected when its series
/// hands the occurrence over is checked all the same: a conflict, never
/// reported delivered while the provider keeps the exception.
#[tokio::test]
async fn an_unprojected_edit_of_a_handed_over_occurrence_is_a_conflict() {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(
        h.vault.clone(),
        Codecs {
            event: Some(DecodeFn::of::<CanonicalCodec>()),
            event_write: Some(musubi_engine::WriteFn::of::<Event, CanonicalCodec>()),
            exceptions: Some(handed),
            ..Codecs::default()
        },
    );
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
    // The provider's exception the write makes.
    let mut x = a.clone();
    x["uid"] = a["uid"].clone();
    x["recurrenceId"] = json!(rid);
    x["title"] = json!("A");
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    // Accepted, unprojected: it takes the override away again.
    let second = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(rev + 1),
        patch: patch(json!({ format!("recurrenceOverrides/{rid}"): null })),
    };
    let second = h.engine.accept(TENANT, second, log.submit()).await.unwrap().pos;
    log.apply(&h);
    // Projected only once the hand-over reads the exception back.
    let fetched = h.fake.calls().fetch;
    let (done, ()) = tokio::join!(h.engine.deliver(TENANT), async {
        until(|| h.fake.calls().fetch > fetched).await;
        h.engine.project(TENANT).await.unwrap();
    });
    done.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, second), vec![DeliveryState::Conflict]);
    let doc: serde_json::Value =
        serde_json::from_str(stored(&h, e).canonical.unwrap().get()).unwrap();
    assert!(doc.get("recurrenceOverrides").is_none(), "{doc}");
    assert_eq!(remote(&h, "a_x")["title"], "A", "the provider keeps it");
}

/// A hand-over that cannot finish (an edit of the series accepted between
/// the wait and the write, held here at an already projected position so
/// every attempt meets it) writes nothing: the occurrence stays in the
/// series alone, never also as the exception's own item.
#[tokio::test]
async fn a_hand_over_that_cannot_finish_writes_no_exception() {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(
        h.vault.clone(),
        Codecs {
            event: Some(DecodeFn::of::<CanonicalCodec>()),
            event_write: Some(musubi_engine::WriteFn::of::<Event, CanonicalCodec>()),
            exceptions: Some(handed),
            ..Codecs::default()
        },
    );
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
    let mut x = a.clone();
    x["recurrenceId"] = json!(rid);
    x["title"] = json!("A");
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    let edit = retitle(e, rev + 1, "B");
    let held = move |body: musubi_engine::Body<'_>| {
        body()?;
        Ok::<_, EngineError>(Submitted::New {
            pos: first,
            wait: Box::new(|| Ok(())),
        })
    };
    h.engine.accept(TENANT, edit, held).await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Sent]);
    let items = h
        .store()
        .items_by_remote(h.col("cal1"), &[RemoteKey("a_x".into())])
        .unwrap();
    assert!(items.is_empty(), "the exception is no item of its own yet");
    let doc: serde_json::Value =
        serde_json::from_str(stored(&h, e).canonical.unwrap().get()).unwrap();
    assert_eq!(doc["recurrenceOverrides"][&rid]["title"], "A", "{doc}");
}
