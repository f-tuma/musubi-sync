// Pruning by `JobKind::Maintain`. The store stamps journal entries and
// tombstones with the wall clock, the engine cuts by the test's clock: the
// tests move that clock past `Config::retention`.

use musubi_model::store::{PageWrite, PruneStep};

/// The queued Maintain jobs of the tenant.
fn maintain_jobs(h: &H) -> Vec<JobSpec> {
    let mut jobs = h.jobs(Lane::Background);
    jobs.retain(|j| j.kind == JobKind::Maintain);
    jobs
}

/// Runs what is due once everything stored before `then` is too old to keep.
async fn retained_since(h: &H, then: Timestamp) {
    let to = then + SignedDuration::try_from(h.config.retention).unwrap();
    h.advance(Duration::try_from(to.duration_since(h.clock_now())).unwrap());
    h.engine.run_until_idle().await.unwrap();
}

/// Everything stored so far is too old to keep, and pruned: the node was
/// quiet for as long, so the first run only takes the time.
async fn retained(h: &H) {
    h.advance(h.config.retention);
    h.engine.run_until_idle().await.unwrap();
    h.advance(h.config.maintain_every);
    h.engine.run_until_idle().await.unwrap();
}

/// Whether the journal was pruned.
fn pruned(h: &H) -> bool {
    match h.store().changes(Seq(0), 1) {
        Ok(_) => false,
        Err(StoreError::CursorTooOld { .. }) => true,
        Err(e) => panic!("{e:?}"),
    }
}

/// Whether the entity's rows are still there, tombstoned or not.
fn there(h: &H, e: EntityId) -> bool {
    h.store().entity(e, Include::default()).unwrap().is_some()
}

/// An object seen and deleted by the provider: its tombstone.
async fn put_and_deleted(h: &H, key: &str) -> EntityId {
    h.put_at(key, 5);
    next_poll(h).await;
    let e = h.entity_of("cal1", key);
    h.fake.delete(&cal("cal1"), &RemoteKey(key.into()));
    next_poll(h).await;
    assert!(stored(h, e).tombstone);
    e
}

/// Polls the provider.
async fn next_poll(h: &H) {
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
}

#[tokio::test]
async fn discovery_queues_one_maintain_job() {
    let h = H::new();
    h.connect_and_sync().await;
    let first = maintain_jobs(&h);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].lane, Lane::Background);
    // The next discovery neither adds one nor postpones it.
    let discoveries = h.fake.calls().discover;
    h.advance(h.config.rediscover_every + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert!(h.fake.calls().discover > discoveries, "discovered again");
    assert_eq!(maintain_jobs(&h), first);
}

#[tokio::test]
async fn maintain_prunes_what_is_older_than_the_retention() {
    let h = H::new();
    h.put_at("kept", 1);
    h.put_at("gone", 2);
    h.connect_and_sync().await;
    h.fake.delete(&cal("cal1"), &RemoteKey("gone".into()));
    next_poll(&h).await;
    let gone = h.entity_of("cal1", "gone");
    assert!(h.store().entity(gone, Include::default()).unwrap().unwrap().tombstone);
    let cursor = h.store().head().unwrap();
    let then = Timestamp::now();
    h.put_at("new", 3);
    h.put_at("new-gone", 4);
    next_poll(&h).await;
    let new_gone = h.entity_of("cal1", "new-gone");
    h.fake.delete(&cal("cal1"), &RemoteKey("new-gone".into()));
    next_poll(&h).await;
    let newer = h.store().changes(cursor, 1000).unwrap().changes;
    assert!(!newer.is_empty());

    retained_since(&h, then).await;
    let store = h.store();
    // A client at the cut misses nothing; one behind it is told to start again.
    assert_eq!(store.changes(cursor, 1000).unwrap().changes, newer);
    for old in [Seq(0), Seq(cursor.0 - 1)] {
        let r = store.changes(old, 1000);
        assert!(
            matches!(r, Err(StoreError::CursorTooOld { oldest }) if oldest == cursor),
            "{old:?}: {r:?}"
        );
    }
    assert!(store.entity(gone, Include::default()).unwrap().is_none());
    assert!(store.entity(new_gone, Include::default()).unwrap().unwrap().tombstone);
    assert_eq!(h.live("cal1", &["kept", "gone", "new", "new-gone"]), ["kept", "new"]);

    // The next pass is queued, and takes the rest.
    let next = maintain_jobs(&h);
    assert_eq!(next.len(), 1);
    let day = SignedDuration::try_from(h.config.maintain_every).unwrap();
    // The queue keeps microseconds.
    assert_eq!(next[0].due.as_microsecond(), (h.clock_now() + day).as_microsecond());
    h.advance(h.config.maintain_every);
    h.engine.run_until_idle().await.unwrap();
    assert!(h.store().entity(new_gone, Include::default()).unwrap().is_none());
    assert_eq!(h.live("cal1", &["kept", "new"]), ["kept", "new"]);
}

