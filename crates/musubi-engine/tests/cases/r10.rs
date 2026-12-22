// Risk R10 (docs/plan/phase3.md): the conflict rows a compensating
// projection (`project::recompute`) writes name the mutations they settle,
// so a crash between `main.db` and the stale marks still settles them
// `conflict`. Uses the delivery harness of `k7.rs`.

/// `an_unprojected_edit_of_a_handed_over_occurrence_is_a_conflict` with the
/// hand-over's stale marks lost, as a crash right after its `main.db`
/// commit leaves them: the delivery of the stale edit still ends `conflict`.
#[tokio::test]
async fn a_hand_over_conflict_settles_its_delivery_without_the_stale_mark() {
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
    let second = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(rev + 1),
        patch: patch(json!({ format!("recurrenceOverrides/{rid}"): null })),
    };
    let second = h.engine.accept(TENANT, second, log.submit()).await.unwrap().pos;
    log.apply(&h);
    // Stale marks alone (`TenantStore::mark_stale`) never reach `outbox.db`.
    let writer = h.outbox.clone();
    h.storage.set_outbox_writer(Arc::new(move |_, step| match &step {
        musubi_store_sqlite::outbox::OutboxStep::Deliveries { recomputed, deliveries, .. } if recomputed.is_empty() && deliveries.is_empty() => Ok(()),
        _ => writer.lock().unwrap().step(step),
    }));
    let fetched = h.fake.calls().fetch;
    let (done, ()) = tokio::join!(h.engine.deliver(TENANT), async {
        until(|| h.fake.calls().fetch > fetched).await;
        h.engine.project(TENANT).await.unwrap();
    });
    done.unwrap();
    assert_eq!(h.store().conflicted(&[first, second]).unwrap(), vec![second], "the hand-over's rows name the stale edit");
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, second), vec![DeliveryState::Conflict]);
}
