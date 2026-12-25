// Full reads on request (`Engine::reread`): none is lost, requests in a row
// cost at most one full read per window, each waits for the retry of a
// failed sync and is no missing cursor.

/// Past `Config::reread_every` (60 s) since the last full read.
const LATER: Duration = Duration::from_secs(61);

#[tokio::test]
async fn a_reread_asked_many_times_reads_whole_once_per_window() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    let before = h.fake.calls().full_reads;

    // Within the window after the last full read: one read, when it ends.
    for _ in 0..3 {
        h.engine.reread(TENANT, &[col]).await.unwrap();
    }
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before);
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before + 1);

    // Past the window: due at once, not at the next poll, and one read for
    // the requests that came before it began.
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    for _ in 0..3 {
        h.engine.reread(TENANT, &[col]).await.unwrap();
    }
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, before + 2);
    assert!(h.collection("cal1").unwrap().cursor.is_some());
}

/// A change no delta lists, `days` from now, at `key` of `cal1`.
fn put_unlisted(h: &H, key: &str, days: i64) {
    let start = h.clock_now() + SignedDuration::from_hours(24 * days);
    let object = event_object(key, "v1", &single(key, start), None);
    let obj = FakeObject {
        span: canonical_span(&object.raw),
        object,
    };
    h.fake.put_unlogged(&cal("cal1"), obj);
}

fn listed_item(h: &H, key: &str) -> bool {
    let found = h.store().items_by_remote(h.col("cal1"), &[RemoteKey(key.into())]);
    !found.unwrap().is_empty()
}

#[tokio::test]
async fn a_reread_within_the_window_finds_what_deltas_miss() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    h.advance(Duration::from_secs(30));
    put_unlisted(&h, "late", 2);
    h.engine.reread(TENANT, &[col]).await.unwrap();
    for _ in 0..60 {
        h.advance(Duration::from_secs(60));
        h.engine.run_until_idle().await.unwrap();
    }
    assert!(listed_item(&h, "late"), "the change deltas miss was never read");
}

#[tokio::test]
async fn a_reread_during_a_full_read_reads_once_more_after_it() {
    let h = H::new();
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let col = h.col("cal1");
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    let before = h.fake.calls().full_reads;

    // A full read whose page is answered and held: what changes now is not in it.
    h.fake.hold(Op::Page);
    h.engine.reread(TENANT, &[col]).await.unwrap();
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    h.fake.reached(Op::Page, 1).await;
    assert_eq!(h.fake.calls().full_reads, before + 1);
    put_unlisted(&h, "late", 2);
    let engine = h.engine.clone();
    let asked = tokio::spawn(async move { engine.reread(TENANT, &[col]).await });
    idle_for(Duration::from_millis(50)).await;
    h.fake.release(Op::Page);
    run.await.unwrap().unwrap();
    asked.await.unwrap().unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert!(!listed_item(&h, "late"));

    for _ in 0..60 {
        h.advance(Duration::from_secs(60));
        h.engine.run_until_idle().await.unwrap();
    }
    assert!(listed_item(&h, "late"), "the change the running read had passed was never read");
    assert_eq!(h.fake.calls().full_reads, before + 2);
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
async fn a_reread_during_the_first_page_of_a_full_read_reads_once_more() {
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
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().full_reads, 2);
    assert!(h.collection("cal1").unwrap().cursor.is_some());
}

#[tokio::test]
async fn a_reread_while_a_cut_off_full_read_waits_reads_once_more_after_it() {
    let h = H::new();
    for (i, k) in ["b", "c", "d", "e", "f"].iter().enumerate() {
        h.put_at(k, 1 + i as i64);
    }
    h.connect_and_sync().await;
    let col = h.col("cal1");
    h.advance(LATER);
    h.engine.run_until_idle().await.unwrap();
    let before = h.fake.calls().full_reads;

    // A full read cut off after two pages waits for its retry.
    h.fake
        .fail_after(Op::Page, 2, SyncError::Transient("cut off".into()));
    h.engine.reread(TENANT, &[col]).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert!(h.collection("cal1").unwrap().active_read.is_some());
    assert_eq!(h.fake.calls().full_reads, before + 1);

    // A change the cut-off read has passed, and a request meanwhile.
    put_unlisted(&h, "a", 2);
    h.engine.reread(TENANT, &[col]).await.unwrap();
    for _ in 0..60 {
        h.advance(Duration::from_secs(60));
        h.engine.run_until_idle().await.unwrap();
        if h.collection("cal1").unwrap().active_read.is_none() {
            break;
        }
    }
    assert!(!listed_item(&h, "a"), "the cut-off read had passed it");
    for _ in 0..60 {
        h.advance(Duration::from_secs(60));
        h.engine.run_until_idle().await.unwrap();
    }
    assert!(listed_item(&h, "a"), "the change the cut-off read had passed was never read");
    assert_eq!(h.fake.calls().full_reads, before + 2);
}