/// A delete that waits longer than the retention (the account needs a new
/// sign-in) still reaches the provider.
#[tokio::test]
async fn an_undelivered_delete_outlives_the_retention() {
    let (h, e, rev, log) = delivering().await;
    let delete = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(rev),
        patch: serde_json::Map::new(),
    };
    let m = projected(&h, &log, delete).await;
    let oldest = h.store().head().unwrap();
    retained(&h).await;
    let r = h.store().changes(Seq(0), 1);
    assert!(matches!(r, Err(StoreError::CursorTooOld { oldest: o }) if o == oldest), "pruned: {r:?}");
    assert_eq!(states(&h, m), vec![DeliveryState::Pending]);

    h.engine.deliver(TENANT).await.unwrap();
    assert!(h.fake.object(&cal("cal1"), &RemoteKey("a".into())).is_none(), "deleted on the provider");
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    // Settled: nothing holds the tombstones any more.
    h.advance(h.config.maintain_every);
    h.engine.run_until_idle().await.unwrap();
    assert!(h.store().entity(e, Include::default()).unwrap().is_none());
}

/// A sent update whose object the provider deleted ends as a conflict the
/// user sees, also when it is resolved only after the retention.
#[tokio::test]
async fn an_unresolved_update_outlives_the_retention() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.script_apply(ApplyOutcome::Uncertain);
    h.fake.fail(Op::Locate, SyncError::Transient("down".into()));
    h.engine.deliver(TENANT).await.unwrap();
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    next_poll(&h).await;
    assert!(stored(&h, e).tombstone);
    retained(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);

    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert!(!h.store().conflicts(e).unwrap().is_empty());
}

/// The object of a create whose answer is lost disappears from the provider:
/// its echo is tombstoned and, with `pruned`, removed after the retention.
/// Then the object is back at its key, which no sync has seen yet.
async fn echo_gone_and_back(h: &H, key: &RemoteKey, echo: EntityId, pruned: bool) {
    let doc = remote(h, &key.0);
    h.fake.delete(&cal("cal1"), key);
    next_poll(h).await;
    assert!(stored(h, echo).tombstone);
    if pruned {
        retained(h).await;
        assert!(h.store().entity(echo, Include::default()).unwrap().is_none());
        assert!(h.store().items_by_remote(h.col("cal1"), std::slice::from_ref(key)).unwrap().is_empty());
    }
    h.put("cal1", &key.0, "back", &ev(doc), None);
}

/// The create is found by its content: our entity takes the object, which a
/// later sync and edit find there.
#[tokio::test]
async fn a_lost_create_is_located_after_its_echo_was_pruned() {
    for pruned in [false, true] {
        let c = LostCreate::new().await;
        echo_gone_and_back(&c.h, &c.key, c.echo, pruned).await;
        c.settle().await;
        assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced], "pruned: {pruned}");
        next_poll(&c.h).await;
        assert_eq!(c.created(), vec![c.key.clone()], "one object, pruned: {pruned}");
        assert_eq!(c.h.item("cal1", &c.key.0).entity, c.id, "pruned: {pruned}");
        let edit = retitle(c.id, stored(&c.h, c.id).rev, "ours");
        let edit = projected(&c.h, &c.log, edit).await;
        c.h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced], "pruned: {pruned}");
        assert_eq!(remote(&c.h, &c.key.0)["title"], "ours");
        assert_eq!(c.created(), vec![c.key.clone()]);
    }
}

