// Store errors that end by themselves: a job that meets one goes on or runs again.

impl H {
    /// Another connection to `file` below the data directory.
    fn sqlite(&self, file: &str) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self._dir.0.join(file)).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c
    }

    /// Every extension of a held lease fails until `DROP TRIGGER no_extend`.
    fn refuse_lease_extensions(&self) -> rusqlite::Connection {
        let c = self.sqlite("control.db");
        c.execute_batch(
            "CREATE TRIGGER no_extend BEFORE UPDATE OF lease_until ON jobs
             WHEN OLD.lease = NEW.lease BEGIN SELECT RAISE(ABORT, 'disk trouble'); END",
        )
        .unwrap();
        c
    }

    /// Lets `d` pass for the engine's clock and for its timers. A store call
    /// that blocks holds up the paused clock of Tokio, so it is moved by hand,
    /// a millisecond further: its timers round up to one. The yields let every
    /// task that became due run up to its next wait.
    async fn pass(&self, d: Duration) {
        self.advance(d);
        tokio::time::advance(d + Duration::from_millis(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
}

// Tokio's clock stands still while anything runs, a store call included: after
// a sleep of one beat the heartbeat's own beat has ended.

#[tokio::test(start_paused = true)]
async fn a_failed_lease_extension_leaves_the_job_running() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;

    let control = h.refuse_lease_extensions();
    tokio::time::sleep(h.config.lease_for / 3).await;
    assert!(!run.is_finished(), "the lease has not ended");

    control.execute_batch("DROP TRIGGER no_extend").unwrap();
    h.fake.release_full_reads();
    run.await.unwrap().unwrap();
    assert_eq!(h.fake.calls().full_reads, 1);
    assert_eq!(h.live("cal1", &["a"]), ["a"]);
}

#[tokio::test(start_paused = true)]
async fn a_job_is_given_up_before_a_lease_that_cannot_be_extended_ends() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;

    let control = h.refuse_lease_extensions();
    let beat = h.config.lease_for / 3;
    h.advance(beat);
    tokio::time::sleep(beat).await;
    assert!(!run.is_finished(), "one more beat fits into the lease");
    h.advance(beat);
    tokio::time::sleep(beat).await;
    assert!(run.is_finished(), "a third of the lease before its end");
    run.await.unwrap().unwrap();

    // The next holder runs it from the start.
    control.execute_batch("DROP TRIGGER no_extend").unwrap();
    h.fake.release_full_reads();
    h.advance(beat + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, 2);
    assert_eq!(h.live("cal1", &["a"]), ["a"]);
}

/// The lane that gave the job up sleeps until its lease ends, and no longer.
#[tokio::test(start_paused = true)]
async fn a_sleeping_lane_takes_a_given_up_job_over_as_its_lease_ends() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let _running = h.engine.start();
    until(|| h.fake.calls().full_reads == 1).await;

    let control = h.refuse_lease_extensions();
    let beat = h.config.lease_for / 3;
    for _ in 0..2 {
        h.advance(beat);
        tokio::time::sleep(beat).await;
    }
    control.execute_batch("DROP TRIGGER no_extend").unwrap();
    h.fake.release_full_reads();
    h.advance(beat - Duration::from_secs(1));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.fake.calls().full_reads, 1, "given up, and the lease still runs");

    h.advance(Duration::from_secs(2));
    until(|| h.fake.calls().full_reads == 2).await;
    assert_eq!(h.engine.late_wakes(), 0, "woken by the lease's end");
}

#[tokio::test(start_paused = true)]
async fn a_job_is_given_up_before_its_lease_ends_while_an_extension_hangs() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;

    // The first extension waits for the lock until the job is given up.
    let control = h.sqlite("control.db");
    control.execute_batch("BEGIN IMMEDIATE").unwrap();
    let beat = h.config.lease_for / 3;
    h.pass(beat).await;
    h.pass(beat).await;
    h.fake.release_full_reads();
    control.execute_batch("COMMIT").unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(h.fake.calls().full_reads, 1, "the lease still runs");

    // Given up, not finished: the next holder runs it from the start.
    h.advance(h.config.lease_for);
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, 2);
    assert_eq!(h.live("cal1", &["a"]), ["a"]);
}

