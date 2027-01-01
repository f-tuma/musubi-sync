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

/// Starts the daily full read of `cal1` and lets every page after its first
/// one fail.
async fn break_off(h: &H) {
    let run = until_held(h).await;
    h.fake.break_full_reads(true);
    h.fake.release_full_reads();
    run.await.unwrap();
    let col = h.collection("cal1").unwrap();
    assert!(col.active_read.is_some() && !col.read_complete, "{col:?}");
}

/// M1 of the review of #191: the deltas do not wait for a full read that keeps
/// failing after its first page, and a restart in the middle changes nothing.
#[tokio::test]
async fn deltas_go_on_beside_a_full_read_that_keeps_failing() {
    let mut h = read_daily(|c| c.page_size = Some(1.try_into().unwrap()));
    for k in ["a", "b", "c", "d"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    dropped(&h, "d");
    break_off(&h).await;
    let all = ["a", "b", "c", "d", "e", "f"];

    // Theirs: a create, a change of an item the read has seen, a deletion.
    h.put_at("e", 1);
    change_remote(&h, "a", "v2", |doc| doc["title"] = json!("theirs"));
    h.fake.delete(&cal("cal1"), &RemoteKey("b".into()));
    sync(&h).await;
    assert_eq!(h.live("cal1", &all), ["a", "c", "d", "e"]);
    assert_eq!(title(&stored(&h, h.entity_of("cal1", "a"))), "theirs");

    // The position of the read is gone, the cursor of the deltas is not.
    h.engine = h.restart();
    h.put_at("f", 1);
    let (deltas, reads) = (h.fake.calls().deltas, h.fake.calls().full_reads);
    for _ in 0..24 {
        sync(&h).await;
    }
    assert_eq!(h.live("cal1", &all), ["a", "c", "d", "e", "f"]);
    assert!(h.fake.calls().deltas >= deltas + 24);
    let tried = h.fake.calls().full_reads - reads;
    assert!((1..=60).contains(&tried), "{tried}");
    assert!(h.collection("cal1").unwrap().active_read.is_some());

    // It works again: what was dropped goes, nothing else.
    h.fake.break_full_reads(false);
    for _ in 0..2 {
        sync(&h).await;
    }
    assert!(h.collection("cal1").unwrap().active_read.is_none());
    assert_eq!(h.live("cal1", &all), ["a", "c", "e", "f"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted).len(), 2);
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), 6);
    assert_eq!(h.fake.calls().apply, 0);
}

/// What is left of a listing may be older than a delta that came between: the
/// read begins again instead of writing the old state over the new one.
#[tokio::test]
async fn a_full_read_does_not_undo_what_a_delta_brought_meanwhile() {
    let h = read_daily(|c| c.page_size = Some(1.try_into().unwrap()));
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    break_off(&h).await;
    let (b, c) = (h.entity_of("cal1", "b"), h.entity_of("cal1", "c"));
    change_remote(&h, "b", "v2", |doc| doc["title"] = json!("theirs"));
    h.fake.delete(&cal("cal1"), &RemoteKey("c".into()));
    let reads = h.fake.calls().full_reads;
    sync(&h).await;
    assert!(h.collection("cal1").unwrap().active_read.is_some());

    h.fake.break_full_reads(false);
    sync(&h).await;
    sync(&h).await;
    assert!(h.collection("cal1").unwrap().active_read.is_none());
    assert_eq!(h.fake.calls().full_reads, reads + 1, "from its beginning");
    assert_eq!(title(&stored(&h, b)), "theirs");
    assert!(stored(&h, c).tombstone);
    assert_eq!(h.entity_changes(ChangeOp::Updated), [b]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), [c]);
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), 3);
}

