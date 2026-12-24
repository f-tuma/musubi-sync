// What a power loss may keep of a delivery whose `Outcome` was not synced yet
// (docs/plan/phase3.md 4.1): the log loses the records it holds, `main.db` and
// everything the log was asked to sync stay.

use musubi_engine::Durable;
use musubi_model::store::{Answer, PlacementWrite, ProjectionWrite, Settled};

/// The records the log holds for its next sync: not in the outbox either, as
/// the applier gets durable batches only.
type Held = Arc<Mutex<Vec<Cmd>>>;

/// The records of `log` with the ones for later kept in the returned list.
fn holding(h: &H, log: &Log) -> Held {
    let (now, held) = (records(log, h), Held::default());
    let later = held.clone();
    h.engine.record_log(Arc::new(move |cmd: Cmd, durable| match durable {
        Durable::Now => now(cmd, durable),
        Durable::Later => {
            assert_eq!(cmd.kind, CmdKind::Outcome, "only an outcome may wait");
            later.lock().unwrap().push(cmd);
            Ok(Pos(0))
        }
    }));
    held
}

/// The power goes: what was held is lost, and the node starts again.
fn power_lost(h: &mut H, log: &Log) {
    h.engine = h.restart();
    h.engine.record_log(records(log, h));
}

/// The outcomes of `m` in the log.
fn outcomes(log: &Log, m: Pos) -> Vec<DeliveryState> {
    let l = log.0.lock().unwrap();
    l.iter()
        .filter(|(_, c)| c.kind == CmdKind::Outcome)
        .map(|(_, c)| OutcomeBody::decode(&c.body).unwrap())
        .filter(|o| o.mutation == m)
        .map(|o| o.state)
        .collect()
}

/// After a power loss every one of `ms` is `synced` before the worker runs, and
/// the worker records just that, asking the provider for nothing.
async fn ends_from_main_db(h: &mut H, log: &Log, ms: &[Pos]) {
    let before = h.fake.calls();
    power_lost(h, log);
    let waiting: Vec<Pos> = h.store().unrecorded().unwrap().iter().map(|r| r.mutation).collect();
    assert_eq!(waiting, ms);
    for _ in 0..2 {
        for m in ms {
            assert_eq!(states(h, *m), vec![DeliveryState::Synced]);
        }
        h.engine.deliver(TENANT).await.unwrap();
        let calls = h.fake.calls();
        assert_eq!((calls.apply, calls.locate), (before.apply, before.locate), "never sent again");
        for m in ms {
            assert_eq!(outcomes(log, *m), vec![DeliveryState::Synced], "recorded once");
        }
        assert_eq!(h.store().unrecorded().unwrap(), []);
    }
}

#[tokio::test]
async fn a_lost_outcome_is_recorded_from_main_db() {
    let (mut h, e, rev, log) = delivering().await;
    let held = holding(&h, &log);
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced], "without waiting for the outcome");
    // The process that recorded it does not record it again.
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!((held.lock().unwrap().len(), outcomes(&log, m)), (1, vec![]));
    ends_from_main_db(&mut h, &log, &[m]).await;
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

#[tokio::test]
async fn lost_outcomes_of_two_edits_and_a_delete() {
    let (mut h, e, rev, log) = delivering().await;
    holding(&h, &log);
    let mut ms = vec![projected(&h, &log, retitle(e, rev, "one")).await];
    h.engine.deliver(TENANT).await.unwrap();
    ms.push(projected(&h, &log, retitle(e, stored(&h, e).rev, "two")).await);
    h.engine.deliver(TENANT).await.unwrap();
    let delete = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(stored(&h, e).rev),
        patch: serde_json::Map::new(),
    };
    ms.push(projected(&h, &log, delete).await);
    h.engine.deliver(TENANT).await.unwrap();
    assert!(h.fake.object(&cal("cal1"), &RemoteKey("a".into())).is_none());
    ends_from_main_db(&mut h, &log, &ms).await;
}