#[tokio::test(start_paused = true)]
async fn a_slow_lease_extension_does_not_put_off_the_next() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;
    let control = h.sqlite("control.db");
    let lease_until = || -> i64 {
        control
            .query_row("SELECT max(lease_until) FROM jobs", [], |r| r.get(0))
            .unwrap()
    };
    let start = lease_until();
    let beat = h.config.lease_for / 3;
    let beats = |n: i64| start + n * i64::try_from(beat.as_micros()).unwrap();

    control.execute_batch("BEGIN IMMEDIATE").unwrap();
    h.pass(beat).await;
    h.pass(beat / 2).await;
    control.execute_batch("COMMIT").unwrap();
    until(|| lease_until() == beats(1)).await;

    h.pass(beat / 2).await;
    until(|| lease_until() == beats(2)).await;
    h.fake.release_full_reads();
    run.await.unwrap().unwrap();
    assert_eq!(h.fake.calls().full_reads, 1);
}

#[tokio::test]
async fn reauth_marks_the_account_only_with_its_reason_on_the_collections() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let state = || h.control.account(ACCOUNT).unwrap().unwrap().state;
    let refuse = || {
        h.fake.fail(
            Op::Discover,
            SyncError::ReauthRequired {
                reason: ReauthReason::EndpointMoved,
            },
        );
    };

    // The collections cannot be read when the provider refuses the account.
    let main = h.sqlite(&format!("tenants/tenants/{TENANT}/main.db"));
    let meta: String = main
        .query_row("SELECT meta FROM collections", [], |r| r.get(0))
        .unwrap();
    main.execute("UPDATE collections SET meta = 'damaged'", []).unwrap();
    refuse();
    h.connect();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(state(), AccountState::Active, "the job runs again");

    main.execute("UPDATE collections SET meta = ?1", [meta]).unwrap();

    // The reason cannot be written.
    refuse_reasons(&h);
    refuse();
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(state(), AccountState::Active, "the job runs again");

    main.execute_batch("DROP TRIGGER no_reason").unwrap();
    refuse();
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(state(), AccountState::ReauthRequired);
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!((error.message.as_str(), error.permanent), ("endpoint_moved", true));
}

/// The provider refuses the sign-in, and our store fails to record it.
#[tokio::test]
async fn a_store_error_while_reauth_is_recorded_backs_the_placement_off() {
    let (h, e, rev, log) = delivering().await;
    projected(&h, &log, retitle(e, rev, "renamed")).await;
    let control = h.sqlite("control.db");
    control
        .execute_batch(
            "CREATE TRIGGER no_state BEFORE UPDATE OF state ON accounts
             BEGIN SELECT RAISE(ABORT, 'disk trouble'); END",
        )
        .unwrap();
    let asked = || {
        let c = h.fake.calls();
        c.apply + c.locate
    };
    let refused = async |op| {
        let reason = ReauthReason::EndpointMoved;
        h.fake.fail(op, SyncError::ReauthRequired { reason });
        let before = asked();
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(asked() - before, 1);
    };
    refused(Op::Apply).await;
    // The first retry is the next pass's; then the delay runs out in full.
    refused(Op::Locate).await;
    h.advance(Duration::from_secs(29));
    waits(&h).await;
    control.execute_batch("DROP TRIGGER no_state").unwrap();
    h.advance(Duration::from_secs(1));
    refused(Op::Locate).await;
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    assert_eq!(state, AccountState::ReauthRequired);
}

/// No error can be recorded on a collection until `DROP TRIGGER no_reason`.
fn refuse_reasons(h: &H) -> rusqlite::Connection {
    let main = h.sqlite(&format!("tenants/tenants/{TENANT}/main.db"));
    main.execute_batch(
        "CREATE TRIGGER no_reason BEFORE UPDATE OF err_message ON collections
         BEGIN SELECT RAISE(ABORT, 'disk trouble'); END",
    )
    .unwrap();
    main
}

