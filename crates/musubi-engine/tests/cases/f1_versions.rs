// What a page shows against the versions we saw and made of an item: a
// listing never overrules a direct answer (`musubi_engine::asof`).

use musubi_model::store::Versions;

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

/// [`delivering`] with a poll every `minutes`, for syncs well within the lag a
/// listing may have.
async fn delivering_polled(minutes: u64, page_size: Option<u32>) -> (H, EntityId, Log) {
    let h = H::with(|c| {
        c.poll_every_push = Duration::from_secs(minutes * 60);
        c.page_size = page_size.map(|n| n.try_into().unwrap());
    });
    h.put_at("a", 1);
    h.connect_and_sync().await;
    let (e, log) = (h.entity_of("cal1", "a"), Log::default());
    h.engine.record_log(records(&log, &h));
    (h, e, log)
}

/// What is stored of the versions of `a`.
fn marks(h: &H) -> Option<Versions> {
    let key = RemoteKey("a".into());
    h.store().items_by_remote(h.col("cal1"), &[key]).unwrap()[0].versions.clone()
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
    let (h, e, log) = delivering_polled(4, None).await;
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

/// Within the hour a listing may lag, a foreign change over our confirmed
/// write is read directly; after it the next changes cost no direct read,
/// however many, and what our write replaced is still known.
#[tokio::test]
async fn foreign_changes_after_the_longest_lag_cost_no_direct_read() {
    let (h, e, log) = delivering_polled(4, None).await;
    edited(&h, &log, e, "ours").await;
    sync(&h).await;
    assert!(marks(&h).is_some_and(|v| v.confirmed));
    assert_eq!(h.fake.calls().fetch, 0, "the listing confirmed it");
    change_remote(&h, "a", "f1", |d| d["title"] = json!("theirs"));
    sync(&h).await;
    assert_eq!((title(&stored(&h, e)).as_ref(), h.fake.calls().fetch), ("theirs", 1));
    let mut past = marks(&h).unwrap().past;
    past.push(h.item("cal1", "a").validator);

    h.advance(Duration::from_secs(60 * 60));
    for n in 2..Versions::PAST + 4 {
        let v = format!("f{n}");
        change_remote(&h, "a", &v, |d| d["title"] = json!(v));
        sync(&h).await;
        assert_eq!((title(&stored(&h, e)).as_ref(), h.fake.calls().fetch), (v.as_str(), 1));
    }
    let v = marks(&h).unwrap();
    assert_eq!((v.past, v.dropped), (past, false));
}

/// Hours after a listing confirmed our write, one goes back to an earlier
/// state: `edits` of ours ago, over `foreign` changes a late listing gave.
async fn relapsed(edits: usize, foreign: usize) {
    let case = format!("{edits} edits, {foreign} foreign");
    let (h, e, log) = delivering_polled(4, None).await;
    for n in 0..=edits {
        edited(&h, &log, e, &format!("ours {n}")).await;
    }
    sync(&h).await;
    h.advance(Duration::from_secs(2 * 60 * 60));
    sync(&h).await;
    for n in 0..foreign {
        change_remote(&h, "a", &format!("f{n}"), |d| d["title"] = json!(format!("theirs {n}")));
        sync(&h).await;
    }
    let v = marks(&h).unwrap();
    assert!(v.confirmed, "{case}");
    assert_eq!(v.dropped, edits >= Versions::PAST, "{case}");
    let (now, fetched) = (h.item("cal1", "a").validator, h.fake.calls().fetch);
    h.fake.relapse(&cal("cal1"), &RemoteKey("a".into()), edits + foreign);
    sync(&h).await;
    assert_eq!(h.item("cal1", "a").validator, now, "{case}: moved back");
    assert_eq!(h.fake.calls().fetch, fetched + 1, "{case}");
    let d = projected(&h, &log, removal(e, stored(&h, e).rev)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert!(gone(&h, "a"), "{case}");
    assert_eq!(states(&h, d), vec![DeliveryState::Synced], "{case}");
    assert_eq!(conflicts(&h, e), 0, "{case}");
}

#[tokio::test]
async fn a_listing_that_goes_back_after_hours_does_not_move_the_state_back() {
    relapsed(1, 0).await;
}

/// Our last version is among the replaced ones once a late listing showed a
/// foreign one.
#[tokio::test]
async fn a_listing_that_goes_back_to_our_replaced_write_is_read_directly() {
    relapsed(0, 1).await;
    relapsed(0, 2).await;
}

/// More versions were replaced than are kept: the oldest is not known any
/// more, and the listing that shows it is read directly all the same.
#[tokio::test]
async fn a_version_dropped_at_the_bound_does_not_come_back() {
    relapsed(Versions::PAST + 1, 0).await;
}

/// A sync records our write before its answer, or before `locate` finds it:
/// what the write replaced is known all the same, also where only listings
/// gave that.
#[tokio::test]
async fn what_a_write_seen_before_its_answer_replaced_is_known() {
    for lost in [false, true] {
        let (h, e, log) = delivering_polled(4, None).await;
        projected(&h, &log, retitle(e, stored(&h, e).rev, "ours")).await;
        if lost {
            sent_and_unresolved(&h).await;
            h.fake.unscript();
            sync(&h).await;
            h.engine.deliver(TENANT).await.unwrap();
        } else {
            h.fake.lose_apply_reply();
            h.fake.hold(Op::Locate);
            let engine = h.engine.clone();
            let run = tokio::spawn(async move { engine.deliver(TENANT).await });
            h.fake.reached(Op::Locate, 1).await;
            sync(&h).await;
            h.fake.release(Op::Locate);
            run.await.unwrap().unwrap();
        }
        let now = h.item("cal1", "a").validator;
        assert_eq!(remote(&h, "a")["title"], "ours");
        h.advance(Duration::from_secs(2 * 60 * 60));
        h.fake.relapse(&cal("cal1"), &RemoteKey("a".into()), 1);
        sync(&h).await;
        assert_eq!(h.item("cal1", "a").validator, now, "lost {lost}: moved back");
    }
}

/// A write nothing has confirmed holds against a listing however late.
#[tokio::test]
async fn an_unconfirmed_write_holds_against_a_late_listing() {
    let (h, e, log) = delivering_polled(4, None).await;
    edited(&h, &log, e, "first").await;
    sync(&h).await;
    h.fake.lag(&cal("cal1"), true);
    edited(&h, &log, e, "second").await;
    h.advance(Duration::from_secs(2 * 60 * 60));
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "second");
    assert!(marks(&h).is_some_and(|v| !v.confirmed));
}

/// A delta that stopped between its pages goes on hours later, after a
/// restart, and shows what it had then: the versions still hold against it.
#[tokio::test]
async fn a_delta_resumed_after_hours_does_not_move_the_state_back() {
    let (mut h, e, log) = delivering_polled(4, Some(1)).await;
    edited(&h, &log, e, "first").await;
    sync(&h).await;
    // Listed before `a`, on a page of its own.
    h.put_at("0", 2);
    h.fake.lag(&cal("cal1"), false);
    edited(&h, &log, e, "second").await;
    h.fake.hold(Op::Page);
    // Due by now: the direct read that confirms our write.
    h.advance(Duration::from_secs(11 * 60));
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.run_until_idle().await });
    h.fake.reached(Op::Page, 1).await;
    h.fake.fail(Op::Page, SyncError::Transient("down".into()));
    page_arrives(&h, run).await;
    assert!(!h.live("cal1", &["0"]).is_empty(), "the first page is in");
    assert!(marks(&h).is_some_and(|v| v.confirmed));

    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    h.advance(Duration::from_secs(2 * 60 * 60));
    let fetched = h.fake.calls().fetch;
    sync(&h).await;
    assert_eq!(h.fake.calls().fetch, fetched + 1, "the second page showed `first`");
    assert_eq!(title(&stored(&h, e)), "second");
}

