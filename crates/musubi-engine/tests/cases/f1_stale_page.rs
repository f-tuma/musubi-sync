// A page never moves the recorded state back, our own write is never a
// foreign edit, and `synced` means the provider holds our write (Pilot A
// finding F1). Uses the delivery harness of `k7.rs`; the interleavings are
// made with the fake's gates (`FakeProvider::hold`).

type Syncing = tokio::task::JoinHandle<Result<usize, EngineError>>;

fn removal(e: EntityId, rev: u64) -> Proposal {
    Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(rev),
        patch: serde_json::Map::new(),
    }
}

/// A sync whose page is listed now and handed over at `release(Op::Page)`.
async fn page_listed_now(h: &H) -> Syncing {
    h.fake.hold(Op::Page);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    h.fake.reached(Op::Page, 1).await;
    run
}

async fn page_arrives(h: &H, run: Syncing) {
    h.fake.release(Op::Page);
    run.await.unwrap().unwrap();
}

async fn sync(h: &H) {
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
}

async fn edited(h: &H, log: &Log, e: EntityId, title: &str) -> Pos {
    let m = projected(h, log, retitle(e, stored(h, e).rev, title)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(h, "a")["title"], title);
    m
}

fn gone(h: &H, key: &str) -> bool {
    h.fake.object(&cal("cal1"), &RemoteKey(key.into())).is_none()
}

fn conflicts(h: &H, e: EntityId) -> usize {
    h.store().conflicts(e).unwrap().len()
}

/// `a` with our title `second` delivered, after which a page listed between
/// our `first` and `second` arrived.
async fn after_a_stale_page() -> (H, EntityId, Log) {
    let (h, e, _, log) = delivering().await;
    edited(&h, &log, e, "first").await;
    let page = page_listed_now(&h).await;
    edited(&h, &log, e, "second").await;
    page_arrives(&h, page).await;
    (h, e, log)
}

#[tokio::test]
async fn a_stale_page_leaves_the_recorded_state() {
    let (h, e, _) = after_a_stale_page().await;
    assert_eq!(title(&stored(&h, e)), "second");
    let on_provider = h.fake.object(&cal("cal1"), &RemoteKey("a".into())).unwrap();
    assert_eq!(h.item("cal1", "a").validator, on_provider.validator);
}

#[tokio::test]
async fn a_delete_after_a_stale_page_reaches_the_provider() {
    let (h, e, log) = after_a_stale_page().await;
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert!(gone(&h, "a"), "deleted on the provider");
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    assert_eq!(conflicts(&h, e), 0);
}

#[tokio::test]
async fn an_edit_after_a_stale_page_reaches_the_provider() {
    let (h, e, log) = after_a_stale_page().await;
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "third")).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(remote(&h, "a")["title"], "third");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(conflicts(&h, e), 0);
}

/// The page arrives with the next change projected, not yet delivered.
#[tokio::test]
async fn a_stale_page_under_a_waiting_mutation_loses_nothing() {
    for delete in [true, false] {
        let (h, e, _, log) = delivering().await;
        edited(&h, &log, e, "first").await;
        let page = page_listed_now(&h).await;
        edited(&h, &log, e, "second").await;
        let rev = stored(&h, e).rev;
        let next = match delete {
            true => removal(e, rev),
            false => retitle(e, rev, "third"),
        };
        let m = projected(&h, &log, next).await;
        page_arrives(&h, page).await;
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
        assert_eq!(conflicts(&h, e), 0);
        match delete {
            true => assert!(gone(&h, "a")),
            false => assert_eq!(remote(&h, "a")["title"], "third"),
        }
    }
}

#[tokio::test]
async fn a_page_listed_before_our_delete_does_not_bring_the_event_back() {
    let (h, e, _, log) = delivering().await;
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    let page = page_listed_now(&h).await;
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    // The first try meets `v2`; the user deletes what it shows then.
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, d), vec![DeliveryState::Conflict]);
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    page_arrives(&h, page).await;
    assert!(gone(&h, "a"));
    assert!(stored(&h, e).tombstone, "not resurrected");
    assert!(h.live("cal1", &["a"]).is_empty());
}

