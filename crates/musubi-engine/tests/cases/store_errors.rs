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
    refuse();
    h.advance(Duration::from_secs(60));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(state(), AccountState::ReauthRequired);
    let error = h.collection("cal1").unwrap().status.error.unwrap();
    assert_eq!((error.message.as_str(), error.permanent), ("endpoint_moved", true));
}
