// The hand-over of a series' exceptions after a delivered update
// (`deliver::hand_over`). Uses the delivery harness of `k7.rs`.

/// The codecs of an engine whose provider makes exceptions of changed
/// occurrences ([`handed`]).
fn handing_codecs() -> Codecs {
    Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(musubi_engine::WriteFn::of::<Event, CanonicalCodec>()),
        exceptions: Some(handed),
        ..Codecs::default()
    }
}

/// A hand-over that cannot finish (its exception is not readable yet)
/// leaves the delivery `sent`; after a restart `locate` finds the write
/// applied and the exception is handed over from the write the log keeps,
/// never left in the series alone.
#[tokio::test]
async fn a_hand_over_left_unfinished_runs_again_once_the_write_is_located() {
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
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Sent]);

    let mut x = a.clone();
    x["recurrenceId"] = json!(rid);
    x["title"] = json!("A");
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    h.engine = h.engine_codecs(h.vault.clone(), handing_codecs());
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "located, not sent again");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    let items = h
        .store()
        .items_by_remote(h.col("cal1"), &[RemoteKey("a_x".into())])
        .unwrap();
    assert_eq!(items.len(), 1, "the exception is an item of its own");
    let doc: serde_json::Value =
        serde_json::from_str(stored(&h, e).canonical.unwrap().get()).unwrap();
    assert!(doc.get("recurrenceOverrides").is_none(), "{doc}");
}
