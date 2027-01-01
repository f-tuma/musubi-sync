// Objects the provider lists but does not give (`crate::withheld`). Uses the
// helpers of `whole.rs`.

const DAILY: Duration = Duration::from_secs(86_400);

/// `cal1` with `keys`, synced. It is listed with ETags only, as on DAV.
async fn etags(keys: &[&str], full_read_every: Duration) -> H {
    let h = read_daily(|c| {
        c.guard_threshold = 20;
        c.full_read_every = full_read_every;
    });
    let mut m = meta("cal1");
    m.delta = Some(DeltaSupport::CtagEtag);
    h.fake.add_collection(m);
    for k in keys {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    h
}

fn theirs(h: &H, key: &str, title: &str) {
    change_remote(h, key, title, |doc| doc["title"] = json!(title));
}

fn title_of(h: &H, key: &str) -> String {
    title(&stored(h, h.entity_of("cal1", key)))
}

fn col_error(h: &H) -> Option<String> {
    let status = h.collection("cal1").unwrap().status;
    status.error.map(|e| {
        assert!(!e.permanent, "{e:?}");
        e.message
    })
}

/// M2a of the review of #192: the only two changed objects are refused. The
/// collection syncs on, shows them, and brings them once they are given.
#[tokio::test]
async fn refused_objects_alone_on_a_page_do_not_park_the_collection() {
    let h = etags(&["a", "b", "c", "d"], DAILY).await;
    let all = ["a", "b", "c", "d"];
    for k in ["a", "b"] {
        h.fake.refuse_fetch(&cal("cal1"), &RemoteKey(k.into()));
        theirs(&h, k, "refused");
    }
    sync(&h).await;
    // Listed, so not missing, however few they are.
    assert_eq!(h.live("cal1", &all), all);
    let e = col_error(&h).expect("the collection shows it");
    assert!(e.contains("2 object(s)"), "{e}");

    dropped(&h, "d");
    theirs(&h, "c", "theirs");
    sync(&h).await;
    assert_eq!(title_of(&h, "c"), "theirs");
    until_whole(&h).await;
    assert_eq!(h.live("cal1", &all), ["a", "b", "c"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted).len(), 1);
    assert_ne!(title_of(&h, "a"), "refused");

    for k in ["a", "b"] {
        h.fake.mend_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    for _ in 0..25 {
        sync(&h).await;
    }
    assert_eq!(title_of(&h, "a"), "refused");
    assert_eq!(title_of(&h, "b"), "refused");
    assert_eq!(col_error(&h), None);
}

/// The collection itself is refused between its listing and the objects: that
/// is its error, and nothing is deleted.
#[tokio::test]
async fn a_refused_collection_is_an_error_and_deletes_nothing() {
    let h = etags(&["a", "b"], DAILY).await;
    for k in ["a", "b"] {
        h.fake.refuse_fetch(&cal("cal1"), &RemoteKey(k.into()));
        theirs(&h, k, "theirs");
    }
    // The listing works, the collection read after the refusal does not.
    h.fake.fail_after(Op::Page, 1, SyncError::Permanent("403".into()));
    sync(&h).await;
    let col = h.collection("cal1").unwrap();
    let e = col.status.error.clone().expect("an error");
    assert!(e.permanent && e.message.contains("403"), "{e:?}");
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
    // The page was not taken: its cursor did not move.
    for k in ["a", "b"] {
        h.fake.mend_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    let channel = h.control.channels(TENANT, None).unwrap().remove(0);
    h.engine.on_push(&channel).await.unwrap();
    h.advance(Duration::from_secs(10));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(title_of(&h, "a"), "theirs");
}

/// L1a of the review of #192: `5xx` for one object, for good. The page goes
/// on, and the change, also of an object not stored yet, comes in later
/// although no delta names it again.
#[tokio::test]
async fn an_object_that_keeps_failing_does_not_hold_its_page() {
    let h = etags(&["a", "b"], Duration::MAX).await;
    for k in ["a", "new"] {
        h.fake.break_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    theirs(&h, "a", "late");
    h.put_at("new", 1);
    sync(&h).await;
    let e = col_error(&h).expect("the collection shows it");
    assert!(e.contains("2 object(s)"), "{e}");
    theirs(&h, "b", "theirs");
    sync(&h).await;
    assert_eq!(title_of(&h, "b"), "theirs");
    assert_eq!(h.live("cal1", &["a", "b", "new"]), ["a", "b"]);
    assert!(col_error(&h).is_some(), "as long as it is so");

    // At most one try an hour, and a day brings the full read as well.
    for _ in 0..12 {
        sync(&h).await;
    }
    for k in ["a", "new"] {
        h.fake.mend_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    let reads = h.fake.calls().full_reads;
    sync(&h).await;
    sync(&h).await;
    assert_eq!(h.fake.calls().full_reads, reads, "no delta named them, no full read ran");
    assert_eq!(title_of(&h, "a"), "late");
    assert_eq!(h.live("cal1", &["a", "b", "new"]), ["a", "b", "new"]);
    assert_eq!(col_error(&h), None);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
}

/// A withheld object deleted meanwhile is gone with the next time it is asked
/// for.
#[tokio::test]
async fn a_withheld_object_that_is_gone_is_forgotten() {
    let h = etags(&["a", "b"], Duration::MAX).await;
    for k in ["a", "new"] {
        h.fake.break_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    theirs(&h, "a", "late");
    h.put_at("new", 1);
    sync(&h).await;
    for k in ["a", "new"] {
        dropped(&h, k);
        h.fake.mend_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    sync(&h).await;
    sync(&h).await;
    assert_eq!(h.live("cal1", &["a", "b", "new"]), ["b"]);
    assert_eq!(col_error(&h), None);
}

/// The whole server is down: the page waits with its changes instead of
/// leaving them out.
#[tokio::test]
async fn an_outage_leaves_no_object_out() {
    let h = etags(&["a", "b"], DAILY).await;
    theirs(&h, "a", "theirs");
    h.fake.fail(Op::Fetch, down());
    h.fake.fail_after(Op::Page, 1, down());
    let fetches = h.fake.calls().fetch;
    sync(&h).await;
    assert_eq!(h.fake.calls().fetch, fetches + 1, "no object is asked for alone");
    assert!(h.collection("cal1").unwrap().status.error.is_some());
    sync(&h).await;
    assert_eq!(title_of(&h, "a"), "theirs");
    assert_eq!(col_error(&h), None);
}

/// A listing of the whole collection in place of a delta (a ctag change, a
/// forgotten sync token) names a withheld object: it is not missing, though
/// so few missing ones are not asked for before they are deleted.
#[tokio::test]
async fn a_withheld_object_of_a_whole_listing_is_not_missing() {
    for broken in [false, true] {
        let h = etags(&["a", "b", "c"], Duration::MAX).await;
        let key = RemoteKey("a".into());
        match broken {
            true => h.fake.break_fetch(&cal("cal1"), &key),
            false => h.fake.refuse_fetch(&cal("cal1"), &key),
        }
        theirs(&h, "a", "late");
        dropped(&h, "c");
        h.fake.full_on_next_delta();
        sync(&h).await;
        assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b"]);
    }
}

/// What is withheld is known in memory only. After a restart the next full
/// read brings the change.
#[tokio::test]
async fn a_withheld_change_outlives_a_restart() {
    let mut h = etags(&["a", "b"], DAILY).await;
    for k in ["a", "new"] {
        h.fake.break_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    theirs(&h, "a", "late");
    h.put_at("new", 1);
    sync(&h).await;
    h.engine = h.restart();
    for k in ["a", "new"] {
        h.fake.mend_fetch(&cal("cal1"), &RemoteKey(k.into()));
    }
    until_whole(&h).await;
    assert_eq!(title_of(&h, "a"), "late");
    assert_eq!(h.live("cal1", &["a", "b", "new"]), ["a", "b", "new"]);
}
