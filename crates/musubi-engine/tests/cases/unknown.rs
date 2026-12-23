// A create whose answer was lost, at a provider that names objects itself and
// finds them by content (Google Tasks), while objects nobody can place
// appeared in the collection (docs/plan/phase3.md 5.3, R6). Uses the
// delivering engine of `k7.rs` and `LostCreate` of `s3.rs`.

/// One pass of the delivery worker, past every delay after a failure.
async fn pass(h: &H) {
    h.advance(Duration::from_secs(30));
    h.engine.deliver(TENANT).await.unwrap();
}

/// The provider's next poll comes in, then the delivery worker's pass.
async fn poll(h: &H) {
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
}

fn titled(h: &H, title: &str) -> CalendarEvent {
    let mut ev = single(title, h.clock_now());
    ev.title = title.into();
    ev
}

/// A provider that names objects, connected and synced.
async fn naming() -> (H, Log) {
    let (h, _, _, log) = delivering().await;
    h.fake.name_objects();
    (h, log)
}

/// A create of `title`, sent once: the provider took it if `landed`, the
/// answer is lost either way and the first `locate` fails.
async fn lost(h: &H, log: &Log, id: u128, title: &str, landed: bool) -> Pos {
    let create = Proposal {
        entity: EntityId::from_u128(id),
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(serde_json::to_value(titled(h, title)).unwrap()),
    };
    let m = projected(h, log, create).await;
    match landed {
        true => h.fake.lose_apply_reply(),
        false => h.fake.script_apply(ApplyOutcome::Uncertain),
    }
    h.fake.fail(Op::Locate, down());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(h, m), vec![DeliveryState::Sent]);
    m
}

fn asked(h: &H, m: Pos) -> Vec<String> {
    assert_eq!(states(h, m), vec![DeliveryState::Uncertain]);
    let d = h.store().deliveries_of(m).unwrap();
    musubi_engine::candidates(d[0].outcome.as_deref())
}

/// Those of [`asked`] the question says are deleted.
fn deleted(h: &H, m: Pos) -> Vec<String> {
    let d = h.store().deliveries_of(m).unwrap();
    musubi_engine::deleted_candidates(d[0].outcome.as_deref())
}

async fn adopt(h: &H, m: Pos, key: &str) -> Resolved {
    let how = Resolve::Adopt(RemoteKey(key.into()));
    h.engine.resolve(TENANT, m, how).await.unwrap()
}

/// The titles of the objects the provider holds next to the first import's.
fn titles(h: &H) -> Vec<String> {
    let mut all: Vec<String> = h
        .fake
        .keys(&cal("cal1"))
        .iter()
        .filter(|k| k.0.starts_with("srv") || k.0.starts_with("app"))
        .map(|k| remote(h, &k.0)["title"].as_str().unwrap_or_default().to_owned())
        .collect();
    all.sort();
    all
}

/// The entity that is live at `key`, and its title.
fn at(h: &H, key: &str) -> (EntityId, String) {
    let e = h.item("cal1", key).entity;
    let v = stored(h, e);
    assert!(!v.tombstone, "{key}");
    (e, title(&v))
}

/// Changed in the provider's own app before the first `locate` that answers:
/// no object has the content sent, but one nobody can place is there.
#[tokio::test]
async fn a_lost_create_changed_in_the_providers_app_is_asked_about() {
    let c = LostCreate::new().await;
    change_remote(&c.h, &c.key.0, "v2", |d| d["title"] = "edited there".into());
    pass(&c.h).await;
    assert_eq!(c.created(), vec![c.key.clone()], "sent again");
    assert_eq!(asked(&c.h, c.m), [c.key.0.as_str()]);
    assert_eq!(deleted(&c.h, c.m), [""; 0]);
    assert_eq!(adopt(&c.h, c.m, &c.key.0).await, Resolved::Done);
    pass(&c.h).await;
    poll(&c.h).await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&c.h), ["edited there"], "one object, the edit kept");
    assert_eq!(at(&c.h, &c.key.0), (c.id, "edited there".into()));
    assert!(stored(&c.h, c.echo).tombstone);
}