/// An edit of the echo that landed before is on our entity afterwards.
#[tokio::test]
async fn a_landed_edit_of_a_pruned_echo_moves_to_our_entity() {
    for pruned in [false, true] {
        let c = EchoCase::new().await;
        let edit = projected(&c.h, &c.log, c.edit()).await;
        c.settle().await;
        assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
        let key = RemoteKey("srv".into());
        echo_gone_and_back(&c.h, &key, c.echo, pruned).await;
        c.adopt().await;
        c.settle().await;
        next_poll(&c.h).await;
        assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced], "pruned: {pruned}");
        assert_eq!(remote(&c.h, "srv")["title"], "echo edit");
        assert_eq!(c.h.item("cal1", "srv").entity, c.id, "pruned: {pruned}");
        assert_eq!(title(&stored(&c.h, c.id)), "echo edit", "pruned: {pruned}");
        assert_eq!(c.h.fake.calls().apply, 2, "the create once, the edit once");
    }
}

/// A delete of the echo waits for the lost create, longer than the retention:
/// it still deletes the object, and the create does not bring it back.
#[tokio::test]
async fn a_delete_of_a_lost_creates_echo_outlives_the_retention() {
    let c = LostCreate::new().await;
    let mut p = c.edit();
    p.op = MutationOp::Delete;
    p.patch = serde_json::Map::new();
    let del = projected(&c.h, &c.log, p).await;
    let oldest = c.h.store().head().unwrap();
    retained(&c.h).await;
    let r = c.h.store().changes(Seq(0), 1);
    assert!(matches!(r, Err(StoreError::CursorTooOld { oldest: o }) if o == oldest), "pruned: {r:?}");
    assert!(stored(&c.h, c.echo).tombstone, "kept for its delete");
    c.settle().await;
    assert_eq!(c.created(), vec![], "no object");
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, del), vec![DeliveryState::Synced]);
    assert!(stored(&c.h, c.id).tombstone);
}

/// An edit of the echo still waits when the echo is tombstoned: it ends as an
/// open conflict on the echo, which outlives the echo's own rows.
#[tokio::test]
async fn a_waiting_edit_of_a_tombstoned_echo_ends_as_a_lasting_conflict() {
    let c = LostCreate::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    let doc = remote(&c.h, &c.key.0);
    c.h.fake.delete(&cal("cal1"), &c.key);
    next_poll(&c.h).await;
    assert!(stored(&c.h, c.echo).tombstone);
    retained(&c.h).await;
    c.h.put("cal1", &c.key.0, "back", &ev(doc), None);
    c.settle().await;
    c.h.engine.deliver(TENANT).await.unwrap();
    next_poll(&c.h).await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(c.created(), vec![c.key.clone()], "one object");
    assert_eq!(c.h.item("cal1", &c.key.0).entity, c.id);

    for _ in 0..2 {
        retained(&c.h).await;
        assert!(!there(&c.h, c.echo), "nothing holds the echo");
        assert_eq!(states(&c.h, edit), vec![], "the edit ended a retention ago");
        let open = c.h.store().conflicts(c.echo).unwrap();
        let ours: Vec<_> = open.iter().map(|(_, r)| r.ours.as_ref().unwrap().get().to_owned()).collect();
        assert_eq!(ours.len(), 1, "{ours:?}");
        assert!(ours[0].contains("echo edit"), "{ours:?}");
    }
}

/// A tenant is pruned also when its discovery never succeeds.
#[tokio::test]
async fn startup_queues_maintain_without_a_discovery() {
    let h = H::new();
    for _ in 0..50 {
        h.fake.fail(Op::Discover, SyncError::Transient("down".into()));
    }
    h.connect();
    assert_eq!(maintain_jobs(&h), []);
    h.engine.queue_maintain(vec![TENANT]).await.unwrap();
    h.engine.queue_maintain(vec![TENANT]).await.unwrap();
    let first = maintain_jobs(&h);
    assert_eq!(first.len(), 1);
    h.engine.run_until_idle().await.unwrap();
    assert!(h.fake.calls().discover > 0);
    assert!(h.store().collections().unwrap().is_empty(), "never discovered");
    let next = maintain_jobs(&h);
    assert_eq!(next.len(), 1);
    assert!(next[0].due > first[0].due, "it ran and goes on");
}

