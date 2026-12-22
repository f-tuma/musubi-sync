// Pruning by `JobKind::Maintain`. The store stamps journal entries and
// tombstones with the wall clock, the engine cuts by the test's clock: the
// tests move that clock past `Config::retention`.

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

/// Polls the provider.
async fn poll(h: &H) {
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
    poll(&h).await;
    let gone = h.entity_of("cal1", "gone");
    assert!(h.store().entity(gone, Include::default()).unwrap().unwrap().tombstone);
    let cursor = h.store().head().unwrap();
    let then = Timestamp::now();
    h.put_at("new", 3);
    h.put_at("new-gone", 4);
    poll(&h).await;
    let new_gone = h.entity_of("cal1", "new-gone");
    h.fake.delete(&cal("cal1"), &RemoteKey("new-gone".into()));
    poll(&h).await;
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
    retained_since(&h, Timestamp::now()).await;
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
    poll(&h).await;
    assert!(stored(&h, e).tombstone);
    retained_since(&h, Timestamp::now()).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);

    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Conflict]);
    assert!(!h.store().conflicts(e).unwrap().is_empty());
}