/// The other answer: it is not ours. The create goes out once more, and the
/// object somebody changed stays what it is.
#[tokio::test]
async fn a_changed_object_that_is_not_ours_stays_and_the_create_is_sent_once() {
    let c = LostCreate::new().await;
    change_remote(&c.h, &c.key.0, "v2", |d| d["title"] = "edited there".into());
    poll(&c.h).await;
    assert_eq!(asked(&c.h, c.m), [c.key.0.as_str()]);
    let how = c.h.engine.resolve(TENANT, c.m, Resolve::Resend).await;
    assert_eq!(how.unwrap(), Resolved::Done);
    pass(&c.h).await;
    pass(&c.h).await;
    poll(&c.h).await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&c.h), ["", "edited there"], "the create has no title");
    assert_eq!(at(&c.h, &c.key.0), (c.echo, "edited there".into()));
    assert!(!stored(&c.h, c.id).tombstone);
}

/// Deleted in the provider's app: adopted, the entity goes the same way.
#[tokio::test]
async fn a_lost_create_deleted_in_the_providers_app_is_asked_about() {
    let c = LostCreate::new().await;
    c.h.fake.delete(&cal("cal1"), &c.key);
    pass(&c.h).await;
    assert_eq!(c.created(), vec![], "not brought back");
    assert_eq!(asked(&c.h, c.m), [c.key.0.as_str()]);
    assert_eq!(deleted(&c.h, c.m), [c.key.0.as_str()]);
    assert_eq!(adopt(&c.h, c.m, &c.key.0).await, Resolved::Done);
    pass(&c.h).await;
    poll(&c.h).await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(c.created(), vec![]);
    assert!(stored(&c.h, c.id).tombstone);
}

/// Nothing unknown appeared: sent again, once, without a question. What the
/// store had before the create is known, changed since or deleted.
#[tokio::test]
async fn a_lost_create_is_sent_once_more_when_nothing_unknown_appeared() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x5401, "new", false).await;
    change_remote(&h, "a", "v2", |d| d["title"] = "renamed".into());
    h.fake.delete(&cal("cal1"), &RemoteKey("b".into()));
    for _ in 0..3 {
        pass(&h).await;
    }
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new"]);
}

/// The search names one object as the content sent, which it is not once
/// decoded, and the store had it before the create: not taken, sent again.
#[tokio::test]
async fn an_older_object_the_search_names_is_not_taken_for_a_lost_create() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x540b, "new", false).await;
    let before = at(&h, "a");
    let body = serde_json::to_vec(&remote(&h, "a")).unwrap();
    let raw = Raw { media_type: musubi_model::remote::MediaType::Json, body };
    let v1 = musubi_model::Validator("v1".into());
    let key = RemoteKey("a".into());
    let a = musubi_model::RemoteObject::new(key, EntityKind::Event, v1, raw);
    h.fake.script_locate(Located::found(a));
    pass(&h).await;
    poll(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new"]);
    assert_eq!(at(&h, "a"), before);
}

/// An unrelated object appeared, polled already or not: the create never
/// reached the provider, but only the user can tell.
#[tokio::test]
async fn an_unrelated_new_object_is_the_candidate_of_a_lost_create() {
    for (polled, mine) in [(true, true), (true, false), (false, true), (false, false)] {
        let (h, log) = naming().await;
        let m = lost(&h, &log, 0x5402, "new", false).await;
        let id = EntityId::from_u128(0x5402);
        h.put("cal1", "app1", "v1", &titled(&h, "theirs"), None);
        match polled {
            true => poll(&h).await,
            false => pass(&h).await,
        }
        assert_eq!(asked(&h, m), ["app1"], "polled {polled}");
        assert_eq!(titles(&h), ["theirs"], "nothing sent");
        let how = match mine {
            true => adopt(&h, m, "app1").await,
            false => h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap(),
        };
        assert_eq!(how, Resolved::Done);
        pass(&h).await;
        poll(&h).await;
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
        if mine {
            assert_eq!(titles(&h), ["theirs"], "no second object");
            assert_eq!(at(&h, "app1"), (id, "theirs".into()));
        } else {
            assert_eq!(titles(&h), ["new", "theirs"], "both, once");
            assert_ne!(at(&h, "app1").0, id);
            assert_eq!(title(&stored(&h, id)), "new");
        }
    }
}