/// Only the provider's own stamp moved: no edit to lose a change to.
#[tokio::test]
async fn an_updated_only_change_is_no_conflict() {
    for (delete, read) in [(true, true), (true, false), (false, true), (false, false)] {
        let (h, e, rev, log) = delivering().await;
        let m = match delete {
            true => projected(&h, &log, removal(e, rev)).await,
            false => projected(&h, &log, retitle(e, rev, "ours")).await,
        };
        change_remote(&h, "a", "v2", |d| d["updated"] = json!("2026-01-02T09:00:00Z"));
        if read {
            sync(&h).await;
        }
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Synced], "delete {delete}, read {read}");
        assert_eq!(conflicts(&h, e), 0);
        match delete {
            true => assert!(gone(&h, "a")),
            false => assert_eq!(remote(&h, "a")["title"], "ours"),
        }
    }
}

/// A foreign edit newer than our write, met through a stale page, still wins
/// over our delete.
#[tokio::test]
async fn a_foreign_edit_after_a_stale_page_wins_over_our_delete() {
    let (h, e, _, log) = delivering().await;
    edited(&h, &log, e, "first").await;
    let page = page_listed_now(&h).await;
    edited(&h, &log, e, "second").await;
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    change_remote(&h, "a", "theirs", |d| d["title"] = json!("theirs"));
    page_arrives(&h, page).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(remote(&h, "a")["title"], "theirs");
    assert_eq!(title(&stored(&h, e)), "theirs");
    assert_eq!(states(&h, d), vec![DeliveryState::Conflict]);
}

/// Our next write is recorded while the last one, which no listing has
/// shown, is read directly: that answer is stale too.
#[tokio::test]
async fn a_write_recorded_during_the_direct_read_is_kept() {
    let (h, e, _, log) = delivering().await;
    h.fake.lag(&cal("cal1"), false);
    edited(&h, &log, e, "first").await;
    h.fake.hold(Op::Fetch);
    h.advance(Duration::from_secs(11 * 60));
    let engine = h.engine.clone();
    let mut run = tokio::spawn(async move { engine.run_until_idle().await });
    tokio::select! {
        () = h.fake.reached(Op::Fetch, 1) => {}
        r = &mut run => panic!("the write is not read directly: {r:?}"),
    }
    edited(&h, &log, e, "second").await;
    h.fake.release(Op::Fetch);
    run.await.unwrap().unwrap();
    assert_eq!(title(&stored(&h, e)), "second");
    edited(&h, &log, e, "third").await;
    assert_eq!(h.fake.calls().apply, 3, "nothing refused");
    assert_eq!(conflicts(&h, e), 0);
}

/// A page shows our write before its answer is recorded, with a newer
/// mutation waiting: it is our write, not a foreign edit.
#[tokio::test]
async fn our_write_listed_before_its_answer_is_no_foreign_edit() {
    for (delete, foreign) in [(true, false), (false, false), (false, true)] {
        let (h, e, rev, log) = delivering().await;
        let first = projected(&h, &log, retitle(e, rev, "first")).await;
        sent_and_unresolved(&h).await;
        assert_eq!(remote(&h, "a")["title"], "first", "it went through");
        change_remote(&h, "a", "v7", |d| {
            // The provider stamps the change itself.
            d["updated"] = json!("2026-01-02T09:00:00Z");
            if foreign {
                d["description"] = json!("theirs");
            }
        });
        let rev = stored(&h, e).rev;
        let next = match delete {
            true => removal(e, rev),
            false => retitle(e, rev, "second"),
        };
        let m = projected(&h, &log, next).await;
        sync(&h).await;
        assert_eq!(conflicts(&h, e), 0, "delete {delete}, foreign {foreign}");
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
        match delete {
            true => assert!(gone(&h, "a")),
            false => {
                let doc = remote(&h, "a");
                assert_eq!(doc["title"], "second");
                assert_eq!(doc.get("description").is_some(), foreign);
            }
        }
    }
}

