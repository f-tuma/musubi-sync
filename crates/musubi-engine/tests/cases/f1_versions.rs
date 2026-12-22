// What a page shows against the versions we saw and made of an item: a
// listing never overrules a direct answer (`musubi_engine::asof`).

/// The listing and the direct read behind it lag: they show the state our
/// write replaced.
#[tokio::test]
async fn a_lagging_listing_does_not_move_the_state_back() {
    let (h, e, _, log) = delivering().await;
    let key = RemoteKey("a".into());
    edited(&h, &log, e, "first").await;
    let first = h.fake.object(&cal("cal1"), &key).unwrap();
    edited(&h, &log, e, "second").await;
    let second = h.fake.object(&cal("cal1"), &key).unwrap();
    let doc = |o: &musubi_model::RemoteObject| ev(serde_json::from_slice(&o.raw.body).unwrap());
    h.put("cal1", "a", &first.validator.0, &doc(&first), None);
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "second");
    h.put("cal1", "a", &second.validator.0, &doc(&second), None);
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert!(gone(&h, "a"));
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    assert_eq!(conflicts(&h, e), 0);
}

/// Our write is undone at the provider and a sync records that before the
/// write's answer is: the undo is an edit over ours, and wins.
#[tokio::test]
async fn an_undo_recorded_before_our_answer_wins() {
    let (h, e, rev, log) = delivering().await;
    let before = remote(&h, "a")["title"].clone();
    projected(&h, &log, retitle(e, rev, "ours")).await;
    h.fake.lose_apply_reply();
    h.fake.hold(Op::Locate);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    h.fake.reached(Op::Locate, 1).await;
    change_remote(&h, "a", "v7", |d| d["title"] = before.clone());
    sync(&h).await;
    h.fake.release(Op::Locate);
    run.await.unwrap().unwrap();
    for _ in 0..2 {
        sync(&h).await;
        h.engine.deliver(TENANT).await.unwrap();
    }
    assert_eq!(Some(title(&stored(&h, e)).as_ref()), remote(&h, "a")["title"].as_str());
}

/// Our write whose answer was lost comes back in the sync of a sign-in,
/// before `locate` ran: it confirms our write and the newer edit goes out.
#[tokio::test]
async fn our_unanswered_write_read_by_a_sync_does_not_beat_the_next_edit() {
    let (h, e, rev, log) = delivering().await;
    let first = projected(&h, &log, retitle(e, rev, "renamed")).await;
    sent_and_unresolved(&h).await;
    h.control
        .set_account_state(ACCOUNT, musubi_model::control::AccountState::ReauthRequired)
        .unwrap();
    let next = projected(&h, &log, retitle(e, stored(&h, e).rev, "again")).await;
    h.engine.deliver(TENANT).await.unwrap();
    sign_in_again(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(remote(&h, "a")["title"], "again");
    assert_eq!(title(&stored(&h, e)), "again");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, next), vec![DeliveryState::Synced]);
    assert_eq!(conflicts(&h, e), 0);
}

/// Puts back what the provider had `n` changes ago, validator included.
fn put_back(h: &H, n: usize) {
    let past = h.fake.history(&cal("cal1"), &RemoteKey("a".into()));
    let o = past[past.len() - 1 - n].clone().unwrap();
    let doc = ev(serde_json::from_slice(&o.raw.body).unwrap());
    h.put("cal1", "a", &o.validator.0, &doc, None);
}

/// Syncs and delivers for longer than the direct reads of an item take.
async fn settled(h: &H) {
    for _ in 0..8 {
        sync(h).await;
        h.engine.deliver(TENANT).await.unwrap();
    }
}

/// A delta that goes on after a restart lists the state from before our
/// write, and the direct read lags too: what our write replaced is stored with the item.
#[tokio::test]
async fn a_restart_keeps_what_our_write_replaced() {
    let (mut h, e, _, log) = delivering().await;
    edited(&h, &log, e, "first").await;
    h.fake.lag(&cal("cal1"), true);
    edited(&h, &log, e, "second").await;
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    let before = h.fake.calls().fetch;
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "second");
    h.fake.catch_up(&cal("cal1"));
    settled(&h).await;
    assert_eq!(title(&stored(&h, e)), "second");
    let fetched = h.fake.calls().fetch - before;
    assert!((1..=3).contains(&fetched), "{fetched} direct reads");
    assert_eq!(conflicts(&h, e), 0);
}