/// A poll that takes in a later change of the item leaves the proof as it is:
/// ours arrived, and theirs stays.
#[tokio::test]
async fn a_lost_outcome_with_a_later_change_of_the_item() {
    let (mut h, e, rev, log) = delivering().await;
    holding(&h, &log);
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    change_remote(&h, "a", "v9", |d| d["title"] = json!("theirs"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.item("cal1", "a").validator, musubi_model::Validator("v9".into()));
    ends_from_main_db(&mut h, &log, &[m]).await;
    assert_eq!(remote(&h, "a")["title"], "theirs");
}

/// The provider has the write, but `main.db` lost its answer: nothing else
/// there ends the delivery, whatever it says of the item. It is located.
#[tokio::test]
async fn an_answer_lost_with_its_outcome_is_located() {
    let mut h = H::new();
    h.put_at("a", 1);
    h.put_at("b", 2);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    let e = h.entity_of("cal1", "a");
    let other = stored(&h, h.entity_of("cal1", "b")).placements[0].id;
    let rev = stored(&h, e).rev;
    let first = projected(&h, &log, retitle(e, rev, "first")).await;
    h.engine.deliver(TENANT).await.unwrap();
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "renamed")).await;
    sent_and_unresolved(&h).await;
    let row = h.store().deliveries_of(m).unwrap().remove(0);
    let at = row.sent_at.expect("sent");
    // The proofs of another write, of an earlier send of this one and of
    // another placement.
    let earlier = at - jiff::SignedDuration::from_micros(1);
    for (placement, mutation, sent_at) in [
        (row.placement, first, at),
        (row.placement, m, earlier),
        (other, m, at),
    ] {
        let w = ProjectionWrite {
            through: None,
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: vec![PlacementWrite {
                placement,
                stored: None,
                gone: false,
                versions: None,
                delivered_hash: None,
                delivery: None,
                settled: vec![Settled { mutation, answer: Answer::Applied { sent_at } }],
            }],
        };
        h.store().project(&w).unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Sent], "not told as synced");
    }
    // A poll takes in the item with our own text.
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    power_lost(&mut h, &log);
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    assert_eq!((h.store().unrecorded().unwrap(), outcomes(&log, m)), (vec![], vec![]));
    let before = h.fake.calls();
    h.engine.deliver(TENANT).await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (before.apply, before.locate + 1));
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

/// A refusal and the entity without the refused edit are one step: whoever
/// reads before the outcome is recorded sees both, and so does the node that
/// starts after a kill there. It records that refusal and sends nothing.
#[tokio::test]
async fn a_refusal_and_the_entity_without_the_edit_are_one_step() {
    let (mut h, e, rev, log) = delivering().await;
    let title = stored(&h, e).canonical.unwrap().get().to_owned();
    let m = projected(&h, &log, retitle(e, rev, "refused")).await;
    let (now, store) = (records(&log, &h), Mutex::new(h.store()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let between = seen.clone();
    h.engine.record_log(Arc::new(move |cmd: Cmd, durable| {
        if cmd.kind != CmdKind::Outcome {
            return now(cmd, durable);
        }
        // The step before is done; the power goes before the outcome.
        let s = store.lock().unwrap();
        let state = s.deliveries_of(m)?[0].state;
        let doc = s.entity(e, Include::default())?.unwrap().canonical.unwrap();
        let waits = s.outstanding(e)?.len();
        between.lock().unwrap().push((state, doc.get().to_owned(), waits));
        Err(EngineError::Stopped)
    }));
    h.fake.script_apply(ApplyOutcome::rejected(Rejection::Other("no".into())));
    let _ = h.engine.deliver(TENANT).await;
    let want = (DeliveryState::Failed, title.clone(), 0);
    assert_eq!(*seen.lock().unwrap(), [want]);
    assert_eq!(outcomes(&log, m), []);

    let before = h.fake.calls();
    power_lost(&mut h, &log);
    for _ in 0..2 {
        h.engine.deliver(TENANT).await.unwrap();
        let row = h.store().deliveries_of(m).unwrap().remove(0);
        assert_eq!(row.state, DeliveryState::Failed);
        let o: serde_json::Value = serde_json::from_str(&row.outcome.unwrap()).unwrap();
        assert_eq!(o["reason"], "rejected", "{o}");
        assert_eq!(outcomes(&log, m), [DeliveryState::Failed], "recorded once");
        assert_eq!(stored(&h, e).canonical.unwrap().get(), title);
    }
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (before.apply, before.locate), "never sent again");
    assert_eq!(h.store().unrecorded().unwrap(), []);
}

/// Every other end of a delivery is in no other file: it never waits.
#[tokio::test]
async fn other_outcomes_are_durable_at_once() {
    let rejected = ApplyOutcome::rejected(Rejection::Other("no".into()));
    for (outcome, end) in [
        (rejected, DeliveryState::Failed),
        (ApplyOutcome::Uncertain, DeliveryState::Uncertain),
    ] {
        let (h, e, rev, log) = delivering().await;
        let held = holding(&h, &log);
        let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
        h.fake.script_apply(outcome);
        h.fake.fail(Op::Locate, SyncError::Permanent("no".into()));
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!((outcomes(&log, m), held.lock().unwrap().len()), (vec![end], 0));
    }
    let (h, e, rev, log) = delivering().await;
    let held = holding(&h, &log);
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    change_remote(&h, "a", "v2", |d| d["title"] = json!("theirs"));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!((outcomes(&log, m), held.lock().unwrap().len()), (vec![DeliveryState::Conflict], 0));
}
