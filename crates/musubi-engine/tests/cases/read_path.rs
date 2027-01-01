#[tokio::test]
async fn connect_commits_the_window_before_the_full_read() {
    let h = H::new();
    h.put_at("a-today", 1);
    h.put_at("b-old", -200);
    h.put_at("c-soon", 20);
    h.fake.hold_full_reads();

    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;

    // The full read is held; the window around today is already committed.
    let all = ["a-today", "b-old", "c-soon"];
    assert_eq!(h.live("cal1", &all), ["a-today", "c-soon"]);
    assert!(matches!(
        h.collection("cal1").unwrap().status.coverage,
        Coverage::Window(_)
    ));
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), 2);
    let head = h.store().head().unwrap();
    assert_eq!(
        h.commits.lock().unwrap().last(),
        Some(&head),
        "commit notified"
    );
    assert_eq!(
        h.control.account(ACCOUNT).unwrap().unwrap().state,
        AccountState::Active
    );

    h.fake.release_full_reads();
    run.await.unwrap().unwrap();
    assert_eq!(h.live("cal1", &all), all);
    let col = h.collection("cal1").unwrap();
    assert_eq!(col.status.coverage, Coverage::Full);
    assert!(col.cursor.is_some() && col.active_read.is_none());
    assert_eq!(h.entity_changes(ChangeOp::Created).len(), 3);
    let calls = h.fake.calls();
    assert_eq!((calls.window_reads, calls.full_reads), (1, 1));
    // Every commit was notified, in order, ending at the head.
    let commits = h.commits.lock().unwrap().clone();
    assert!(commits.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(commits.last(), Some(&h.store().head().unwrap()));
}

#[tokio::test]
async fn unchanged_validator_writes_nothing() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let deltas = h.fake.calls().deltas;
    let entity = h.entity_of("cal1", "a");

    // The same object again (same validator) shows up in the next delta.
    let start = h.clock_now() + SignedDuration::from_hours(24);
    h.put("cal1", "a", "v1", &single("a", start), None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    assert_eq!(h.entity_changes(ChangeOp::Updated), [], "no entity write");

    // A new validator does write.
    h.put("cal1", "a", "v2", &single("a", start), None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.entity_changes(ChangeOp::Updated), [entity]);
}

#[tokio::test]
async fn absence_deletes_only_after_a_completed_full_read() {
    let h = H::new();
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    let b = h.entity_of("cal1", "b");

    // `b` disappears while the delta cursor is expired: only a full read can tell.
    h.fake.delete(&cal("cal1"), &RemoteKey("b".into()));
    h.fake.expire_cursors();
    h.fake
        .fail(Op::Fetch, SyncError::Transient("network down".into()));
    // After the expired delta and the one page of the listing.
    h.fake
        .fail_after(Op::Page, 2, SyncError::Transient("network down".into()));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();

    // The full read completed, but its verification failed: nothing deleted yet.
    let col = h.collection("cal1").unwrap();
    assert!(col.active_read.is_some() && col.read_complete);
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    assert!(col.status.error.is_some());

    h.advance(Duration::from_secs(120));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "c"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), [b]);
    let col = h.collection("cal1").unwrap();
    assert!(col.active_read.is_none() && col.status.error.is_none());
}

#[tokio::test]
async fn deletion_guard_keeps_items_a_second_read_finds() {
    let h = H::new();
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    let fetches = h.fake.calls().fetch;

    // A full read misses `c` although it still exists.
    h.fake.hide_from_reads(&cal("cal1"), &RemoteKey("c".into()));
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();

    assert_eq!(h.fake.calls().full_reads, 2);
    assert_eq!(h.fake.calls().fetch, fetches + 1, "missing items verified");
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
    assert!(h.collection("cal1").unwrap().active_read.is_none());
}

#[tokio::test]
async fn expired_cursor_reads_everything_again_without_duplicates() {
    let h = H::new();
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.connect_and_sync().await;
    h.fake.expire_cursors();
    h.put_at("d", 2);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();

    assert_eq!(h.fake.calls().full_reads, 2);
    let keys = ["a", "b", "c", "d"];
    assert_eq!(h.live("cal1", &keys), keys);
    let mut created = h.entity_changes(ChangeOp::Created);
    created.sort();
    created.dedup();
    assert_eq!(created.len(), 4, "one entity per item");
    assert_eq!(h.entity_changes(ChangeOp::Deleted), []);
    // The new delta cursor works: the next poll is a delta again.
    let deltas = h.fake.calls().deltas;
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    assert_eq!(h.fake.calls().full_reads, 2);
}

#[tokio::test]
async fn full_read_again_on_an_existing_channel_is_followed_by_a_delta() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.control.channels(TENANT, Some(ACCOUNT)).unwrap().len(), 1);
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, 2);
    // After the second full read's snapshot; the channel already exists, so
    // a notification deferred to the read would wait for the push poll.
    h.put_at("b", 2);
    let deltas = h.fake.calls().deltas;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
}

#[tokio::test]
async fn ten_notifications_within_150_ms_cost_one_delta() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let channel = h.control.channels(TENANT, Some(ACCOUNT)).unwrap().remove(0);
    assert_eq!(channel.collection, h.col("cal1"));
    let deltas = h.fake.calls().deltas;

    for _ in 0..10 {
        h.engine.on_push(&channel).await.unwrap();
        assert_eq!(
            h.engine.run_until_idle().await.unwrap(),
            0,
            "still coalescing"
        );
        h.advance(Duration::from_millis(10));
    }
    h.advance(Duration::from_millis(60));
    assert_eq!(h.engine.run_until_idle().await.unwrap(), 1);
    assert_eq!(h.fake.calls().deltas, deltas + 1);
}

#[tokio::test]
async fn idle_writer_stops_and_the_next_write_restarts_it_losing_nothing() {
    let h = H::with(|c| c.writer_idle = Duration::from_millis(50));
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    until(|| h.engine.active_writers() == 0).await;
    let before = h.journal();

    // Each sync finds the writer stopped or running; either way nothing is lost.
    let channel = h.control.channels(TENANT, Some(ACCOUNT)).unwrap().remove(0);
    for (key, day) in [("b", 2), ("c", 3)] {
        h.put_at(key, day);
        h.engine.on_push(&channel).await.unwrap();
        h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
        h.engine.run_until_idle().await.unwrap();
    }
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    let after = h.journal();
    assert_eq!(after[..before.len()], before[..]);
    let seqs: Vec<_> = after.iter().map(|c| c.seq.0).collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
    until(|| h.engine.active_writers() == 0).await;
}