/// The same of a full read, started over after the cursor expired, whose
/// page was listed before our write.
#[tokio::test]
async fn a_full_read_listed_before_our_write_is_stale() {
    let (h, e, _, log) = delivering().await;
    edited(&h, &log, e, "first").await;
    h.fake.expire_cursors();
    h.fake.lag(&cal("cal1"), false);
    edited(&h, &log, e, "second").await;
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "second");
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    h.fake.expire_cursors();
    sync(&h).await;
    assert!(stored(&h, e).tombstone, "the replica still lists it");
    h.fake.catch_up(&cal("cal1"));
    settled(&h).await;
    assert!(gone(&h, "a") && stored(&h, e).tombstone);
}

/// Someone puts the replaced state back, validator included, before anything
/// confirmed our write: held as stale at first, and found by the direct
/// reads, which then end.
#[tokio::test]
async fn an_undo_that_looks_stale_is_found() {
    let (h, e, _, log) = delivering().await;
    edited(&h, &log, e, "ours").await;
    put_back(&h, 1);
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "ours", "it may be stale");
    settled(&h).await;
    assert_eq!(Some(title(&stored(&h, e)).as_ref()), remote(&h, "a")["title"].as_str());
    let fetched = h.fake.calls().fetch;
    assert!(fetched <= 6, "{fetched} direct reads");
    settled(&h).await;
    assert_eq!(h.fake.calls().fetch, fetched, "no more of them");
}

/// The same undo, met by our next edit: refused over the version we store,
/// the edit waits for the direct reads and goes out.
#[tokio::test]
async fn an_edit_over_an_undo_that_looks_stale_is_not_lost() {
    let (h, e, _, log) = delivering().await;
    edited(&h, &log, e, "ours").await;
    put_back(&h, 1);
    let m = projected(&h, &log, retitle(e, stored(&h, e).rev, "next")).await;
    settled(&h).await;
    match states(&h, m)[..] {
        [DeliveryState::Synced] => assert_eq!(remote(&h, "a")["title"], "next"),
        [DeliveryState::Conflict] => assert!(conflicts(&h, e) > 0, "lost without a record"),
        ref s => panic!("{s:?}"),
    }
    assert_eq!(Some(title(&stored(&h, e)).as_ref()), remote(&h, "a")["title"].as_str());
}

/// Our delete whose answer was lost is seen by a sync before `locate` runs.
#[tokio::test]
async fn an_unanswered_delete_seen_by_a_sync_is_synced() {
    let (h, e, rev, log) = delivering().await;
    let d = projected(&h, &log, removal(e, rev)).await;
    sent_and_unresolved(&h).await;
    assert!(gone(&h, "a"), "it went through");
    settled(&h).await;
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);
    assert!(stored(&h, e).tombstone);
}

/// A foreign text our unanswered write carried along is taken back: that is
/// no edit of ours to keep.
#[tokio::test]
async fn a_foreign_text_undone_beside_an_unanswered_write_stays_undone() {
    let (h, e, _, log) = delivering().await;
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    sync(&h).await;
    projected(&h, &log, retitle(e, stored(&h, e).rev, "ours")).await;
    sent_and_unresolved(&h).await;
    change_remote(&h, "a", "v7", |d| {
        d.as_object_mut().unwrap().remove("description");
    });
    settled(&h).await;
    let doc = remote(&h, "a");
    assert_eq!((doc["title"].as_str(), doc.get("description")), (Some("ours"), None));
    let ours: serde_json::Value =
        serde_json::from_str(stored(&h, e).canonical.as_ref().unwrap().get()).unwrap();
    assert_eq!((ours["title"].as_str(), ours.get("description")), (Some("ours"), None));
}