/// A new process knows the create from the outbox and what was there before
/// it from the journal; the question outlives it as well.
#[tokio::test]
async fn a_restart_keeps_the_question_about_an_unknown_object() {
    let (mut h, log) = naming().await;
    let m = lost(&h, &log, 0x5403, "new", false).await;
    h.put("cal1", "app1", "v1", &titled(&h, "theirs"), None);
    change_remote(&h, "a", "v2", |d| d["title"] = "renamed".into());
    for _ in 0..2 {
        h.engine = h.restart();
        h.engine.record_log(records(&log, &h));
        pass(&h).await;
        assert_eq!(asked(&h, m), ["app1"], "`a` was there before");
        assert_eq!(titles(&h), ["theirs"]);
    }
    let how = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(how, Resolved::Done);
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    pass(&h).await;
    assert_eq!(titles(&h), ["theirs"], "a new process lists the collection first");
    poll(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new", "theirs"]);
}

/// Several creates lost at once: each finds its own object, and only the one
/// changed in the app is asked about, with no other's object as a candidate.
#[tokio::test]
async fn lost_creates_of_one_collection_are_no_candidates_of_each_other() {
    let (h, log) = naming().await;
    let one = lost(&h, &log, 0x5404, "one", true).await;
    let key = |t: &str| {
        let all = h.fake.keys(&cal("cal1"));
        let mut hit = all.into_iter().filter(|k| remote(&h, &k.0)["title"] == t);
        hit.next().unwrap().0
    };
    let first = key("one");
    // Each new one's pass asks about the last one again.
    h.fake.fail(Op::Locate, down());
    let two = lost(&h, &log, 0x5405, "two", true).await;
    h.fake.fail(Op::Locate, down());
    let three = lost(&h, &log, 0x5406, "three", false).await;
    change_remote(&h, &first, "v2", |d| d["title"] = "edited there".into());
    for _ in 0..4 {
        h.advance(Duration::from_secs(20 * 60));
        h.engine.deliver(TENANT).await.unwrap();
    }
    assert_eq!(asked(&h, one), [first.as_str()]);
    assert_eq!(states(&h, two), vec![DeliveryState::Synced]);
    // `edited there` may be `three` as well: nobody else can tell.
    assert_eq!(asked(&h, three), [first.as_str()]);
    assert_eq!(adopt(&h, one, &first).await, Resolved::Done);
    assert_eq!(adopt(&h, three, &first).await, Resolved::NoSuchCandidate);
    let how = h.engine.resolve(TENANT, three, Resolve::Resend).await.unwrap();
    assert_eq!(how, Resolved::Done);
    pass(&h).await;
    poll(&h).await;
    for m in [one, two, three] {
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    }
    assert_eq!(titles(&h), ["edited there", "three", "two"]);
    assert_eq!(at(&h, &first).0, EntityId::from_u128(0x5404));
}

/// Two creates of the same content, one object: one takes it, the other is
/// sent again. Taken for both, one of the two entities would be deleted.
#[tokio::test]
async fn one_object_is_not_taken_for_two_equal_lost_creates() {
    let (h, log) = naming().await;
    let ids = [0x5407, 0x5408];
    let a = lost(&h, &log, ids[0], "same", false).await;
    h.fake.fail(Op::Locate, down());
    let b = lost(&h, &log, ids[1], "same", true).await;
    for _ in 0..4 {
        h.advance(Duration::from_secs(20 * 60));
        h.engine.deliver(TENANT).await.unwrap();
    }
    poll(&h).await;
    for m in [a, b] {
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    }
    assert_eq!(titles(&h), ["same", "same"]);
    for id in ids {
        assert!(!stored(&h, EntityId::from_u128(id)).tombstone);
    }
}

/// Both landed and are listed for both, as within the clock tolerance of
/// Google's search: which is whose is the user's, but never one for both.
#[tokio::test]
async fn two_equal_objects_of_two_lost_creates_are_adopted_one_each() {
    let (h, log) = naming().await;
    let ids = [0x5409, 0x540a];
    let a = lost(&h, &log, ids[0], "same", true).await;
    h.fake.fail(Op::Locate, down());
    let b = lost(&h, &log, ids[1], "same", true).await;
    let created = h.fake.keys(&cal("cal1")).into_iter().filter(|k| k.0.starts_with("srv"));
    let both: Vec<RemoteRef> =
        created.map(|key| RemoteRef { collection: cal("cal1"), key }).collect();
    for _ in 0..2 {
        h.fake.script_locate(Located::ambiguous(both.clone()));
    }
    h.advance(Duration::from_secs(20 * 60));
    h.engine.deliver(TENANT).await.unwrap();
    let keys = asked(&h, a);
    assert_eq!(keys.len(), 2);
    assert_eq!(asked(&h, b), keys);
    assert_eq!(adopt(&h, a, &keys[0]).await, Resolved::Done);
    assert_eq!(adopt(&h, b, &keys[0]).await, Resolved::NoSuchCandidate);
    assert_eq!(adopt(&h, b, &keys[1]).await, Resolved::Done);
    pass(&h).await;
    poll(&h).await;
    assert_eq!(titles(&h), ["same", "same"]);
    for (key, id) in keys.iter().zip(ids) {
        assert_eq!(at(&h, key), (EntityId::from_u128(id), "same".into()));
    }
}

/// The poll took the deletion before the search and kept nothing of it: the
/// store never had the object. The search reads it again.
#[tokio::test]
async fn a_deletion_the_poll_took_first_is_asked_about() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x540c, "new", true).await;
    let key = h.fake.keys(&cal("cal1")).into_iter().find(|k| k.0.starts_with("srv")).unwrap();
    h.fake.delete(&cal("cal1"), &key);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    pass(&h).await;
    assert_eq!(asked(&h, m), [key.0.as_str()]);
    assert_eq!(titles(&h), [""; 0], "not brought back");
}

