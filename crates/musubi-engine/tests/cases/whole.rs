// The daily full read of a collection read by delta (`crate::whole`): what the
// provider drops without reporting it goes, and nothing else does. Uses the
// accept log of `log.rs` and the delivering engine of `k7.rs`.

fn read_daily(tune: impl FnOnce(&mut Config)) -> H {
    H::with(|c| {
        c.full_read_every = Config::default().full_read_every;
        tune(c);
    })
}

/// Syncs every hour until `cal1` is read whole again, at most two days, and
/// returns how many hours that took.
async fn until_whole(h: &H) -> usize {
    let before = h.collection("cal1").unwrap().status.full_read_at;
    for hour in 1..=48 {
        sync(h).await;
        if h.collection("cal1").unwrap().status.full_read_at > before {
            return hour;
        }
    }
    panic!("not read whole within two days");
}

/// Syncs until the next request of a full read, which is held.
async fn until_held(h: &H) -> tokio::task::JoinHandle<()> {
    let before = h.fake.calls().full_reads;
    h.fake.hold_full_reads();
    for _ in 1..=48 {
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        let engine = h.engine.clone();
        let run = tokio::spawn(async move { engine.run_until_idle().await.map(drop).unwrap() });
        until(|| run.is_finished() || h.fake.calls().full_reads > before).await;
        if h.fake.calls().full_reads > before {
            return run;
        }
        run.await.unwrap();
    }
    panic!("not read whole within two days");
}

fn dropped(h: &H, key: &str) {
    h.fake.drop_silently(&cal("cal1"), &RemoteKey(key.into()));
}

#[tokio::test]
async fn an_item_dropped_without_a_word_goes_with_the_daily_full_read() {
    // The listing with whole objects, and the one with ETags only (DAV).
    for delta in [DeltaSupport::SyncToken, DeltaSupport::CtagEtag] {
        let h = read_daily(|_| {});
        let mut m = meta("cal1");
        m.delta = Some(delta);
        h.fake.add_collection(m);
        for k in ["a", "b", "c"] {
            h.put_at(k, 1);
        }
        h.connect_and_sync().await;
        let b = h.entity_of("cal1", "b");
        let first = h.fake.calls().full_reads;
        dropped(&h, "b");

        for _ in 0..3 {
            sync(&h).await;
        }
        assert_eq!(h.fake.calls().full_reads, first, "deltas only");
        assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"], "no delta tells");

        until_whole(&h).await;
        assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "c"]);
        assert_eq!(h.entity_changes(ChangeOp::Deleted), [b]);
        assert_eq!(h.entity_changes(ChangeOp::Updated), []);
        assert_eq!(h.fake.calls().full_reads, first + 1);
        assert_eq!(h.fake.calls().apply, 0, "nothing is written back");

        // Deltas again, then a full read a day, at the collection's slot.
        h.put_at("d", 2);
        sync(&h).await;
        assert_eq!(h.live("cal1", &["d"]), ["d"]);
        assert_eq!(h.fake.calls().full_reads, first + 1);
        until_whole(&h).await;
        let hours = until_whole(&h).await;
        assert!((23..=24).contains(&hours), "{hours}");
    }
}

#[tokio::test]
async fn a_listing_that_is_short_or_breaks_off_deletes_nothing() {
    // Far below the guard's threshold.
    let h = read_daily(|c| {
        c.guard_threshold = 20;
        c.page_size = Some(1.try_into().unwrap());
    });
    for k in ["a", "b", "c", "d"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    let all = ["a", "b", "c", "d"];

    // The listing leaves out `c`, which exists, and ends without an error.
    h.fake.hide_from_reads(&cal("cal1"), &RemoteKey("c".into()));
    until_whole(&h).await;
    assert_eq!(h.live("cal1", &all), all);

    // The next one breaks off after its first page.
    dropped(&h, "b");
    let run = until_held(&h).await;
    h.fake.fail_after(Op::Page, 1, down());
    h.fake.release_full_reads();
    run.await.unwrap();
    let col = h.collection("cal1").unwrap();
    assert!(col.active_read.is_some() && !col.read_complete, "{col:?}");
    assert!(col.status.error.is_some());
    assert_eq!(h.live("cal1", &all), all);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);

    // It goes on where it stopped.
    let reads = h.fake.calls().full_reads;
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.collection("cal1").unwrap().active_read.is_none());
    assert_eq!(h.fake.calls().full_reads, reads);
    assert_eq!(h.live("cal1", &all), ["a", "c", "d"]);
}

#[tokio::test]
async fn changes_during_the_daily_full_read_are_kept_once() {
    let h = read_daily(|c| c.guard_threshold = 20);
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    let a = h.entity_of("cal1", "a");

    let run = until_held(&h).await;
    // Ours: an edit and a create not sent yet. Theirs: a change and a create.
    let edit = projected(&h, &log, retitle(a, stored(&h, a).rev, "ours")).await;
    let id = EntityId::from_u128(0x7003);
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
    let create = projected(&h, &log, create).await;
    change_remote(&h, "b", "v2", |doc| doc["title"] = json!("theirs"));
    h.put_at("d", 1);
    h.fake.release_full_reads();
    run.await.unwrap();
    sync(&h).await;

    assert!(h.collection("cal1").unwrap().active_read.is_none());
    assert_eq!(title(&stored(&h, a)), "ours");
    assert!(!stored(&h, id).tombstone);
    assert_eq!(title(&stored(&h, h.entity_of("cal1", "b"))), "theirs");
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, edit), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, create), vec![DeliveryState::Synced]);
    sync(&h).await;
    // One entity each: a, b, c, d and ours.
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), 5);
    assert_eq!(h.fake.keys(&cal("cal1")).len(), 5);
}

/// The deletion wins over an edit not sent yet, as one a delta reports does,
/// and the edit is kept as a conflict.
#[tokio::test]
async fn an_edit_waiting_for_a_silently_dropped_item_becomes_a_conflict() {
    let h = read_daily(|c| c.guard_threshold = 20);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    let a = h.entity_of("cal1", "a");
    projected(&h, &log, retitle(a, stored(&h, a).rev, "ours")).await;
    dropped(&h, "a");

    until_whole(&h).await;
    assert!(stored(&h, a).tombstone);
    assert_eq!(conflicts(&h, a), 1, "the edit is not lost silently");
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 0, "nothing is written to the provider");
}

/// A full read that cannot start waits for its own retry; the deltas go on
/// and do not pull it forward.
#[tokio::test]
async fn deltas_do_not_hurry_a_full_read_that_fails() {
    let h = read_daily(|_| {});
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let run = until_held(&h).await;
    h.fake.fail(Op::Page, down());
    h.fake.release_full_reads();
    run.await.unwrap();
    assert!(h.collection("cal1").unwrap().active_read.is_none());
    let (reads, deltas) = (h.fake.calls().full_reads, h.fake.calls().deltas);

    let channel = h.control.channels(TENANT, None).unwrap().remove(0);
    for _ in 0..5 {
        h.engine.on_push(&channel).await.unwrap();
        h.advance(Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
    }
    assert_eq!(h.fake.calls().deltas, deltas + 5);
    assert_eq!(h.fake.calls().full_reads, reads);

    h.advance(Duration::from_secs(10));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, reads + 1);
}
