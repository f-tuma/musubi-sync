// A codec whose `project` is total: what the provider does not store is
// dropped by `project` and refused by `encode` when an edit sets it. Also:
// a stored `delivered_hash` (of an older projection, or none) never causes
// a write.

/// `CanonicalCodec`, but the provider stores no `description`: `project`
/// drops it and `encode` refuses a patch that sets it.
fn without_description() -> Codecs {
    let lossy = musubi_engine::WriteFn {
        encode: |base, patch| {
            if patch.get("description").is_some_and(|v| !v.is_null()) {
                let mut refused = musubi_model::write::Unsupported::new("no description");
                refused.fields = vec!["description".into()];
                return Err(refused);
            }
            let canonical = musubi_engine::WriteFn::of::<Event, CanonicalCodec>();
            (canonical.encode)(base, patch)
        },
        project: |doc| {
            let mut doc = doc.clone();
            doc.as_object_mut()?.remove("description");
            Some(doc)
        },
    };
    Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(lossy),
        ..Codecs::default()
    }
}

fn describe(entity: EntityId, base: u64, text: &str) -> Proposal {
    Proposal {
        entity,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(base),
        patch: patch(json!({ "description": text })),
    }
}

/// The projection of the edit equals the provider's state, so nothing
/// would be written; the delivery still fails, since the entity would keep
/// a value its only placement does not hold. Accept took it from a codec that
/// stored descriptions.
#[tokio::test]
async fn an_edit_the_projection_drops_fails_unsupported_without_a_write() {
    let (mut h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, describe(e, rev, "only ours")).await;
    h.engine = h.engine_codecs(h.vault.clone(), without_description());
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, m).as_deref(), Some("unsupported"));
    assert_eq!((sents(&log), h.fake.calls().apply), (0, 0), "nothing sent");
}

/// The codec gets the edit as the entity has it, next to one the provider
/// stores: the mutation that brought it fails as a whole, the other one of
/// the same write goes out.
#[tokio::test]
async fn a_lossy_edit_fails_the_write_it_shares_with_a_stored_one() {
    let (mut h, e, rev, log) = delivering().await;
    let mut p = describe(e, rev, "only ours");
    p.patch.insert("title".into(), json!("renamed"));
    let lossy = projected(&h, &log, p).await;
    let free = Proposal { patch: patch(json!({ "freeBusyStatus": "free" })), ..retitle(e, rev + 1, "") };
    let kept = projected(&h, &log, free).await;
    let before = remote(&h, "a")["title"].clone();
    h.engine = h.engine_codecs(h.vault.clone(), without_description());
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, lossy), vec![DeliveryState::Failed]);
    assert_eq!(reason(&log, lossy).as_deref(), Some("unsupported"));
    assert_eq!(states(&h, kept), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, 1);
    let after = remote(&h, "a");
    assert_eq!((&after["title"], &after["freeBusyStatus"]), (&before, &json!("free")));
}

/// An edit of a stored member goes out under the narrower projection as
/// before.
#[tokio::test]
async fn a_stored_edit_is_delivered_under_a_total_projection() {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(h.vault.clone(), without_description());
    h.engine.record_log(records(&log, &h));
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
    assert_eq!(h.fake.calls().apply, 1);
}

fn set_delivered_hash(h: &H, e: EntityId, hash: [u8; 32]) {
    let placement = stored(h, e).placements[0].id;
    h.store()
        .project(&musubi_model::store::ProjectionWrite {
            through: None,
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: vec![musubi_model::store::PlacementWrite {
                placement,
                stored: None,
                gone: false,
                delivered_hash: Some(musubi_model::RawHash(hash)),
                delivery: None,
                settled: Vec::new(),
                versions: None,
            }],
        })
        .unwrap();
}

/// A sync, a delivery pass and a restart, with the provider answering.
async fn rounds(h: &mut H, log: &Log) {
    h.engine.deliver(TENANT).await.unwrap();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    h.engine = h.restart();
    h.engine.record_log(records(log, h));
    h.engine.deliver(TENANT).await.unwrap();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
}

/// `placements.delivered_hash` is a record of the projection last
/// delivered; nothing reads it to decide a write. A placement whose hash is
/// of another projection (the codec's `project` changed since), or that has
/// none (synced before phase 3), is written only for a new mutation, with
/// that mutation's change alone.
#[tokio::test]
async fn a_stale_delivered_hash_causes_no_write() {
    let (mut h, e, rev, log) = delivering().await;
    // Never delivered to: no hash. No write.
    rounds(&mut h, &log).await;
    assert_eq!((sents(&log), h.fake.calls().apply), (0, 0));

    // One delivery stores the hash of its projection.
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let (sent, applied) = (sents(&log), h.fake.calls().apply);
    assert_eq!(applied, 1);

    // The hash of some other projection, and a codec that projects less.
    set_delivered_hash(&h, e, [7; 32]);
    h.engine = h.engine_codecs(h.vault.clone(), without_description());
    h.engine.record_log(records(&log, &h));
    rounds(&mut h, &log).await;
    assert_eq!((sents(&log), h.fake.calls().apply), (sent, applied), "no write");
    assert_eq!(delivery(&h, e), Delivery::Synced);

    // The next mutation sends its own change, nothing else.
    let mut before = remote(&h, "a");
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "again")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, applied + 1);
    let mut after = remote(&h, "a");
    assert_eq!(after["title"], "again");
    after["title"] = before["title"].clone();
    for doc in [&mut before, &mut after] {
        doc.as_object_mut().unwrap().remove("updated");
    }
    assert_eq!(after, before, "only the title changed");
}

/// A write recorded as sent under one projection and resolved under
/// another (an upgrade between the send and the restart) is recognised:
/// the stored target is projected like the provider's object, so the write
/// that landed is not sent again.
#[tokio::test]
async fn a_sent_write_is_recognised_under_a_newer_projection() {
    let (mut h, e, _, log) = delivering().await;
    // The provider's event has a description, so the target recorded under
    // the full projection holds one.
    change_remote(&h, "a", "v2", |d| d["description"] = json!("agenda"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "renamed")).await;
    sent_and_unresolved(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    let applied = h.fake.calls().apply;

    h.engine = h.engine_codecs(h.vault.clone(), without_description());
    h.engine.record_log(records(&log, &h));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, applied, "located, not sent again");
}
