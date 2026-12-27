// What a move of an event between two calendars of one account does today, before phase 4
// pairs moves (docs/plan/phase4.md 4.5, docs/research/phase4/live-t2.md). When phase 4 changes
// it, this test changes with it.

/// The move as Google reports one made by hand (live-t2.md, Q7): the id leaves the source
/// calendar, whose cursor is invalid afterwards, so a full read no longer lists the event; the
/// same id is live in the target calendar. Today nothing connects the two: the old entity is
/// deleted and the event comes back under a new entity id.
#[tokio::test]
async fn moved_event_is_deleted_and_created_again_under_a_new_entity_id() {
    let h = H::new();
    h.fake.add_collection(meta("cal2"));
    let start = h.clock_now() + SignedDuration::from_hours(24);
    h.put("cal1", "m", "v1", &single("m", start), None);
    h.connect_and_sync().await;
    let old = h.entity_of("cal1", "m");
    assert_eq!(h.live("cal2", &["m"]), [] as [&str; 0]);

    h.fake.delete(&cal("cal1"), &RemoteKey("m".into()));
    h.put("cal2", "m", "v2", &single("m", start), None);
    h.fake.expire_cursors();
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();

    assert_eq!(h.live("cal1", &["m"]), [] as [&str; 0]);
    assert_eq!(h.live("cal2", &["m"]), ["m"]);
    let new = h.entity_of("cal2", "m");
    assert_ne!(new, old, "the moved event keeps its remote id and loses its entity id");
    assert_eq!(h.entity_changes(ChangeOp::Deleted), [old]);
    assert_eq!(h.entity_changes(ChangeOp::Created), [old, new]);
    assert!(h.store().entity(old, Default::default()).unwrap().is_none_or(|e| e.tombstone));
}