#[tokio::test]
async fn sleeping_lane_runs_a_coalesced_push_when_due() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    let channel = h.control.channels(TENANT, Some(ACCOUNT)).unwrap().remove(0);
    let deltas = h.fake.calls().deltas;

    let _running = h.engine.start();
    // The lanes sleep now.
    idle_for(Duration::from_millis(1)).await;
    h.put_at("b", 2);
    h.engine.on_push(&channel).await.unwrap();
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    // Wait for the commit, not the request: the page lands after the fake has
    // counted the delta.
    until(|| h.live("cal1", &["a", "b"]) == ["a", "b"]).await;
    assert_eq!(h.fake.calls().deltas, deltas + 1);
}

#[tokio::test]
async fn change_before_the_channel_opened_arrives_without_a_notification() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold(Op::Subscribe);
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().subscribe == 1).await;
    // The full read is over and the channel does not exist yet: Google
    // sends nothing for this one.
    h.put_at("b", 2);
    h.fake.release(Op::Subscribe);
    run.await.unwrap().unwrap();
    assert_eq!(h.live("cal1", &["a", "b"]), ["a"]);

    let deltas = h.fake.calls().deltas;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
}

#[tokio::test]
async fn catch_up_reads_what_changed_while_the_node_was_down() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    h.engine.run_until_idle().await.unwrap();
    // The notification for this one went to a dead node.
    h.put_at("b", 2);

    let engine = h.restart();
    assert_eq!(engine.catch_up().await.unwrap(), 1, "one channel");
    let deltas = h.fake.calls().deltas;
    h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
}

#[tokio::test]
async fn full_read_cut_off_after_its_end_still_schedules_the_collection() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold(Op::Subscribe);
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    // The full read has ended and committed; the process dies in its
    // `synced`, before a channel or the next poll exists.
    until(|| h.fake.calls().subscribe == 1).await;
    run.abort();
    let _ = run.await;
    h.fake.release(Op::Subscribe);

    let engine = h.restart();
    h.advance(h.config.lease_for + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.control.channels(TENANT, Some(ACCOUNT)).unwrap().len(), 1);
    h.put_at("b", 2);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &["a", "b"]), ["a", "b"]);
}

#[tokio::test]
async fn leased_job_runs_again_after_restart_and_never_twice_at_once() {
    let h = H::new();
    for k in ["a", "b", "c"] {
        h.put_at(k, 1);
    }
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;
    // The process dies in the middle of the full read job.
    run.abort();
    let _ = run.await;
    h.fake.release_full_reads();

    let engine = h.restart();
    assert_eq!(
        engine.run_until_idle().await.unwrap(),
        0,
        "the job is still leased by the dead process"
    );
    h.advance(h.config.lease_for + Duration::from_secs(1));
    assert!(engine.run_until_idle().await.unwrap() >= 1);

    assert_eq!(h.fake.calls().full_reads, 2);
    assert_eq!(h.live("cal1", &["a", "b", "c"]), ["a", "b", "c"]);
    let col = h.collection("cal1").unwrap();
    assert_eq!(col.status.coverage, Coverage::Full);
    let mut created = h.entity_changes(ChangeOp::Created);
    let n = created.len();
    created.sort();
    created.dedup();
    assert_eq!((n, created.len()), (3, 3));
}

#[tokio::test]
async fn reauth_required_marks_the_account_and_stops_polling() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.fake.fail(
        Op::Page,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    );
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(
        h.control.account(ACCOUNT).unwrap().unwrap().state,
        AccountState::ReauthRequired
    );
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!(error.message, "rejected");

    let calls = h.fake.calls();
    h.advance(h.config.rediscover_every * 2);
    h.engine.run_until_idle().await.unwrap();
    let after = h.fake.calls();
    assert_eq!((after.pages, after.discover), (calls.pages, calls.discover));
}

#[tokio::test]
async fn reauth_raised_by_a_discovery_is_recorded_with_its_reason() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.fake.fail(
        Op::Discover,
        SyncError::ReauthRequired {
            reason: ReauthReason::EndpointMoved,
        },
    );
    h.connect();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(
        h.control.account(ACCOUNT).unwrap().unwrap().state,
        AccountState::ReauthRequired
    );
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!((error.message.as_str(), error.permanent), ("endpoint_moved", true));
}

