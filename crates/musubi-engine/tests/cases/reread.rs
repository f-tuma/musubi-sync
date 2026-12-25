// Full reads on request (`Engine::reread`): each costs at most one full
// read, waits for the retry of a failed sync and is no missing cursor.

/// Past `Config::reread_every` (60 s) since the last full read.
const LATER: Duration = Duration::from_secs(61);

#[tokio::test]
async fn a_reread_asked_many_times_reads_whole_once() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    let before = h.fake.calls().full_reads;

    // Within the interval the last full read answers it.
    h.engine.reread(TENANT, &[col]).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before);

    // The delta after the full read runs: no job of the collection is due.
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    for _ in 0..3 {
        h.engine.reread(TENANT, &[col]).await.unwrap();
    }
    assert!(h.collection("cal1").unwrap().cursor.is_none());
    // Due at once, not at the next poll.
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before + 1);
    h.engine.reread(TENANT, &[col]).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before + 1);
    assert!(h.collection("cal1").unwrap().cursor.is_some());
}

#[tokio::test]
async fn full_reads_on_request_are_no_missing_cursor() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    let before = h.fake.calls();
    // Each time before the delta that follows a full read: three full
    // reads in a row.
    for _ in 0..2 {
        h.advance(LATER);
        h.engine.reread(TENANT, &[col]).await.unwrap();
        h.engine.run_until_idle().await.unwrap();
    }
    let calls = h.fake.calls();
    assert_eq!(
        (calls.full_reads, calls.deltas),
        (before.full_reads + 2, before.deltas)
    );
    let c = h.collection("cal1").unwrap();
    assert_eq!(c.status.error, None);
    // The next sync is the delta, not a full read put off.
    h.advance(Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().deltas, before.deltas + 1);
}

#[tokio::test]
async fn a_reread_waits_for_the_retry_of_a_failed_read() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    h.advance(LATER);
    for _ in 0..10 {
        h.fake.fail(Op::Page, SyncError::Transient("down".into()));
    }
    let before = h.fake.calls().pages;
    h.engine.reread(TENANT, &[col]).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    let failed = h.fake.calls().pages;
    assert!(failed > before, "the read was tried");
    for _ in 0..5 {
        h.engine.reread(TENANT, &[col]).await.unwrap();
        h.engine.run_until_idle().await.unwrap();
    }
    assert_eq!(h.fake.calls().pages, failed, "no request before the retry");
}

#[tokio::test]
async fn a_reread_during_the_first_page_of_a_full_read_joins_it() {
    let h = H::new();
    h.put_at("a", 1);
    h.fake.hold_full_reads();
    h.connect();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    until(|| h.fake.calls().full_reads == 1).await;
    assert!(h.collection("cal1").unwrap().active_read.is_none());

    let (engine, col) = (h.engine.clone(), h.col("cal1"));
    let asked = tokio::spawn(async move { engine.reread(TENANT, &[col]).await });
    idle_for(Duration::from_millis(50)).await;
    h.fake.release_full_reads();
    run.await.unwrap().unwrap();
    asked.await.unwrap().unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, 1);
    assert!(h.collection("cal1").unwrap().cursor.is_some());
}