/// What changed cannot be read: nothing is known, so nothing is sent.
#[tokio::test]
async fn a_lost_create_waits_while_the_changes_cannot_be_read() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x540d, "new", false).await;
    for _ in 0..2 {
        h.fake.fail(Op::Page, down());
        h.advance(Duration::from_secs(20 * 60));
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
        assert_eq!(titles(&h), [""; 0]);
    }
    h.advance(Duration::from_secs(20 * 60));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new"]);
}

/// The cursor kept with the create has expired: all the collection holds is
/// read instead, and what the store had before is still known.
#[tokio::test]
async fn an_expired_cursor_reads_the_whole_collection() {
    for unknown in [true, false] {
        let (h, log) = naming().await;
        let m = lost(&h, &log, 0x540e, "new", false).await;
        if unknown {
            h.put("cal1", "app1", "v1", &titled(&h, "theirs"), None);
        }
        h.fake.expire_cursors();
        pass(&h).await;
        if unknown {
            assert_eq!(asked(&h, m), ["app1"]);
            assert_eq!(titles(&h), ["theirs"]);
        } else {
            assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
            assert_eq!(titles(&h), ["new"]);
        }
    }
}

/// The user said the object is not ours; the answer to the second send is
/// lost as well. The same object is not asked about again.
#[tokio::test]
async fn a_rejected_candidate_is_not_asked_about_again() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x540f, "new", false).await;
    h.put("cal1", "app1", "v1", &titled(&h, "theirs"), None);
    pass(&h).await;
    assert_eq!(asked(&h, m), ["app1"]);
    let how = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(how, Resolved::Done);
    h.fake.script_apply(ApplyOutcome::Uncertain);
    pass(&h).await;
    pass(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new", "theirs"]);
}

/// The provider last changed the object an hour before the create went out,
/// though the store learns of it only now.
#[tokio::test]
async fn an_object_last_changed_before_the_create_is_no_candidate() {
    let (h, log) = naming().await;
    let mut old = titled(&h, "theirs");
    old.updated = Some(h.clock_now() - jiff::SignedDuration::from_hours(1));
    let m = lost(&h, &log, 0x5410, "new", false).await;
    h.put("cal1", "app1", "v1", &old, None);
    pass(&h).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new", "theirs"]);
}

/// Before the create went out, a delta broke off after its first page. The
/// position it stopped at resumes that delta, which ends where the delta
/// began: what happened to our object since is not in it. Neither in this
/// process nor in a new one does the search start there.
#[tokio::test]
async fn a_delta_that_broke_off_before_the_create_hides_no_change_of_it() {
    for (deleted, restart) in [(false, false), (true, false), (false, true)] {
        let (mut h, log) = naming().await;
        let known = ["k1", "k2", "k3", "k4"];
        for k in known {
            h.put("cal1", k, "v1", &titled(&h, k), None);
        }
        poll(&h).await;
        let before = h.collection("cal1").unwrap().cursor;
        for k in known {
            change_remote(&h, k, "v2", |d| d["title"] = "renamed".into());
        }
        h.fake.fail_after(Op::Page, 1, down());
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
        assert_ne!(h.collection("cal1").unwrap().cursor, before, "the first page is in");
        assert_eq!(title(&stored(&h, h.entity_of("cal1", "k4"))), "k4", "the second is not");
        if restart {
            h.engine = h.restart();
            h.engine.record_log(records(&log, &h));
            // The new process sends no create before it read the rest.
            poll(&h).await;
        }

        let m = lost(&h, &log, 0x5411, "new", true).await;
        let key = h.fake.keys(&cal("cal1")).into_iter().find(|k| k.0.starts_with("srv")).unwrap();
        match deleted {
            true => h.fake.delete(&cal("cal1"), &key),
            false => change_remote(&h, &key.0, "v2", |d| d["title"] = "edited there".into()),
        }
        pass(&h).await;
        assert_eq!(asked(&h, m), [key.0.as_str()], "deleted {deleted}, restart {restart}");
        let left: &[&str] = if deleted { &[] } else { &["edited there"] };
        assert_eq!(titles(&h), left, "not sent again");
    }
}

