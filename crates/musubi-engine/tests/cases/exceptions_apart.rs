// An occurrence of a series that someone changed at the provider while our
// write of it was on its way, and a write refused after a part of it. Uses
// `handing` of `hand_over.rs`: the first occurrence of `a` is the object `a_x`.

use musubi_engine::Restoring;
use musubi_model::store::{CanonicalJson, ConflictRow};

/// As [`handing`], with the series delivered first: the projected update
/// changes nothing but the occurrence.
async fn handing_one() -> (H, Log, Pos, EntityId, serde_json::Value) {
    let (mut h, e, rev, log) = delivering().await;
    h.engine = h.engine_codecs(h.vault.clone(), handing_codecs());
    h.engine.record_log(records(&log, &h));
    // Whole seconds, unlike the clock's: only such a series can be expanded.
    let rules = json!({
        "start": "2030-01-07T09:00:00",
        "recurrenceRules": ["FREQ=DAILY;COUNT=3"],
    });
    projected(&h, &log, daily(e, rev, rules)).await;
    h.engine.deliver(TENANT).await.unwrap();
    let mut x = remote(&h, "a");
    let rid = x["start"].as_str().unwrap().to_owned();
    let title = json!({ "recurrenceOverrides": { &rid: { "title": "A" } } });
    let m = projected(&h, &log, daily(e, stored(&h, e).rev, title)).await;
    x.as_object_mut().unwrap().remove("recurrenceRules");
    x["recurrenceId"] = json!(rid);
    x["title"] = json!("A");
    (h, log, m, e, x)
}

/// `x` titled `title`.
fn theirs_of(x: &serde_json::Value, title: &str) -> serde_json::Value {
    let mut x = x.clone();
    x["title"] = json!(title);
    x
}

/// The one conflict of `e`: our title of the occurrence against theirs.
fn lost_occurrence(h: &H, e: EntityId) -> ConflictRow {
    let mut rows = h.store().conflicts(e).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (_, row) = rows.remove(0);
    assert!(row.field.starts_with("recurrenceOverrides/"), "{}", row.field);
    let title = |v: &Option<CanonicalJson>| {
        let v: serde_json::Value = serde_json::from_str(v.as_ref().unwrap().get()).unwrap();
        v["title"].clone()
    };
    assert_eq!((title(&row.ours), title(&row.theirs)), (json!("A"), json!("Z")));
    row
}

/// The title of `a_x` as we store it.
fn stored_title(h: &H) -> serde_json::Value {
    let x = h.item("cal1", "a_x").entity;
    let doc: serde_json::Value =
        serde_json::from_str(stored(h, x).canonical.unwrap().get()).unwrap();
    doc["title"].clone()
}

/// Delivers while a sync lists `a_x` as someone else made it, between the
/// write and its answer.
async fn edited_during_the_write(h: &H, x: &serde_json::Value) {
    h.fake.hold(Op::Apply);
    let engine = h.engine.clone();
    let mut run = tokio::spawn(async move { engine.deliver(TENANT).await });
    tokio::select! {
        () = h.fake.reached(Op::Apply, 1) => {}
        r = &mut run => panic!("not sent: {r:?}"),
    }
    h.put("cal1", "a_x", "z1", &ev(theirs_of(x, "Z")), Some("a"));
    listed(h).await;
    assert_eq!(stored_title(h), "Z");
    h.fake.release(Op::Apply);
    run.await.unwrap().unwrap();
}

/// Theirs of the occurrence stands, ours is a conflict, and the edit that
/// changed nothing else is not reported delivered, though its write applied.
#[tokio::test]
async fn an_occurrence_edited_during_its_write_is_a_conflict() {
    let (h, _log, m, e, x) = handing_one().await;
    edited_during_the_write(&h, &x).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert_eq!(lost_occurrence(&h, e).mutations, [m]);
    assert_eq!((handed_state(&h, e), stored_title(&h)), ((true, None), json!("Z")));
}

/// An edit that also changed the series delivers that part.
#[tokio::test]
async fn an_edit_delivers_the_rest_without_the_occurrence_it_lost() {
    let (h, _log, m, e, x) = handing().await;
    edited_during_the_write(&h, &x).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(lost_occurrence(&h, e).mutations, []);
    assert_eq!((handed_state(&h, e), stored_title(&h)), ((true, None), json!("Z")));
}