/// A sync that ends for good with `e` ends only with `message` recorded.
async fn ends_with_its_reason(e: impl Fn() -> SyncError, message: &str) {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    settle(&h).await;
    let main = refuse_reasons(&h);
    // A discovery would queue the sync again, and hide that it was lost.
    h.fake.set_unauthorized(vec![EntityKind::Event]);
    let discovered = h.fake.calls().discover;

    h.fake.fail(Op::Page, e());
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.sync_due("cal1").is_some(), "the job runs again");
    assert_eq!(h.fake.calls().discover, discovered);

    main.execute_batch("DROP TRIGGER no_reason").unwrap();
    h.fake.fail(Op::Page, e());
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!((error.message.as_str(), error.permanent), (message, true));
    assert_eq!(h.sync_due("cal1"), None);
}

#[tokio::test]
async fn a_permanent_error_ends_the_job_only_with_its_reason() {
    ends_with_its_reason(|| SyncError::Permanent("gone for good".into()), "gone for good").await;
}

#[tokio::test]
async fn a_missing_scope_ends_the_job_only_with_its_marker() {
    let kind = EntityKind::Event;
    ends_with_its_reason(|| SyncError::MissingScope { kind }, "missing_scope").await;
}

/// The marker keeps a failed placement back until the permission returns.
#[tokio::test]
async fn a_missing_scope_fails_the_placement_only_with_its_marker() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    let main = refuse_reasons(&h);
    let kind = EntityKind::Event;
    h.fake.fail(Op::Apply, SyncError::MissingScope { kind });
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1);
    assert_ne!(states(&h, m), vec![DeliveryState::Failed]);

    main.execute_batch("DROP TRIGGER no_reason").unwrap();
    h.fake.fail(Op::Apply, SyncError::MissingScope { kind });
    h.fake.fail(Op::Locate, SyncError::MissingScope { kind });
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!(error.message, "missing_scope");
}

/// Runs the due jobs with every sign-in of a discovery refused; returns the
/// account's state and the calls it took.
async fn unauthorized_round(h: &H) -> (AccountState, u32) {
    // The call and the one after a token refresh.
    h.fake.fail(Op::Discover, SyncError::Unauthorized);
    h.fake.fail(Op::Discover, SyncError::Unauthorized);
    let before = h.fake.calls().discover;
    h.engine.run_until_idle().await.unwrap();
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    (state, h.fake.calls().discover - before)
}

/// The retry for a provider hiccup is given once, not once per failed write.
#[tokio::test]
async fn a_failed_mark_does_not_repeat_the_retry_for_a_hiccup() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // A job that works would forget the refusal.
    settle(&h).await;
    let main = refuse_reasons(&h);
    h.connect();
    for _ in 0..2 {
        assert_eq!(unauthorized_round(&h).await, (AccountState::Active, 2));
        h.advance(Duration::from_secs(60));
    }
    main.execute_batch("DROP TRIGGER no_reason").unwrap();
    assert_eq!(unauthorized_round(&h).await, (AccountState::ReauthRequired, 2));
}

/// A refusal of the old sign-in does not count against the new one.
#[tokio::test]
async fn a_reconnect_gets_its_own_retry_for_a_hiccup() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    // A job that works would forget the refusal.
    settle(&h).await;
    h.connect();
    assert_eq!(unauthorized_round(&h).await, (AccountState::Active, 2));
    h.engine.account_writes().reconnected(ACCOUNT);
    h.advance(Duration::from_secs(60));
    assert_eq!(unauthorized_round(&h).await, (AccountState::Active, 2));
    h.advance(Duration::from_secs(60));
    assert_eq!(unauthorized_round(&h).await, (AccountState::ReauthRequired, 2));
}