/// A clock that jumps ahead by more than the retention prunes nothing at
/// once. A node that was off that long looks the same: the next run prunes.
#[tokio::test]
async fn a_jump_over_the_retention_skips_one_run() {
    let h = H::new();
    h.connect_and_sync().await;
    let first = put_and_deleted(&h, "first").await;
    // Before the first recorded run, and after one.
    for e in [first, EntityId::from_u128(0)] {
        let e = if e == first { e } else { put_and_deleted(&h, "second").await };
        h.advance(h.config.retention + h.config.maintain_every * 2);
        let (warnings, _guard) = Warnings::capture();
        h.engine.run_until_idle().await.unwrap();
        assert!(warnings.0.lock().unwrap().iter().any(|w| w.starts_with("pruning skipped once")));
        assert!(there(&h, e), "skipped");
        assert_eq!(maintain_jobs(&h).len(), 1);
        h.advance(h.config.maintain_every);
        h.engine.run_until_idle().await.unwrap();
        assert!(!there(&h, e), "pruned by the next run");
        assert!(pruned(&h));
    }
}

/// A clock behind the last run or the newest entry prunes nothing, each time
/// it goes back; once it goes on, pruning does too.
#[tokio::test]
async fn a_clock_that_went_back_skips_a_run() {
    let h = H::new();
    h.connect_and_sync().await;
    retained(&h).await;
    h.advance(h.config.maintain_every * 5);
    h.engine.run_until_idle().await.unwrap();
    assert!(pruned(&h));
    // The store stamps with the wall clock: old for the test's clock at once.
    let e = put_and_deleted(&h, "a").await;
    let day = SignedDuration::try_from(h.config.maintain_every).unwrap();
    for _ in 0..2 {
        h.clock.advance(-day);
        h.engine.queue_maintain(vec![TENANT]).await.unwrap();
        h.engine.run_until_idle().await.unwrap();
        assert!(there(&h, e), "skipped");
    }
    h.advance(h.config.maintain_every);
    h.engine.run_until_idle().await.unwrap();
    assert!(!there(&h, e), "pruned by the next run");

}

/// A delete that failed for want of a sign-in or consent waits longer than the
/// retention for its revival, also when the provider deleted the object
/// itself; once it ended, its entity goes.
#[tokio::test]
async fn a_revivable_delete_outlives_the_retention() {
    for reason in musubi_model::store::REVIVABLE {
        for gone in [false, true] {
            let case = format!("{reason}, gone: {gone}");
            let (h, e, rev, log) = delivering().await;
            let delete = Proposal {
                entity: e,
                kind: EntityKind::Event,
                op: MutationOp::Delete,
                base_rev: Some(rev),
                patch: serde_json::Map::new(),
            };
            let m = projected(&h, &log, delete).await;
            let failed = OutcomeBody {
                mutation: m,
                placement: stored(&h, e).placements[0].id,
                state: DeliveryState::Failed,
                outcome: Some(serde_json::value::to_raw_value(&json!({ "reason": reason })).unwrap()),
            };
            let cmd = Cmd { tenant: TENANT, kind: CmdKind::Outcome, body: failed.encode().unwrap() };
            records(&log, &h)(cmd, musubi_engine::Durable::Now).unwrap();
            if gone {
                h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
                next_poll(&h).await;
            }
            retained(&h).await;
            assert!(pruned(&h), "{case}");
            assert!(there(&h, e), "{case}: kept for its delivery");
            assert_eq!(states(&h, m), vec![DeliveryState::Failed], "{case}: kept");

            h.engine.deliver(TENANT).await.unwrap();
            // Without the object the provider holds what we asked for.
            assert_eq!(states(&h, m), vec![DeliveryState::Synced], "{case}");
            assert!(h.fake.object(&cal("cal1"), &RemoteKey("a".into())).is_none(), "{case}");
            retained(&h).await;
            assert!(!there(&h, e), "{case}: settled");
            // The accept log prunes what was synced.
            assert!(!states(&h, m).is_empty(), "{case}");
        }
    }
}