/// Someone deletes the event we just created: the provider lists as deleted
/// only what it had, so this is no answer from before our create.
#[tokio::test]
async fn a_foreign_delete_of_our_new_event_is_seen_by_the_next_sync() {
    let (h, _, log) = delivering_polled(4, None).await;
    let id = EntityId::from_u128(0x7001);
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
    let m = projected(&h, &log, create).await;
    h.engine.deliver(TENANT).await.unwrap();
    let key = h.store().deliveries_of(m).unwrap()[0].remote_key.clone().unwrap();
    assert!(!gone(&h, &key.0));
    h.fake.delete(&cal("cal1"), &key);
    sync(&h).await;
    assert!(stored(&h, id).tombstone);
}

/// A sync recorded a foreign state while our write was under way. Which of
/// the two is newer is asked at once, not when a confirmation is overdue.
#[tokio::test]
async fn a_state_recorded_beside_our_write_is_read_directly_at_once() {
    let (h, e, log) = delivering_polled(4, None).await;
    projected(&h, &log, retitle(e, stored(&h, e).rev, "ours")).await;
    h.fake.lose_apply_reply();
    h.fake.hold(Op::Locate);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    h.fake.reached(Op::Locate, 1).await;
    change_remote(&h, "a", "v7", |d| d["description"] = json!("theirs"));
    sync(&h).await;
    h.fake.release(Op::Locate);
    run.await.unwrap().unwrap();
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.item("cal1", "a").validator.0, "v7");
}

/// A stale listing is no direct read: it does not put off the one that is
/// due, nor count as one that showed the replaced version.
#[tokio::test]
async fn a_stale_listing_does_not_stand_for_a_due_direct_read() {
    for lags in [false, true] {
        let (h, e, log) = delivering_polled(4, None).await;
        edited(&h, &log, e, "first").await;
        let page = page_listed_now(&h).await;
        if lags {
            h.fake.lag(&cal("cal1"), true);
        }
        edited(&h, &log, e, "second").await;
        h.advance(Duration::from_secs(11 * 60));
        let fetched = h.fake.calls().fetch;
        page_arrives(&h, page).await;
        assert_eq!(h.fake.calls().fetch, fetched + 1, "lags {lags}");
        let v = marks(&h).unwrap();
        assert_eq!((v.confirmed, v.checks), (!lags, u32::from(lags)));
    }
}