#[tokio::test]
async fn missing_calendar_is_deleted_only_by_a_complete_discovery() {
    let h = H::new();
    h.fake.add_collection(meta("cal2"));
    h.put("cal2", "x", "v1", &single("x", h.clock_now()), None);
    h.connect_and_sync().await;
    assert_eq!(h.live("cal2", &["x"]), ["x"]);

    h.fake.unlist_collection(&cal("cal2"));
    h.fake.fail(
        Op::Discover,
        SyncError::PartialDiscovery {
            found: vec![meta("cal1")],
            source: "second page failed".into(),
        },
    );
    h.advance(h.config.rediscover_every + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(!h.collection("cal2").unwrap().gone);
    assert_eq!(h.live("cal2", &["x"]), ["x"]);
    assert_eq!(account_error(&h), Some(("second page failed".into(), false)));

    let cal2 = h.col("cal2");
    let x = h.entity_of("cal2", "x");
    h.advance(h.config.rediscover_every + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.collection("cal2").is_none(), "purged");
    assert_eq!(account_error(&h), None);
    assert_eq!(h.entity_changes(ChangeOp::Deleted), [x]);
    assert!(
        h.journal()
            .iter()
            .any(|c| c.target == ChangeTarget::Collection(cal2) && c.op == ChangeOp::Deleted)
    );
}

/// A daily series of five from 2027-01-04 09:00 Prague.
fn series(uid: &str) -> CalendarEvent {
    ev(json!({
        "uid": uid, "start": "2027-01-04T09:00:00", "timeZone": "Europe/Prague",
        "duration": "PT1H", "recurrenceRules": ["FREQ=DAILY;COUNT=5"]
    }))
}

fn exception(uid: &str, status: &str, start: &str) -> CalendarEvent {
    ev(json!({
        "uid": uid, "start": start, "timeZone": "Europe/Prague", "duration": "PT1H",
        "recurrenceId": "2027-01-05T09:00:00", "recurrenceIdTimeZone": "Europe/Prague",
        "status": status
    }))
}

/// What starts in January 2027. Other events of these tests are 60 days ahead:
/// outside it, and within the window read.
fn starts(h: &H) -> Vec<String> {
    h.range(ts("2027-01-01T00:00:00Z"), ts("2027-02-01T00:00:00Z"))
        .occurrences
        .iter()
        .map(|o| o.start.to_string())
        .collect()
}

#[tokio::test]
async fn cancelled_instance_of_imported_series_joins_its_master() {
    let h = H::new();
    // Imported series: the master keeps a foreign iCalUID its instances do not share.
    h.put(
        "cal1",
        "m1",
        "v1",
        &series("foreign-123@outlook.example"),
        None,
    );
    h.put(
        "cal1",
        "m1_20270105T080000Z",
        "v1",
        &exception("m1@google.example", "cancelled", "2027-01-05T09:00:00"),
        Some("m1"),
    );
    h.connect_and_sync().await;

    assert_eq!(
        starts(&h),
        [
            "2027-01-04T08:00:00Z",
            "2027-01-06T08:00:00Z",
            "2027-01-07T08:00:00Z",
            "2027-01-08T08:00:00Z"
        ]
    );
}

#[tokio::test]
async fn exception_on_an_earlier_page_joins_when_its_master_lands() {
    let h = H::new();
    // Page size 2: `a-exc` and `b-filler` come on page one, the master on page two.
    h.put(
        "cal1",
        "a-exc",
        "v1",
        &exception("z-master", "confirmed", "2027-01-05T15:00:00"),
        Some("z-master"),
    );
    h.put_at("b-filler", 60);
    h.put("cal1", "z-master", "v1", &series("z-master"), None);
    h.connect_and_sync().await;

    assert_eq!(
        starts(&h),
        [
            "2027-01-04T08:00:00Z",
            "2027-01-05T14:00:00Z",
            "2027-01-06T08:00:00Z",
            "2027-01-07T08:00:00Z",
            "2027-01-08T08:00:00Z"
        ]
    );
}

/// A series `master` with a changed occurrence `child` is deleted at the
/// provider, which reports the occurrence as cancelled (Google does). The
/// delta (page size 2, key order; `filler` changes too when set) leaves
/// neither live, and a full read afterwards, which does not list the
/// cancelled occurrence of a deleted series, changes nothing. With
/// `synced` false the series is created and deleted between two reads.
async fn deleted_series_leaves_no_exception(master: &str, child: &str, filler: Option<&str>, synced: bool) {
    let h = H::new();
    h.put_at("anchor", 60);
    let put_series = || {
        h.put("cal1", master, "v1", &series(master), None);
        h.put(
            "cal1",
            child,
            "v1",
            &exception(master, "confirmed", "2027-01-05T11:00:00"),
            Some(master),
        );
    };
    if synced {
        put_series();
    }
    h.connect_and_sync().await;
    if !synced {
        put_series();
    }
    let keys = ["anchor", child, master];
    let mut all = vec!["anchor", child, master];
    all.sort();
    assert_eq!(h.live("cal1", &keys), if synced { all } else { vec!["anchor"] });

    h.fake.delete(&cal("cal1"), &RemoteKey(master.into()));
    h.put(
        "cal1",
        child,
        "v2",
        &exception(master, "cancelled", "2027-01-05T09:00:00"),
        Some(master),
    );
    if let Some(f) = filler {
        h.put_at(f, 61);
    }
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &keys), ["anchor"], "after the delta");
    assert_eq!(starts(&h), Vec::<String>::new());

    let journal = h.journal().len();
    h.fake.delete(&cal("cal1"), &RemoteKey(child.into()));
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &keys), ["anchor"], "after the full read");
    assert_eq!(h.journal().len(), journal, "the full read found nothing to fix");
}

#[tokio::test]
async fn deleted_series_takes_its_cancelled_exception_on_the_same_page() {
    deleted_series_leaves_no_exception("m", "m_20270105T080000Z", None, true).await;
}

#[tokio::test]
async fn deleted_series_takes_its_exception_from_an_earlier_page() {
    deleted_series_leaves_no_exception("z", "a_z", Some("b"), true).await;
}

#[tokio::test]
async fn cancelled_exception_after_its_deleted_series_is_removed() {
    deleted_series_leaves_no_exception("m", "m_20270105T080000Z", Some("a"), true).await;
}

#[tokio::test]
async fn cancelled_exception_of_a_series_never_read_is_removed() {
    deleted_series_leaves_no_exception("m", "m_20270105T080000Z", Some("a"), false).await;
}