/// A discovery that signed in just before the refusal finds a new collection
/// while the reasons are written.
#[tokio::test]
async fn a_collection_found_while_the_account_is_marked_has_the_reason() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    settle(&h).await;
    h.fake.add_collection(meta("cal2"));
    let run = || {
        let engine = h.engine.clone();
        tokio::spawn(async move { engine.run_until_idle().await.unwrap() })
    };
    h.fake.hold(Op::Discover);
    h.connect();
    let discovery = run();
    h.fake.reached(Op::Discover, 1).await;

    // The refused sync waits for `main.db` with the reason of `cal1`, then the
    // discovery with `cal2`. Neither shows from outside that it waits: with
    // too short a pause the test still holds, it only tries another order.
    let main = h.sqlite(&format!("tenants/tenants/{TENANT}/main.db"));
    main.execute_batch("BEGIN IMMEDIATE").unwrap();
    let pages = h.fake.calls().pages;
    let reason = ReauthReason::EndpointMoved;
    h.fake.fail(Op::Page, SyncError::ReauthRequired { reason });
    // A sync of `cal2` would clear its reason.
    h.fake.hold(Op::Page);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let sync = run();
    until(|| h.fake.calls().pages > pages).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.fake.release(Op::Discover);
    tokio::time::sleep(Duration::from_millis(200)).await;
    main.execute_batch("COMMIT").unwrap();

    let state = || h.control.account(ACCOUNT).unwrap().unwrap().state;
    until(|| state() == AccountState::ReauthRequired).await;
    sync.await.unwrap();
    h.fake.release(Op::Page);
    discovery.await.unwrap();
    for c in h.store().collections().unwrap() {
        let error = c.status.error.map(|e| e.message);
        assert_eq!(error.as_deref(), Some("endpoint_moved"), "{:?}", c.remote.remote);
    }
    assert_eq!(account_error(&h), Some(("endpoint_moved".into(), true)));
}

/// Two syncs of the account are refused at once. The reasons of both
/// collections are stored together or not at all, and only once.
#[tokio::test]
async fn the_reasons_of_a_refused_account_are_one_write() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.add_collection(meta("cal2"));
    h.connect_and_sync().await;
    settle(&h).await;
    let main = h.sqlite(&format!("tenants/tenants/{TENANT}/main.db"));
    // A page moves the cursor, and may set the error to what it was.
    main.execute_batch(
        "CREATE TABLE reasons (id BLOB);
         CREATE TRIGGER count_reasons AFTER UPDATE OF err_message ON collections
         WHEN new.err_message IS NOT NULL AND new.cursor IS old.cursor
         BEGIN INSERT INTO reasons VALUES (new.id); END;
         CREATE TRIGGER no_second BEFORE INSERT ON reasons
         WHEN EXISTS (SELECT 1 FROM reasons)
         BEGIN SELECT RAISE(ABORT, 'disk trouble'); END;",
    )
    .unwrap();
    let reasons = || -> i64 {
        let count = "SELECT count(*) FROM reasons";
        main.query_row(count, [], |r| r.get(0)).unwrap()
    };
    let state = || h.control.account(ACCOUNT).unwrap().unwrap().state;
    // Two pages of each: the first is held, the second is refused.
    let refuse = async |keys: [&str; 3]| {
        for (key, days) in keys.into_iter().zip(2..) {
            h.put_at(key, days);
            let start = h.clock_now() + SignedDuration::from_hours(24 * days);
            h.put("cal2", key, "v1", &single(key, start), None);
        }
        h.fake.hold(Op::Page);
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        // Each run takes one job at a time.
        let syncs = [h.engine.clone(), h.engine.clone()].map(|engine| {
            tokio::spawn(async move { engine.run_until_idle().await.unwrap() })
        });
        h.fake.reached(Op::Page, 2).await;
        for _ in 0..2 {
            let reason = ReauthReason::EndpointMoved;
            h.fake.fail(Op::Page, SyncError::ReauthRequired { reason });
        }
        let pages = h.fake.calls().pages;
        h.fake.release(Op::Page);
        for sync in syncs {
            sync.await.unwrap();
        }
        assert_eq!(h.fake.calls().pages, pages + 2);
    };

    refuse(["b", "c", "d"]).await;
    assert_eq!((state(), reasons()), (AccountState::Active, 0));
    assert_eq!(shown(&h), None);

    main.execute_batch("DROP TRIGGER no_second").unwrap();
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    main.execute_batch("DELETE FROM reasons").unwrap();
    refuse(["e", "f", "g"]).await;
    assert_eq!((state(), reasons()), (AccountState::ReauthRequired, 2));
    for c in h.store().collections().unwrap() {
        let error = c.status.error.map(|e| e.message);
        assert_eq!(error.as_deref(), Some("endpoint_moved"), "{:?}", c.remote.remote);
    }
}

/// The message on `cal1`, if it has an error.
fn shown(h: &H) -> Option<String> {
    let error = h.collection("cal1").unwrap().status.error;
    error.map(|e| e.message)
}

/// The account's own error: its message and whether it is permanent.
fn account_error(h: &H) -> Option<(String, bool)> {
    let error = h.control.account_error(ACCOUNT).unwrap();
    error.map(|e| (e.message, e.permanent))
}