/// The page with a foreign edit made over our write is written before the
/// worker records the write's older answer.
#[tokio::test]
async fn an_answer_older_than_a_page_leaves_the_page_state() {
    let (h, e, rev, log) = delivering().await;
    projected(&h, &log, retitle(e, rev, "ours")).await;
    // The answer has no body: the state is read back, and that read waits.
    h.fake.lose_apply_reply();
    h.fake.hold(Op::Locate);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    h.fake.reached(Op::Locate, 1).await;
    change_remote(&h, "a", "v7", |d| d["description"] = json!("theirs"));
    sync(&h).await;
    h.fake.release(Op::Locate);
    run.await.unwrap().unwrap();
    sync(&h).await;
    assert_eq!(h.item("cal1", "a").validator.0, "v7", "not moved back");
    // The next edit is over the foreign one, and keeps it.
    edited(&h, &log, e, "next").await;
    assert_eq!(remote(&h, "a")["description"], "theirs");
    assert_eq!(conflicts(&h, e), 0);
}

/// Every field of our edit lost: the provider does not hold it, so it is
/// `conflict`, never `synced`; an edit lost in part delivers the rest.
#[tokio::test]
async fn an_edit_lost_whole_is_a_conflict_and_one_lost_in_part_delivers() {
    for read in [true, false] {
        let (h, e, rev, log) = delivering().await;
        let whole = projected(&h, &log, retitle(e, rev, "ours")).await;
        change_remote(&h, "a", "v2", |d| d["title"] = json!("theirs"));
        if read {
            sync(&h).await;
        }
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, whole), vec![DeliveryState::Conflict], "read {read}");
        assert_eq!(delivery(&h, e), Delivery::Conflict);
        assert_eq!(remote(&h, "a")["title"], "theirs");

        let part = Proposal {
            patch: patch(json!({ "title": "ours", "description": "ours" })),
            ..retitle(e, stored(&h, e).rev, "")
        };
        let lost = projected(&h, &log, retitle(e, stored(&h, e).rev, "one")).await;
        let part = Proposal { base_rev: Some(stored(&h, e).rev), ..part };
        let part = projected(&h, &log, part).await;
        change_remote(&h, "a", "v3", |d| d["title"] = json!("again"));
        if read {
            sync(&h).await;
        }
        h.engine.deliver(TENANT).await.unwrap();
        let doc = remote(&h, "a");
        assert_eq!((doc["title"].as_str(), doc["description"].as_str()), (Some("again"), Some("ours")));
        assert_eq!(states(&h, lost), vec![DeliveryState::Conflict], "read {read}");
        assert_eq!(states(&h, part), vec![DeliveryState::Synced], "read {read}");
        assert_eq!(delivery(&h, e), Delivery::Synced);
    }
}

/// The same where the provider lists stubs (`CtagEtag`, CalDAV).
#[tokio::test]
async fn a_stale_read_of_a_listed_stub_leaves_the_recorded_state() {
    let h = H::new();
    h.fake.add_collection(dav("cal1"));
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let e = h.entity_of("cal1", "a");
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    edited(&h, &log, e, "first").await;
    // A foreign edit is listed; its object is read before ours goes over it.
    change_remote(&h, "a", "v7", |d| d["description"] = json!("theirs"));
    h.fake.hold(Op::Fetch);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    h.fake.reached(Op::Fetch, 1).await;
    edited(&h, &log, e, "second").await;
    h.fake.release(Op::Fetch);
    run.await.unwrap().unwrap();
    assert_eq!(title(&stored(&h, e)), "second");
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert!(gone(&h, "a"));
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    assert_eq!(conflicts(&h, e), 0);
}