#[tokio::test]
async fn cancelled_exception_before_its_new_series_in_a_delta_stays() {
    let h = H::new();
    h.put_at("anchor", 60);
    h.connect_and_sync().await;

    // Page size 2: `a_z` and `b` on page one, the new series `z` on page two.
    h.put(
        "cal1",
        "a_z",
        "v1",
        &exception("z", "cancelled", "2027-01-05T09:00:00"),
        Some("z"),
    );
    h.put_at("b", 61);
    h.put("cal1", "z", "v1", &series("z"), None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();

    assert_eq!(h.live("cal1", &["a_z", "z"]), ["a_z", "z"]);
    assert_eq!(
        starts(&h),
        [
            "2027-01-04T08:00:00Z",
            "2027-01-06T08:00:00Z",
            "2027-01-07T08:00:00Z",
            "2027-01-08T08:00:00Z"
        ]
    );
}

/// A series `z` with the moved occurrence `child` is deleted, then restored
/// with the same ids (Google's trash). `filler` puts `child` on the page
/// before `z` (page size 2, key order).
async fn restored_series_keeps_its_exception(child: &str, filler: Option<&str>) {
    let h = H::new();
    let moved = |validator: &str, status: &str| {
        h.put(
            "cal1",
            child,
            validator,
            &exception("z", status, "2027-01-05T11:00:00"),
            Some("z"),
        );
    };
    h.put("cal1", "z", "v1", &series("z"), None);
    moved("v1", "confirmed");
    h.connect_and_sync().await;
    let poll = || h.advance(h.config.poll_every_push + Duration::from_secs(1));

    h.fake.delete(&cal("cal1"), &RemoteKey("z".into()));
    moved("v2", "cancelled");
    poll();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &[child, "z"]), Vec::<String>::new());

    h.put("cal1", "z", "v3", &series("z"), None);
    moved("v3", "confirmed");
    if let Some(f) = filler {
        h.put_at(f, 61);
    }
    poll();
    h.engine.run_until_idle().await.unwrap();
    let mut live = vec![child, "z"];
    live.sort();
    assert_eq!(h.live("cal1", &[child, "z"]), live);
    assert_eq!(
        starts(&h),
        [
            "2027-01-04T08:00:00Z",
            "2027-01-05T10:00:00Z",
            "2027-01-06T08:00:00Z",
            "2027-01-07T08:00:00Z",
            "2027-01-08T08:00:00Z"
        ]
    );
}

#[tokio::test]
async fn restored_series_keeps_its_exception_on_the_same_page() {
    restored_series_keeps_its_exception("z_x", None).await;
}

#[tokio::test]
async fn restored_series_keeps_its_exception_from_an_earlier_page() {
    restored_series_keeps_its_exception("a_z", Some("b")).await;
}

/// Series `z` was deleted in an earlier delta; a later delta lists its
/// exception `z_x` live again (the organizer edits one instance of a series
/// the invitee deleted). It stays, as a full read keeps it.
#[tokio::test]
async fn live_exception_of_a_deleted_series_stays_as_a_full_read_keeps_it() {
    let h = H::new();
    let moved = |validator: &str, status: &str| {
        h.put(
            "cal1",
            "z_x",
            validator,
            &exception("z", status, "2027-01-05T11:00:00"),
            Some("z"),
        );
    };
    h.put("cal1", "z", "v1", &series("z"), None);
    moved("v1", "confirmed");
    h.connect_and_sync().await;
    let sync = || async {
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
    };

    h.fake.delete(&cal("cal1"), &RemoteKey("z".into()));
    moved("v2", "cancelled");
    sync().await;
    assert_eq!(h.live("cal1", &["z", "z_x"]), Vec::<String>::new());

    moved("v3", "confirmed");
    sync().await;
    assert_eq!(h.live("cal1", &["z", "z_x"]), ["z_x"], "after the delta");

    let journal = h.journal().len();
    h.fake.expire_cursors();
    sync().await;
    assert_eq!(h.live("cal1", &["z", "z_x"]), ["z_x"], "after the full read");
    assert_eq!(h.journal().len(), journal, "the full read found nothing to fix");
}

/// How the provider answers about the exception `a_x` of the series `a`
/// deleted on the first page of an interrupted delta.
#[derive(Clone, Copy, PartialEq)]
enum Child {
    /// Listed as cancelled, on the first page.
    Cancelled,
    /// Not listed; a direct read does not find it.
    Gone,
    /// Listed live, on the first page.
    Live,
}

/// Series `a` with the exception `a_x` is deleted. The delta (page size 2)
/// breaks off after its first page and goes on from there, in a new process
/// with `restart`. Returns which of the two are live then, and after a
/// full read.
async fn interrupted_delta(child: Child, stored: bool, restart: bool) -> [Vec<String>; 2] {
    let h = H::new();
    let put = |validator: &str, status: &str| {
        let ev = exception("a", status, "2027-01-05T11:00:00");
        h.put("cal1", "a_x", validator, &ev, Some("a"));
    };
    let series = || {
        h.put("cal1", "a", "v1", &series("a"), None);
        put("v1", "confirmed");
    };
    h.put_at("anchor", 1);
    if stored {
        series();
    }
    h.connect_and_sync().await;
    if !stored {
        series();
    }

    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    match child {
        Child::Cancelled => put("v2", "cancelled"),
        Child::Live => put("v2", "confirmed"),
        Child::Gone => {
            h.put_at("a_y", 2);
            h.fake.hide_from_fetch(&cal("cal1"), &RemoteKey("a_x".into()));
        }
    }
    h.put_at("b", 2);
    h.fake.fail_after(Op::Page, 1, SyncError::Transient("cut off".into()));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &["a", "b"]), Vec::<String>::new(), "only page one");

    let engine = if restart { h.restart() } else { h.engine.clone() };
    let poll = || h.advance(h.config.poll_every_push + Duration::from_secs(1));
    poll();
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.live("cal1", &["b"]), ["b"], "the delta went on");
    let resumed = h.live("cal1", &["a", "a_x"]);

    if child != Child::Live {
        h.fake.delete(&cal("cal1"), &RemoteKey("a_x".into()));
    }
    h.fake.expire_cursors();
    poll();
    engine.run_until_idle().await.unwrap();
    [resumed, h.live("cal1", &["a", "a_x"])]
}

#[tokio::test]
async fn interrupted_delta_still_removes_the_exceptions_of_a_deleted_series() {
    for child in [Child::Cancelled, Child::Gone] {
        for restart in [false, true] {
            let live = interrupted_delta(child, true, restart).await;
            assert_eq!(live, [Vec::<String>::new(), Vec::new()]);
        }
    }
}

#[tokio::test]
async fn interrupted_delta_still_removes_a_cancelled_exception_of_a_series_never_read() {
    let live = interrupted_delta(Child::Cancelled, false, true).await;
    assert_eq!(live, [Vec::<String>::new(), Vec::new()]);
}

/// The store shows it like the exception of a deleted series; only the
/// provider can tell that it stays.
#[tokio::test]
async fn interrupted_delta_keeps_a_live_exception_as_a_full_read_does() {
    for restart in [false, true] {
        let live = interrupted_delta(Child::Live, true, restart).await;
        assert_eq!(live, [["a_x"], ["a_x"]]);
    }
}