/// The account gets its mark while a sync of `cal1` still waits for the
/// provider; the sync then ends, with `failure` if there is one.
async fn a_sync_over_the_mark(failure: Option<SyncError>) -> H {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    settle(&h).await;
    let run = || {
        let engine = h.engine.clone();
        tokio::spawn(async move { engine.run_until_idle().await.unwrap() })
    };
    // Two pages: the first is held, the second fails.
    for (key, hour) in [("b", 2), ("c", 3), ("d", 4)] {
        h.put_at(key, hour);
    }
    h.fake.hold(Op::Page);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    let sync = run();
    h.fake.reached(Op::Page, 1).await;

    let reason = ReauthReason::EndpointMoved;
    h.fake.fail(Op::Discover, SyncError::ReauthRequired { reason });
    h.connect();
    let discovery = run();
    let state = || h.control.account(ACCOUNT).unwrap().unwrap().state;
    until(|| state() == AccountState::ReauthRequired).await;
    if let Some(e) = failure {
        h.fake.fail(Op::Page, e);
    }
    h.fake.release(Op::Page);
    sync.await.unwrap();
    discovery.await.unwrap();
    h
}

#[tokio::test]
async fn a_sync_that_ends_after_the_mark_keeps_the_reason() {
    let h = a_sync_over_the_mark(None).await;
    let keys = ["a", "b", "c", "d"];
    assert_eq!(h.live("cal1", &keys), keys, "what it read is stored");
    assert_eq!(shown(&h).as_deref(), Some("endpoint_moved"));
    assert_eq!(account_error(&h), Some(("endpoint_moved".into(), true)));

    // The reads after a new sign-in clear it.
    let mut rec = h.control.account(ACCOUNT).unwrap().unwrap();
    rec.state = AccountState::Active;
    h.engine.account_writes().reconnected(ACCOUNT);
    h.control.upsert_account(&rec).unwrap();
    h.connect();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!((shown(&h), account_error(&h)), (None, None));
}

#[tokio::test]
async fn a_sync_that_fails_after_the_mark_keeps_the_reason() {
    for late in [SyncError::Permanent("gone".into()), SyncError::Transient("down".into())] {
        let h = a_sync_over_the_mark(Some(late)).await;
        assert!(h.live("cal1", &["b", "c", "d"]).len() < 3, "the second page failed");
        assert_eq!(shown(&h).as_deref(), Some("endpoint_moved"));
    }
}

/// A discovery that fails only after a refused sync marked the account.
#[tokio::test]
async fn a_discovery_that_fails_after_the_mark_keeps_the_reason() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    settle(&h).await;
    let run = || {
        let engine = h.engine.clone();
        tokio::spawn(async move { engine.run_until_idle().await.unwrap() })
    };
    h.fake.hold(Op::Discover);
    h.fake.fail(Op::Discover, SyncError::Transient("down".into()));
    h.connect();
    let discovery = run();
    h.fake.reached(Op::Discover, 1).await;

    let reason = ReauthReason::EndpointMoved;
    h.fake.fail(Op::Page, SyncError::ReauthRequired { reason });
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    run().await.unwrap();
    let state = || h.control.account(ACCOUNT).unwrap().unwrap().state;
    let moved = Some(("endpoint_moved".into(), true));
    assert_eq!((state(), account_error(&h)), (AccountState::ReauthRequired, moved.clone()));

    h.fake.release(Op::Discover);
    discovery.await.unwrap();
    assert_eq!((state(), account_error(&h)), (AccountState::ReauthRequired, moved));
}

/// No collection shows how a discovery ended: the account does.
#[tokio::test]
async fn an_account_shows_the_permanent_error_of_its_discovery_until_one_works() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    assert_eq!(account_error(&h), None);

    h.fake.fail(Op::Discover, SyncError::Permanent("no such home".into()));
    h.connect();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(account_error(&h), Some(("no such home".into(), true)));
    let state = h.control.account(ACCOUNT).unwrap().unwrap().state;
    assert_eq!(state, AccountState::Active);

    // The regular discovery still comes.
    let discovered = h.fake.calls().discover;
    h.advance(h.config.rediscover_every);
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().discover, discovered + 1);
    assert_eq!(account_error(&h), None);
}