/// The provider answers that the collection is gone while it still lists it:
/// every discovery wakes the delivery, which asks again only after a growing
/// delay, and sends once the answer is there.
#[tokio::test]
async fn a_collection_gone_but_listed_is_not_asked_about_in_a_loop() {
    let (h, log) = naming().await;
    let m = lost(&h, &log, 0x5412, "new", false).await;
    let asked = h.fake.calls().locate;
    for _ in 0..10 {
        h.fake.fail(Op::Locate, SyncError::Rediscover);
    }
    for _ in 0..10 {
        h.engine.deliver(TENANT).await.unwrap();
        h.engine.run_until_idle().await.unwrap();
    }
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    assert!(h.fake.calls().locate <= asked + 2, "{:?}", h.fake.calls());
    for _ in 0..10 {
        h.advance(Duration::from_secs(20 * 60));
        h.engine.deliver(TENANT).await.unwrap();
    }
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new"]);
}

/// A create accepted by a process that just started, not delivered yet.
async fn after_a_restart(id: u128) -> (H, Log, Pos) {
    let (mut h, log) = naming().await;
    h.engine = h.restart();
    h.engine.record_log(records(&log, &h));
    let create = Proposal {
        entity: EntityId::from_u128(id),
        kind: EntityKind::Event,
        op: MutationOp::Create { collection: h.col("cal1") },
        base_rev: None,
        patch: patch(serde_json::to_value(titled(&h, "new")).unwrap()),
    };
    let m = projected(&h, &log, create).await;
    (h, log, m)
}

/// The reason and the message the application sees for the delivery of `m`.
async fn why(h: &H, m: Pos) -> (Option<String>, String) {
    let d = h.engine.mutation(TENANT, m).await.unwrap().unwrap().deliveries;
    let o = d[0].outcome.as_deref().unwrap_or("{}");
    let o: serde_json::Value = serde_json::from_str(o).unwrap();
    let text = |k: &str| o[k].as_str().map(str::to_owned);
    (text("reason"), text("message").unwrap_or_default())
}

/// A process that has not listed the collection yet sends no create there:
/// it asks for the listing, once, and the create goes out when that ended,
/// with no delay of its own.
#[tokio::test]
async fn a_create_after_a_restart_waits_for_the_first_finished_listing() {
    let (h, _log, m) = after_a_restart(0x5413).await;
    let pages = h.fake.calls().pages;
    for _ in 0..3 {
        h.engine.deliver(TENANT).await.unwrap();
    }
    assert_eq!(h.fake.calls().apply, 0, "not sent");
    assert_eq!(states(&h, m), vec![DeliveryState::Pending], "nor recorded as sent");
    assert_eq!(why(&h, m).await.0.as_deref(), Some("collection_not_listed"));

    // Due at once, though the collection's poll is an hour away.
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(h.fake.calls().pages, pages + 1, "one short listing");
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(why(&h, m).await.0, None);
    assert_eq!(titles(&h), ["new"]);
}

/// So the search always starts from a finished listing, and sees what became
/// of our object in the provider's app: a question, not a second object.
#[tokio::test]
async fn a_create_after_a_restart_deleted_in_the_providers_app_is_asked_about() {
    let (h, _log, m) = after_a_restart(0x5414).await;
    h.fake.lose_apply_reply();
    h.fake.fail(Op::Locate, down());
    h.engine.deliver(TENANT).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    let key = h.fake.keys(&cal("cal1")).into_iter().find(|k| k.0.starts_with("srv")).unwrap();
    h.fake.delete(&cal("cal1"), &key);
    pass(&h).await;
    assert_eq!(asked(&h, m), [key.0.as_str()]);
    assert_eq!(deleted(&h, m), [key.0.as_str()]);
    assert_eq!(titles(&h), [""; 0], "not brought back");
}