#[tokio::test]
async fn normal_series_with_shared_uid_is_unchanged() {
    let h = H::new();
    h.put("cal1", "s", "v1", &series("s@google.com"), None);
    h.put(
        "cal1",
        "s_20270105T080000Z",
        "v1",
        &exception("s@google.com", "confirmed", "2027-01-05T11:00:00"),
        Some("s"),
    );
    h.put("cal1", "t", "v1", &series("t@google.com"), None);
    h.put(
        "cal1",
        "t_20270105T080000Z",
        "v1",
        &exception("t@google.com", "cancelled", "2027-01-05T09:00:00"),
        Some("t"),
    );
    h.connect_and_sync().await;

    let mut expected = vec![
        "2027-01-04T08:00:00Z",
        "2027-01-04T08:00:00Z",
        "2027-01-05T10:00:00Z",
        "2027-01-06T08:00:00Z",
        "2027-01-06T08:00:00Z",
        "2027-01-07T08:00:00Z",
        "2027-01-07T08:00:00Z",
        "2027-01-08T08:00:00Z",
        "2027-01-08T08:00:00Z",
    ];
    expected.sort();
    let mut got = starts(&h);
    got.sort();
    assert_eq!(got, expected);
}

#[tokio::test]
async fn too_expensive_series_is_reported_unindexed_not_empty() {
    let h = H::new();
    let minutely = ev(json!({
        "uid": "busy", "start": "2000-01-01T00:00:00", "timeZone": "Etc/UTC",
        "duration": "PT1M", "recurrenceRules": ["FREQ=MINUTELY"]
    }));
    h.put("cal1", "busy", "v1", &minutely, None);
    h.connect_and_sync().await;

    let entity = h.entity_of("cal1", "busy");
    let now = h.clock_now();
    let page = h.range(now, now + SignedDuration::from_hours(24 * 7));
    assert!(page.occurrences.iter().all(|o| o.entity != entity));
    assert!(page.unindexed.iter().any(|s| s.entity == entity));
    assert_eq!(h.live("cal1", &["busy"]), ["busy"]);
}

#[tokio::test]
async fn failed_index_extension_keeps_indexed_occurrences() {
    let h = H::with(|c| c.index_forward = Duration::from_secs(400 * 86_400));
    let now = h.clock_now();
    // A rule that never matches walks day by day from DTSTART; 100 000 empty days
    // make the expansion too expensive. DTSTART sits so that the first horizon
    // stays below that and the moved one does not.
    let horizon = now + SignedDuration::from_hours(24 * 400);
    let dtstart = (horizon + SignedDuration::from_hours(24 * (30 - 100_000)))
        .to_zoned(TimeZone::UTC)
        .datetime()
        .round(jiff::Unit::Day)
        .unwrap();
    let rdate = (now + SignedDuration::from_hours(24 * 10))
        .to_zoned(TimeZone::UTC)
        .datetime()
        .round(jiff::Unit::Hour)
        .unwrap();
    let odd = ev(json!({
        "uid": "odd", "start": dtstart.to_string(), "timeZone": "Etc/UTC", "duration": "PT1H",
        "recurrenceRules": ["FREQ=DAILY;BYMONTH=2;BYMONTHDAY=30"],
        "recurrenceOverrides": { rdate.to_string(): {} }
    }));
    h.put("cal1", "odd", "v1", &odd, None);
    // Control: a plain daily series whose horizon does move.
    let plain = ev(json!({
        "uid": "plain", "start": "2026-01-01T09:00:00", "timeZone": "Etc/UTC",
        "duration": "PT1H", "recurrenceRules": ["FREQ=DAILY"]
    }));
    h.put("cal1", "plain", "v1", &plain, None);
    h.connect_and_sync().await;

    let entity = h.entity_of("cal1", "odd");
    let control = h.entity_of("cal1", "plain");
    let horizon_of = |h: &H, e: EntityId| {
        let refs = h.store().series_to_extend(Timestamp::MAX, 10).unwrap();
        refs.into_iter()
            .find(|s| s.entity == e)
            .unwrap()
            .indexed_until
    };
    let rdate = rdate.to_zoned(TimeZone::UTC).unwrap().timestamp();
    let around = |h: &H| {
        h.range(
            rdate - SignedDuration::from_hours(1),
            rdate + SignedDuration::from_hours(2),
        )
    };
    assert!(around(&h).occurrences.iter().any(|o| o.entity == entity));
    let old = horizon_of(&h, entity);
    let control_before = horizon_of(&h, control);

    h.advance(Duration::from_secs(60 * 86_400));
    h.engine.run_until_idle().await.unwrap();

    // The extension failed: rows and horizon stay, the series reports unindexed past it.
    assert!(around(&h).occurrences.iter().any(|o| o.entity == entity));
    assert!(
        horizon_of(&h, control) > control_before,
        "the extension job ran"
    );
    assert_eq!(horizon_of(&h, entity), old);
    let page = h.range(old, old + SignedDuration::from_hours(24 * 30));
    assert!(page.unindexed.iter().any(|s| s.entity == entity));

    // An edit re-expands the series: the new horizon is too expensive, so it
    // falls back to the previous one and keeps the indexed occurrences.
    h.put("cal1", "odd", "v2", &odd, None);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(
        h.store()
            .items_by_remote(h.col("cal1"), &[RemoteKey("odd".into())])
            .unwrap()[0]
            .validator
            .0,
        "v2"
    );
    assert!(around(&h).occurrences.iter().any(|o| o.entity == entity));
    assert_eq!(horizon_of(&h, entity), old);
}

/// Decodes like [`CanonicalCodec`] but panics on the event with uid "boom".
struct PanickingCodec;

impl Codec<Event> for PanickingCodec {
    const MAPPING_VERSION: u32 = 1;

    fn decode(raw: &Raw) -> Decoded<CalendarEvent> {
        let d = CanonicalCodec::decode(raw);
        if let Decoded::Canonical(ev) = &d
            && ev.uid == "boom"
        {
            panic!("codec bug");
        }
        d
    }
}

