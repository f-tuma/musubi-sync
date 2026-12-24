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
    h.engine.connect(ACCOUNT).await.unwrap();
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
    h.engine.connect(ACCOUNT).await.unwrap();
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
    h.engine.connect(ACCOUNT).await.unwrap();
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
    h.engine.connect(ACCOUNT).await.unwrap();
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
    h.engine.connect(ACCOUNT).await.unwrap();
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
    h.engine.connect(ACCOUNT).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(state(), AccountState::Active, "the job runs again");

    main.execute("UPDATE collections SET meta = ?1", [meta]).unwrap();

    // The reason cannot be written.
    main.execute_batch(
        "CREATE TRIGGER no_reason BEFORE UPDATE OF err_message ON collections
         BEGIN SELECT RAISE(ABORT, 'disk trouble'); END",
    )
    .unwrap();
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