/// A listing that keeps failing: the create waits with a growing delay, says
/// why, and goes out as soon as a listing ends, whatever delay is left.
#[tokio::test]
async fn a_create_says_why_it_waits_for_a_listing_that_keeps_failing() {
    let (h, _log, m) = after_a_restart(0x5415).await;
    let fail = || h.fake.fail(Op::Page, SyncError::Transient("list is down".into()));
    fail();
    h.engine.deliver(TENANT).await.unwrap();
    h.engine.run_until_idle().await.unwrap();
    // Two hours of recovery passes.
    let mut failed = h.fake.calls().pages - 1;
    let mut listings = Vec::new();
    for _ in 0..2 {
        let before = h.fake.calls().pages;
        for _ in 0..240 {
            if h.fake.calls().pages > failed {
                failed += 1;
                fail();
            }
            h.advance(Duration::from_secs(15));
            h.engine.deliver(TENANT).await.unwrap();
            h.engine.run_until_idle().await.unwrap();
        }
        listings.push(h.fake.calls().pages - before);
    }
    assert!((1..=20).contains(&listings[0]), "{listings:?}");
    assert!((1..=8).contains(&listings[1]), "{listings:?}");
    assert_eq!(h.fake.calls().apply, 0);
    assert_eq!(states(&h, m), vec![DeliveryState::Pending]);
    let (reason, message) = why(&h, m).await;
    assert_eq!(reason.as_deref(), Some("collection_not_listed"));
    assert!(message.ends_with("transient provider error"), "{message}");

    // The last scripted failure may still be ahead of the listing that works.
    let mut hours = 0;
    while titles(&h).is_empty() && hours < 3 {
        h.advance(Duration::from_secs(3600));
        h.engine.run_until_idle().await.unwrap();
        h.engine.deliver(TENANT).await.unwrap();
        hours += 1;
    }
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&h), ["new"]);
}

/// The listing the search reads lags behind the object, changed or deleted
/// since: the store takes the object as it is, not as it is listed.
#[tokio::test]
async fn a_candidate_a_lagging_listing_shows_is_stored_as_it_is_now() {
    for gone in [false, true] {
        let (h, log) = naming().await;
        let m = lost(&h, &log, 0x5416, "new", false).await;
        h.put("cal1", "app1", "v1", &titled(&h, "theirs"), None);
        h.fake.lag(&cal("cal1"), false);
        match gone {
            true => h.fake.delete(&cal("cal1"), &RemoteKey("app1".into())),
            false => change_remote(&h, "app1", "v2", |d| d["title"] = "theirs, edited".into()),
        }
        pass(&h).await;
        assert_eq!(asked(&h, m), ["app1"], "gone {gone}");
        match gone {
            true => {
                assert_eq!(deleted(&h, m), ["app1"]);
                assert!(h.live("cal1", &["app1"]).is_empty(), "not brought back");
            }
            false => {
                assert_eq!(deleted(&h, m), [""; 0]);
                assert_eq!(at(&h, "app1").1, "theirs, edited");
            }
        }
    }
}

/// A delete whose answer is lost, and its calendar is dropped before it is
/// located: whether it was deleted or access to it is lost, nothing tells.
/// A delete seen gone in a calendar that is still there did what we asked.
#[tokio::test]
async fn a_delete_in_a_collection_gone_since_ends_collection_gone() {
    for (sent, dropped) in [(true, true), (false, true), (true, false)] {
        let (h, e, rev, log) = delivering().await;
        let m = projected(&h, &log, removal(e, rev)).await;
        if sent {
            h.fake.lose_apply_reply();
            h.fake.fail(Op::Locate, down());
            h.engine.deliver(TENANT).await.unwrap();
            assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
        }
        if dropped {
            h.fake.unlist_collection(&cal("cal1"));
        }
        h.advance(h.config.rediscover_every + Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
        assert_eq!(h.collection("cal1").is_none(), dropped);
        pass(&h).await;
        let case = format!("sent {sent}, dropped {dropped}");
        match dropped {
            true => {
                assert_eq!(states(&h, m), vec![DeliveryState::Failed], "{case}");
                assert_eq!(why(&h, m).await.0.as_deref(), Some("collection_gone"), "{case}");
            }
            false => assert_eq!(states(&h, m), vec![DeliveryState::Synced], "{case}"),
        }
    }
}