/// A vault like syncd's: the tokens live in the control store and go with
/// the account.
struct AccountVault {
    control: Arc<SqliteControl>,
    inner: Arc<MemoryVault>,
}

impl TokenVault for AccountVault {
    fn load(&self, account: AccountId) -> Result<Option<Credentials>, StoreError> {
        if self.control.account(account)?.is_none() {
            return Ok(None);
        }
        self.inner.load(account)
    }

    fn store(&self, account: AccountId, t: &Credentials) -> Result<(), StoreError> {
        self.inner.store(account, t)
    }
}

impl H {
    /// Makes the stored access token due, so the next job refreshes it.
    fn expire_access(&self) {
        let Some(Credentials::OAuth(mut tokens)) = self.vault.load(ACCOUNT).unwrap() else {
            panic!("the account has OAuth tokens");
        };
        tokens.access_until = self.clock_now();
        self.vault
            .store(ACCOUNT, &Credentials::OAuth(tokens))
            .unwrap();
    }

    fn account_vault(&self) -> Arc<dyn TokenVault> {
        Arc::new(AccountVault {
            control: self.control.clone(),
            inner: self.vault.clone(),
        })
    }

    fn state(&self) -> Option<AccountState> {
        self.control.account(ACCOUNT).unwrap().map(|a| a.state)
    }
}

#[tokio::test]
async fn busy_collection_neither_blocks_the_lane_nor_runs_twice() {
    let h = H::with(|c| c.sync_concurrency = 2);
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let ch = h.control.channels(TENANT, Some(ACCOUNT)).unwrap().remove(0);
    let before = h.fake.calls();
    let full_before = h.collection("cal1").unwrap().status.full_read_at;

    // The safety poll finds its cursor expired and holds a full read.
    h.fake.expire_cursors();
    h.fake.hold_full_reads();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let running = h.engine.start();
    until(|| h.fake.calls().full_reads == before.full_reads + 1).await;

    // A push for the same collection takes the second slot of the lane and
    // gives it back: discovery still runs.
    h.engine.on_push(&ch).await.unwrap();
    h.advance(Duration::from_secs(1));
    idle_for(Duration::from_millis(40)).await;
    h.connect();
    until(|| h.fake.calls().discover == before.discover + 1).await;

    h.fake.release_full_reads();
    until(|| h.collection("cal1").unwrap().status.full_read_at > full_before).await;
    drop(running);
    assert_eq!(
        h.fake.calls().max_open_reads,
        1,
        "one collection read twice at once"
    );
}

#[tokio::test]
async fn panicking_job_is_recorded_and_retried_with_backoff() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let start = h.clock_now() + SignedDuration::from_hours(24);
    h.put("cal1", "boom", "v1", &single("boom", start), None);
    let engine = h.engine_with::<PanickingCodec>(h.vault.clone());
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();

    let err = h.collection("cal1").unwrap().status.error.unwrap();
    assert!(
        err.message.contains("codec bug") && !err.permanent,
        "{err:?}"
    );
    // Back after the first backoff step, with the attempt counted.
    let (now, lease) = (h.clock_now(), Duration::from_secs(60));
    let early = h
        .control
        .lease_due(Lane::Sync, now + SignedDuration::from_secs(9), 10, lease)
        .unwrap();
    assert!(early.is_empty());
    let jobs = h
        .control
        .lease_due(Lane::Sync, now + SignedDuration::from_secs(11), 10, lease)
        .unwrap();
    let job = jobs
        .iter()
        .find(|j| matches!(j.spec.kind, JobKind::Sync { .. }))
        .unwrap();
    assert_eq!(job.attempts, 1);
}

#[tokio::test]
async fn removing_an_account_stops_its_channels_before_its_tokens_go() {
    let h = H::new();
    h.fake.add_collection(meta("cal2"));
    h.put_at("a", 1);
    h.connect_and_sync().await;
    assert_eq!(h.fake.channels().len(), 2);

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap();
    assert_eq!(h.fake.calls().unsubscribe, 2);
    assert!(h.fake.channels().is_empty());
    assert_eq!(h.state(), None);
    assert!(
        h.control
            .channels(TENANT, Some(ACCOUNT))
            .unwrap()
            .is_empty()
    );
    assert!(h.store().collections().unwrap().is_empty());

    // Nothing of the account runs any more.
    let calls = h.fake.calls();
    h.advance(h.config.rediscover_every * 2);
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls(), calls);
}

#[tokio::test]
async fn removal_keeps_channels_and_tokens_when_a_refresh_fails_transiently() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // An expired access token: the removal refreshes it first, and that fails.
    h.expire_access();
    h.fake
        .fail(Op::Refresh, SyncError::Transient("network".into()));

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap_err();
    assert_eq!(h.fake.channels().len(), 1, "still live at the provider");
    assert_eq!(h.control.channels(TENANT, Some(ACCOUNT)).unwrap().len(), 1);
    assert_eq!(h.state(), Some(AccountState::Removing));

    // The resumed removal stops the channel with the kept tokens.
    h.advance(h.config.lease_for + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.state(), None);
    assert!(h.fake.channels().is_empty());
}

#[tokio::test]
async fn removal_without_a_grant_forgets_the_channels() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.expire_access();
    h.fake.fail(
        Op::Refresh,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    );

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap();
    assert_eq!(h.state(), None);
    assert!(
        h.control
            .channels(TENANT, Some(ACCOUNT))
            .unwrap()
            .is_empty()
    );
    // Nothing can stop it at the provider; it expires there.
    assert_eq!(h.fake.calls().unsubscribe, 0);
}

#[tokio::test]
async fn removal_cut_short_continues_after_a_restart() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // The process died right after marking the account.
    h.control
        .set_account_state(ACCOUNT, AccountState::Removing)
        .unwrap();

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    h.advance(h.config.rediscover_every + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.state(), None);
    assert_eq!(h.fake.calls().unsubscribe, 1);
    assert!(h.fake.channels().is_empty());
    assert!(h.store().collections().unwrap().is_empty());
}