/// The direct reads at the end of a full read fail: the deltas do not wait for
/// them either.
#[tokio::test]
async fn deltas_go_on_while_the_end_of_a_full_read_fails() {
    let h = read_daily(|_| {});
    for k in ["a", "b"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    dropped(&h, "b");
    // An error of one object would leave that one out and end the read.
    for _ in 0..200 {
        let retry_after = Some(Duration::from_secs(60));
        h.fake.fail(Op::Fetch, SyncError::RateLimited { retry_after });
    }
    for _ in 0..48 {
        sync(&h).await;
        if h.collection("cal1").unwrap().read_complete {
            break;
        }
    }
    assert!(h.collection("cal1").unwrap().read_complete);
    h.put_at("c", 1);
    sync(&h).await;
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}

/// A position inside a full read that an older version stored as the cursor is
/// not taken for one of a delta: the items before it are not missing.
#[tokio::test]
async fn a_position_stored_by_an_older_version_deletes_nothing() {
    let mut h = read_daily(|c| {
        c.guard_threshold = 20;
        c.page_size = Some(1.try_into().unwrap());
    });
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    let col = h.collection("cal1").unwrap();
    let read = musubi_model::ReadId(col.last_read.unwrap().0 + 1);
    // The first page of the older version's read: it has seen `a`.
    let at = h.fake.full_position(&RemoteKey("a".into()));
    let page = musubi_model::store::PageWrite {
        collection: col.id,
        pass: musubi_model::provider::Pass::Full,
        read: Some(read),
        last: false,
        cursor: Some(at),
        upserts: Vec::new(),
        unchanged: vec![RemoteKey("a".into())],
        removals: Vec::new(),
        conflicts: Vec::new(),
        merged: Vec::new(),
        versions: Vec::new(),
    };
    h.store().apply_page(&page).unwrap();
    h.engine = h.restart();
    h.put_at("d", 1);
    sync(&h).await;
    sync(&h).await;

    assert!(h.collection("cal1").unwrap().active_read.is_none());
    assert_eq!(h.live("cal1", &["a", "b", "c", "d"]), ["a", "b", "c", "d"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}

/// M2 of the review of #191: the provider refuses for good to give one missing
/// item. It stays, what is gone goes, and the collection syncs on.
#[tokio::test]
async fn an_item_the_provider_refuses_holds_nothing_but_itself() {
    let h = read_daily(|c| c.guard_threshold = 20);
    for k in ["a", "b", "c", "d"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    dropped(&h, "b");
    dropped(&h, "c");
    h.fake.refuse_fetch(&cal("cal1"), &RemoteKey("c".into()));
    let all = ["a", "b", "c", "d", "e"];

    until_whole(&h).await;
    assert_eq!(h.live("cal1", &all), ["a", "c", "d"]);
    let col = h.collection("cal1").unwrap();
    assert!(col.active_read.is_none(), "{col:?}");
    assert!(col_error(&h).is_some_and(|e| e.contains("1 object(s)")));

    // No push asks for it again.
    let fetches = h.fake.calls().fetch;
    h.put_at("e", 1);
    let channel = h.control.channels(TENANT, None).unwrap().remove(0);
    for _ in 0..5 {
        h.engine.on_push(&channel).await.unwrap();
        h.advance(Duration::from_secs(10));
        h.engine.run_until_idle().await.unwrap();
    }
    assert_eq!(h.live("cal1", &all), ["a", "c", "d", "e"]);
    assert_eq!(h.fake.calls().fetch, fetches);
    assert_eq!(h.entity_changes(ChangeOp::Deleted).len(), 1);

    // The next daily read asks, and keeps it as long as it is refused.
    until_whole(&h).await;
    assert!(h.fake.calls().fetch > fetches);
    assert_eq!(h.live("cal1", &all), ["a", "c", "d", "e"]);
}

/// The same for an object a listing shows changed (DAV): the others of its page
/// come in.
#[tokio::test]
async fn a_refused_item_of_a_listing_does_not_hold_its_page() {
    let h = read_daily(|_| {});
    let mut m = meta("cal1");
    m.delta = Some(DeltaSupport::CtagEtag);
    h.fake.add_collection(m);
    for k in ["a", "b"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    h.fake.refuse_fetch(&cal("cal1"), &RemoteKey("a".into()));
    change_remote(&h, "a", "v2", |doc| doc["title"] = json!("refused"));
    change_remote(&h, "b", "v2", |doc| doc["title"] = json!("theirs"));
    sync(&h).await;
    assert_eq!(title(&stored(&h, h.entity_of("cal1", "b"))), "theirs");
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
    assert_ne!(title(&stored(&h, h.entity_of("cal1", "a"))), "refused");

    until_whole(&h).await;
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}

/// A check of an item we wrote is due and the provider refuses the read: it
/// waits a day instead of asking with every sync.
#[tokio::test]
async fn a_refused_check_is_put_off() {
    let h = read_daily(|c| c.full_read_every = Duration::MAX);
    h.put_at("a", 1);
    h.put_at("b", 1);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    // Our write, which no listing confirms.
    h.fake.hide_from_reads(&cal("cal1"), &RemoteKey("a".into()));
    edited(&h, &log, h.entity_of("cal1", "a"), "ours").await;
    h.fake.refuse_fetch(&cal("cal1"), &RemoteKey("a".into()));
    sync(&h).await;
    let fetches = h.fake.calls().fetch;
    h.put_at("c", 1);
    for _ in 0..5 {
        sync(&h).await;
    }
    assert_eq!(h.fake.calls().fetch, fetches, "not with every sync");
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    assert_eq!(title(&stored(&h, h.entity_of("cal1", "a"))), "ours");
    assert!(col_error(&h).is_some_and(|e| e.contains("1 object(s)")));
}

/// The provider refuses to give a series of which it shows a cancelled
/// occurrence: the occurrence is not taken for one of a deleted series.
#[tokio::test]
async fn a_refused_series_keeps_its_cancelled_occurrence() {
    let h = read_daily(|c| c.guard_threshold = 20);
    h.put("cal1", "a", "v1", &series("a"), None);
    let cancelled = exception("a", "cancelled", "2027-01-05T09:00:00");
    h.put("cal1", "a_x", "v1", &cancelled, Some("a"));
    h.put_at("b", 1);
    h.connect_and_sync().await;
    assert_eq!(h.live("cal1", &["a", "a_x"]), ["a", "a_x"]);
    for k in ["a", "a_x"] {
        h.fake.hide_from_reads(&cal("cal1"), &RemoteKey(k.into()));
    }
    h.fake.refuse_fetch(&cal("cal1"), &RemoteKey("a".into()));
    until_whole(&h).await;
    assert_eq!(h.live("cal1", &["a", "a_x"]), ["a", "a_x"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}