/// The provider names the occurrence that stands in the way: it is taken
/// over, and the rest goes out without it.
#[tokio::test]
async fn a_write_that_meets_an_edited_occurrence_goes_on_without_it() {
    let (h, _log, m, e, x) = handing().await;
    h.put("cal1", "a_x", "z1", &ev(theirs_of(&x, "Z")), Some("a"));
    let now = h.fake.object(&cal("cal1"), &RemoteKey("a_x".into()));
    h.fake.script_apply(ApplyOutcome::conflict(now));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 2);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(lost_occurrence(&h, e).mutations, []);
    assert_eq!(handed_state(&h, e), (true, None));
    let sent = remote(&h, "a");
    assert!(sent["recurrenceRules"].is_array() && sent.get("recurrenceOverrides").is_none());
    assert_eq!(remote(&h, "a_x")["title"], "Z");
}

/// The same with nothing else to write: a conflict, nothing sent again.
#[tokio::test]
async fn a_write_of_an_edited_occurrence_alone_is_a_conflict() {
    let (h, _log, m, e, x) = handing_one().await;
    h.put("cal1", "a_x", "z1", &ev(theirs_of(&x, "Z")), Some("a"));
    let now = h.fake.object(&cal("cal1"), &RemoteKey("a_x".into()));
    let before = h.fake.calls().apply;
    h.fake.script_apply(ApplyOutcome::conflict(now));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, before + 1);
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert_eq!(lost_occurrence(&h, e).mutations, [m]);
    assert_eq!(handed_state(&h, e), (true, None));
}

/// A write that took the occurrence and was then refused: what the provider
/// holds is delivered, only the rest failed.
#[tokio::test]
async fn a_refusal_fails_only_what_the_provider_does_not_hold() {
    let (h, log, first, e, x) = handing_one().await;
    let title = daily(e, stored(&h, e).rev, json!({ "title": "Refused" }));
    let second = projected(&h, &log, title).await;
    h.put("cal1", "a_x", "x1", &ev(x), Some("a"));
    let refused = || ApplyOutcome::rejected(Rejection::Other("no".into()));
    h.fake.script_apply(refused());
    h.fake.script_apply(refused());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, second), vec![DeliveryState::Failed]);
    assert_eq!((handed_state(&h, e), stored_title(&h)), ((true, None), json!("A")));
    assert_eq!(h.store().conflicts(e).unwrap().len(), 0);
}

/// The occurrence is edited again after a write whose answer was lost and
/// that made it an object: that object is ours, no edit of someone else, and
/// is taken over before the next write.
#[tokio::test]
async fn an_occurrence_edited_again_after_a_lost_answer_is_taken_over_first() {
    let (h, log, first, e, x) = handing_one().await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    h.fake.fail(Op::Locate, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, first), vec![DeliveryState::Sent]);
    let sent = h.fake.calls().apply;
    h.put("cal1", "a_x", "x1", &ev(x.clone()), Some("a"));
    let rid = x["recurrenceId"].as_str().unwrap();
    let again = json!({ format!("recurrenceOverrides/{rid}/title"): "B" });
    let second = projected(&h, &log, daily(e, stored(&h, e).rev, again)).await;
    h.advance(Duration::from_secs(600));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(handed_state(&h, e), (true, None), "in one place only");
    assert_eq!(stored_title(&h), "A");
    assert_eq!(states(&h, first), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, second), vec![DeliveryState::Conflict]);
    assert_eq!(h.fake.calls().apply, sent, "nothing is left to send");
}

/// How long a restore of `row` is told to wait.
async fn told(h: &H, row: &ConflictRow) -> Duration {
    match h.engine.restoring(TENANT, row).await.unwrap() {
        Restoring::Later(wait) => wait,
        done => panic!("not to wait for: {done:?}"),
    }
}

/// The check of an occurrence deleted here cannot run while the provider has
/// asked to wait, so a restore is not told to come back at once.
#[tokio::test]
async fn a_restore_waits_as_long_as_the_provider_asked() {
    let (h, log, _m, e, x) = handing_one().await;
    edited_during_the_write(&h, &x).await;
    let row = lost_occurrence(&h, e);
    let own = h.item("cal1", "a_x").entity;
    let mut delete = daily(own, stored(&h, own).rev, json!({}));
    delete.op = MutationOp::Delete;
    let d = projected(&h, &log, delete).await;
    let limited = SyncError::RateLimited { retry_after: Some(Duration::from_secs(1200)) };
    h.fake.fail(Op::Fetch, limited);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, d), vec![DeliveryState::Synced]);

    assert_eq!(told(&h, &row).await, Duration::from_secs(60));
    // The check is due since a minute, the provider asked for 9 more.
    h.advance(Duration::from_secs(660));
    assert_eq!(told(&h, &row).await, Duration::from_secs(60));
    h.advance(Duration::from_secs(510));
    assert_eq!(told(&h, &row).await, Duration::from_secs(30));
    h.advance(Duration::from_secs(30));
    assert_eq!(told(&h, &row).await, Duration::from_secs(1));
}