#[tokio::test]
async fn unauthorized_twice_in_a_row_requires_sign_in() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // Each attempt refreshes the token and tries again once.
    for _ in 0..4 {
        h.fake.fail(Op::Page, SyncError::Unauthorized);
    }
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.state(), Some(AccountState::Active));
    assert!(h.collection("cal1").unwrap().status.error.is_some());

    h.advance(Duration::from_secs(11));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.state(), Some(AccountState::ReauthRequired));
}

#[tokio::test]
async fn removal_during_a_discovery_leaves_nothing_behind() {
    let h = H::new();
    h.fake.hold(Op::Discover);
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().discover == 1).await;

    // The discovery waits on the provider while the account is removed.
    let engine = h.engine.clone();
    let remove = tokio::spawn(async move { engine.remove_account(ACCOUNT).await });
    idle_for(Duration::from_secs(60)).await;
    assert_ne!(h.state(), Some(AccountState::Removing), "removal waits");
    assert!(!remove.is_finished(), "removal waits for the discovery");
    h.fake.release(Op::Discover);
    remove.await.unwrap().unwrap();
    run.await.unwrap().unwrap();

    assert_eq!(h.state(), None);
    assert!(h.store().collections().unwrap().is_empty());
    assert!(h.fake.channels().is_empty());
    assert!(
        h.control
            .channels(TENANT, Some(ACCOUNT))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn channel_opened_while_the_account_is_removed_is_stopped() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold(Op::Subscribe);
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().subscribe == 1).await;

    let engine = h.engine.clone();
    let remove = tokio::spawn(async move { engine.remove_account(ACCOUNT).await });
    until(|| h.state() == Some(AccountState::Removing)).await;
    h.fake.release(Op::Subscribe);
    remove.await.unwrap().unwrap();
    run.await.unwrap().unwrap();

    assert_eq!(h.state(), None);
    assert!(h.fake.channels().is_empty());
    assert!(
        h.control
            .channels(TENANT, Some(ACCOUNT))
            .unwrap()
            .is_empty()
    );
    assert!(h.store().collections().unwrap().is_empty());
}

#[tokio::test]
async fn channel_opened_while_the_account_is_paused_is_stopped() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold(Op::Subscribe);
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().subscribe == 1).await;

    h.control
        .set_account_state(ACCOUNT, AccountState::Paused)
        .unwrap();
    h.fake.release(Op::Subscribe);
    run.await.unwrap().unwrap();

    assert!(h.fake.channels().is_empty());
    assert!(
        h.control
            .channels(TENANT, Some(ACCOUNT))
            .unwrap()
            .is_empty()
    );
}

/// Pending and open channel ids in the control store.
fn channel_rows(h: &H) -> (Vec<ChannelId>, Vec<ChannelId>) {
    let (pending, open): (Vec<_>, Vec<_>) = h
        .control
        .channels(TENANT, Some(ACCOUNT))
        .unwrap()
        .into_iter()
        .partition(|c| c.open().is_none());
    let ids = |v: Vec<ChannelRecord>| v.iter().map(|c| c.id().clone()).collect();
    (ids(pending), ids(open))
}

#[tokio::test]
async fn lost_subscribe_reply_leaves_a_pending_channel_the_next_sync_stops() {
    let h = H::new();
    h.put_at("a", 1);
    // Google opened the channel; the reply never arrived (or the process
    // died before storing it).
    h.fake
        .lose_subscribe_reply(SyncError::Transient("timeout".into()));
    h.connect_and_sync().await;
    let lost = h.fake.channels();
    assert_eq!(lost.len(), 1, "running at the provider");
    assert_eq!(
        channel_rows(&h),
        (lost.clone(), vec![]),
        "stored as pending"
    );

    // A restarted node: a pending channel is not caught up and never renewed.
    let engine = h.restart();
    assert_eq!(engine.catch_up().await.unwrap(), 0);
    h.control
        .enqueue(&JobSpec {
            tenant: TENANT,
            lane: Lane::Background,
            kind: JobKind::RenewChannel {
                channel: lost[0].clone(),
            },
            priority: 0,
            due: h.clock_now(),
            dedup: None,
        })
        .unwrap();
    engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().subscribe, 1, "not renewed");
    assert_eq!(channel_rows(&h).0, lost);

    // The next sync opens a channel and stops the lost one with its resource.
    h.advance(h.config.poll_every + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    let (pending, open) = channel_rows(&h);
    assert!(pending.is_empty(), "{pending:?}");
    assert_eq!(open.len(), 1);
    assert_ne!(open, lost);
    assert_eq!(h.fake.channels(), open, "the lost channel is stopped");
}

#[tokio::test]
async fn lost_renewal_reply_is_stopped_by_the_next_renewal() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let (_, first) = channel_rows(&h);
    assert_eq!(first.len(), 1);

    h.fake
        .lose_subscribe_reply(SyncError::Transient("timeout".into()));
    // The fake's channels live 24 h; renewal is due at two thirds of that.
    h.advance(Duration::from_secs(16 * 3600 + 1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.channels().len(), 2, "the lost one runs too");
    let (lost, open) = channel_rows(&h);
    assert_eq!((lost.len(), &open), (1, &first));

    // The renewal retries, opens a third channel and stops both others.
    h.advance(Duration::from_secs(3600));
    h.engine.run_until_idle().await.unwrap();
    let (pending, open) = channel_rows(&h);
    assert!(pending.is_empty(), "{pending:?}");
    assert_eq!(open.len(), 1);
    assert!(!open.contains(&first[0]) && !open.contains(&lost[0]));
    assert_eq!(h.fake.channels(), open);
}

#[tokio::test]
async fn removal_stops_a_pending_channel_with_the_open_ones_resource() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.fake
        .lose_subscribe_reply(SyncError::Transient("timeout".into()));
    h.advance(Duration::from_secs(16 * 3600 + 1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.channels().len(), 2);
    assert_eq!(channel_rows(&h).0.len(), 1, "one pending");

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap();
    assert!(h.fake.channels().is_empty(), "{:?}", h.fake.channels());
    assert_eq!(channel_rows(&h), (vec![], vec![]));
}