/// A delivery the provider refused for good is pruned with its entity, once
/// that is deleted for longer than the retention.
#[tokio::test]
async fn a_delivery_failed_for_good_is_pruned_with_its_entity() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "refused")).await;
    h.fake.fail(Op::Apply, SyncError::Permanent("no".into()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    next_poll(&h).await;
    assert!(stored(&h, e).tombstone);
    assert_eq!(states(&h, m), vec![DeliveryState::Failed], "not before the retention");
    retained(&h).await;
    assert!(!there(&h, e));
    assert_eq!(states(&h, m), vec![]);
}

/// An edit that waits for a sign-in when the provider deletes its object ends
/// as an open conflict, which stays when everything else of it is pruned.
#[tokio::test]
async fn an_open_conflict_outlives_its_entity_and_mutation() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.delete(&cal("cal1"), &RemoteKey("a".into()));
    next_poll(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    let open = h.store().conflicts(e).unwrap();
    assert_eq!(open.len(), 1);
    retained(&h).await;
    assert!(!there(&h, e));
    assert_eq!(states(&h, m), vec![]);
    let store = h.store();
    assert_eq!(store.conflicts(e).unwrap()[0].0, open[0].0);
    drop(store);

    // Resolved, it goes a retention later too.
    assert!(h.engine.resolve_conflict(TENANT, open[0].0).await.unwrap());
    retained(&h).await;
    assert!(h.store().conflict(open[0].0).unwrap().is_none());
}

/// Engine deliveries through `log`, as [`records`]: right after each recorded
/// outcome the object `a` is gone, its rows and the settled mutation pruned.
fn pruned_at_once(h: &H, log: &Log) {
    let col = h.col("cal1");
    let (inner, storage) = (records(log, h), h.storage.clone());
    h.engine.record_log(Arc::new(move |cmd: Cmd, durable| {
        let outcome = matches!(cmd.kind, CmdKind::Outcome);
        let pos = inner(cmd, durable)?;
        if outcome {
            let mut s = storage.open(TENANT)?;
            s.apply_page(&PageWrite {
                collection: col,
                pass: musubi_model::provider::Pass::Delta,
                read: None,
                last: true,
                cursor: None,
                synced_at: None,
                upserts: Vec::new(),
                unchanged: Vec::new(),
                removals: vec![RemoteKey("a".into())],
                conflicts: Vec::new(),
                merged: Default::default(),
                versions: Vec::new(),
                exceptions: Vec::new(),
            })?;
            let cut = Timestamp::now() + SignedDuration::from_hours(1);
            let mut next = Some(PruneStep::default());
            while let Some(step) = next {
                next = s.prune(cut, step)?.next;
            }
        }
        Ok(pos)
    }));
}

/// The provider refuses a delete, and before the engine goes on the object is
/// pruned: nothing is left to restore, and the pass goes on.
#[tokio::test]
async fn a_rejected_delivery_pruned_at_once_is_no_error() {
    let (h, e, rev, log) = delivering().await;
    pruned_at_once(&h, &log);
    let delete = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(rev),
        patch: serde_json::Map::new(),
    };
    let m = projected(&h, &log, delete).await;
    h.fake.fail(Op::Apply, SyncError::Permanent("no".into()));
    let (warnings, _guard) = Warnings::capture();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(*warnings.0.lock().unwrap(), [""; 0]);
    assert!(!there(&h, e));
    assert_eq!(states(&h, m), vec![]);
}

/// The same after the merge rounds ran out: the placement to mark is gone.
#[tokio::test]
async fn a_conflict_after_the_merge_rounds_pruned_at_once_is_no_error() {
    let (h, e, rev, log) = delivering().await;
    pruned_at_once(&h, &log);
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    for round in 1..=3 {
        let d = json!(format!("theirs {round}"));
        change_remote(&h, "a", &format!("v1{round}"), |doc| doc["description"] = d);
        let now = h.fake.object(&cal("cal1"), &RemoteKey("a".into()));
        h.fake.script_apply(ApplyOutcome::conflict(now));
    }
    let (warnings, _guard) = Warnings::capture();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 3);
    assert_eq!(*warnings.0.lock().unwrap(), [""; 0]);
    assert!(!there(&h, e));
    assert_eq!(states(&h, m), vec![]);
}