#[tokio::test]
async fn removal_forgets_a_pending_channel_it_cannot_stop() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake
        .lose_subscribe_reply(SyncError::Transient("timeout".into()));
    h.connect_and_sync().await;
    assert_eq!(channel_rows(&h).0.len(), 1);

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap();
    assert_eq!(h.state(), None);
    assert_eq!(channel_rows(&h), (vec![], vec![]));
    // No resource id is known for it: it expires at the provider.
    assert_eq!(h.fake.channels().len(), 1);
}

#[tokio::test]
async fn refused_subscribe_leaves_no_pending_channel() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.fail(
        Op::Subscribe,
        SyncError::Permanent("pushNotSupported".into()),
    );
    h.connect_and_sync().await;
    assert_eq!(channel_rows(&h), (vec![], vec![]));
    assert!(h.fake.channels().is_empty());
}

#[tokio::test]
async fn failed_delta_probe_after_a_day_rearms_full_reads_only() {
    const DAY: Duration = Duration::from_secs(86_400);
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // Every cursor expires right after the full read that issued it: after
    // the second such read the collection is full-read-only for a day.
    for _ in 0..2 {
        h.fake.expire_cursors();
        h.advance(musubi_engine::COALESCE + Duration::from_millis(1));
        h.engine.run_until_idle().await.unwrap();
    }
    let calls = h.fake.calls();
    assert_eq!((calls.full_reads, calls.deltas), (3, 2));
    assert!(h.collection("cal1").unwrap().status.error.is_none());

    // The last full read of the day starts before the delta retry is due
    // and ends after it.
    h.fake.expire_cursors();
    h.advance(DAY - Duration::from_secs(1));
    h.fake.hold_full_reads();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 4).await;
    h.advance(Duration::from_secs(2));
    h.fake.release_full_reads();
    run.await.unwrap().unwrap();
    assert_eq!(h.fake.calls().deltas, 2, "no delta during the day");
    assert!(
        h.collection("cal1").unwrap().status.error.is_none(),
        "still full-read-only until a delta is tried"
    );

    // The next sync tries a delta; it fails, and the day starts again.
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.full_reads, calls.deltas), (5, 3));
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let calls = h.fake.calls();
    assert_eq!((calls.full_reads, calls.deltas), (6, 3), "no delta");
    assert!(h.collection("cal1").unwrap().status.error.is_none());
}

#[tokio::test]
async fn subscribe_that_made_no_channel_leaves_no_pending_row() {
    for err in [
        SyncError::RateLimited { retry_after: None },
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected,
        },
    ] {
        let h = H::new();
        h.put_at("a", 1);
        h.fake.fail(Op::Subscribe, err);
        h.connect_and_sync().await;
        assert_eq!(channel_rows(&h).0, Vec::<ChannelId>::new());
        assert!(h.fake.channels().is_empty());
    }
}

#[tokio::test]
async fn removal_resumed_after_a_crash_still_stops_a_pending_channel() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    h.fake
        .lose_subscribe_reply(SyncError::Transient("timeout".into()));
    h.advance(Duration::from_secs(16 * 3600 + 1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.channels().len(), 2);
    let (pending, open) = channel_rows(&h);
    assert_eq!((pending.len(), open.len()), (1, 1));

    // The process dies while the second channel is being stopped.
    let before = h.fake.calls().unsubscribe;
    h.fake.hold(Op::Unsubscribe);
    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    let remove = tokio::spawn(async move { engine.remove_account(ACCOUNT).await });
    until(|| h.fake.calls().unsubscribe == before + 1).await;
    h.fake.release(Op::Unsubscribe);
    h.fake.hold(Op::Unsubscribe);
    until(|| h.fake.calls().unsubscribe == before + 2).await;
    remove.abort();
    let _ = remove.await;
    h.fake.release(Op::Unsubscribe);
    assert_eq!(
        channel_rows(&h),
        (vec![], open),
        "the pending one went first"
    );

    let engine = h.engine_with::<CanonicalCodec>(h.account_vault());
    engine.remove_account(ACCOUNT).await.unwrap();
    assert!(h.fake.channels().is_empty(), "{:?}", h.fake.channels());
    assert_eq!(channel_rows(&h), (vec![], vec![]));
}

/// A delta that breaks off keeps the pages it wrote and says that it failed;
/// the one that goes on stores its state with its last page. A poll that finds
/// nothing writes nothing, yet the time of the sync moves.
#[tokio::test]
async fn a_delta_ends_with_its_last_page_and_a_quiet_one_writes_nothing() {
    let h = H::with(|c| c.page_size = std::num::NonZeroU32::new(1));
    h.put_at("anchor", 1);
    h.connect_and_sync().await;
    let state = || h.collection("cal1").unwrap();
    let poll = async || {
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
    };
    let first = state();

    for (i, k) in ["a", "b", "c"].iter().enumerate() {
        h.put_at(k, 2 + i as i64);
    }
    h.fake.fail_after(Op::Page, 2, SyncError::Transient("cut off".into()));
    poll().await;
    assert_eq!(h.live("cal1", &["a", "b", "c"]).len(), 2, "two pages written");
    let cut = state();
    assert_ne!(cut.cursor, first.cursor);
    assert_eq!(cut.status.synced_at, first.status.synced_at);
    assert!(cut.status.error.is_some());

    poll().await;
    assert_eq!(h.live("cal1", &["a", "b", "c"]).len(), 3);
    let done = state();
    assert!(done.status.synced_at > first.status.synced_at);
    assert_eq!(done.status.error, None);
    assert_eq!(done.status.coverage, Coverage::Full);
    assert_eq!(done.status.full_read_at, first.status.full_read_at);

    let deltas = h.fake.calls().deltas;
    poll().await;
    assert_eq!(h.fake.calls().deltas, deltas + 1);
    let quiet = state();
    assert_eq!((&quiet.status, &quiet.cursor), (&done.status, &done.cursor));
    let seen = h.engine.synced_at(&quiet);
    assert!(seen > quiet.status.synced_at, "{seen:?}");

    // An error is stored with the time of the last sync that worked.
    h.fake.fail(Op::Page, SyncError::Transient("down".into()));
    poll().await;
    let failed = state();
    assert_eq!(failed.status.synced_at, seen);
    assert!(failed.status.error.is_some());
}
