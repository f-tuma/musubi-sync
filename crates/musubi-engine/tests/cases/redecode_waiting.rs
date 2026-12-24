// A new mapping version meets edits on their way to the provider: the
// re-decode changes the base under them and never settles them. Uses the
// accept log of `k3.rs` and the delivering engine of `k7.rs`.

/// [`CanonicalCodec`] under a new mapping version that reads the description
/// in capitals: the canonical form of a stored item changes with it.
struct Capitals;

impl Codec<Event> for Capitals {
    const MAPPING_VERSION: u32 = 2;

    fn decode(raw: &Raw) -> Decoded<CalendarEvent> {
        match CanonicalCodec::decode(raw) {
            Decoded::Canonical(mut ev) => {
                ev.description = ev.description.to_uppercase();
                Decoded::Canonical(ev)
            }
            other => other,
        }
    }
}

/// Synced event `a` with title "old" and description "text".
async fn described() -> (H, EntityId, u64, Log) {
    let h = H::new();
    let mut ev = single("a", h.clock_now() + SignedDuration::from_hours(24));
    ev.title = "old".into();
    ev.description = "text".into();
    h.put("cal1", "a", "v1", &ev, None);
    h.connect_and_sync().await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    let e = h.entity_of("cal1", "a");
    let rev = stored(&h, e).rev;
    (h, e, rev, log)
}

/// The node restarted with [`Capitals`].
fn upgraded(h: &H, log: &Log) -> TestEngine {
    let engine = h.engine_with::<Capitals>(h.vault.clone());
    engine.record_log(records(log, h));
    engine
}

fn update(entity: EntityId, base: u64, p: serde_json::Value) -> Proposal {
    Proposal {
        entity,
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(base),
        patch: patch(p),
    }
}

/// Title and description of the stored entity.
fn texts(h: &H, e: EntityId) -> (String, String) {
    let v = stored(h, e);
    let doc: serde_json::Value = serde_json::from_str(v.canonical.as_ref().unwrap().get()).unwrap();
    let at = |k: &str| doc[k].as_str().unwrap_or_default().to_owned();
    (at("title"), at("description"))
}

fn pair(title: &str, description: &str) -> (String, String) {
    (title.into(), description.into())
}

/// Records `state` of `m` at the only placement of `e`.
fn record(h: &H, log: &Log, e: EntityId, m: Pos, state: DeliveryState, reason: &str) {
    let body = OutcomeBody {
        mutation: m,
        placement: stored(h, e).placements[0].id,
        state,
        outcome: Some(serde_json::value::to_raw_value(&json!({ "reason": reason })).unwrap()),
    };
    let cmd = Cmd {
        tenant: TENANT,
        kind: CmdKind::Outcome,
        body: body.encode().unwrap(),
    };
    records(log, h)(cmd, musubi_engine::Durable::Now).unwrap();
}

/// The edit is delivered once, and only its title is a change of ours.
async fn goes_out(h: &H, engine: &TestEngine, e: EntityId, m: Pos) {
    engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, 1, "the provider got it");
    assert_eq!(remote(h, "a")["title"], "mine");
    assert_eq!(remote(h, "a")["description"], "text", "the old mapping is no edit");
    assert_eq!(texts(h, e), pair("mine", "TEXT"));
    assert!(h.store().conflicts(e).unwrap().is_empty());
}

#[tokio::test]
async fn a_waiting_edit_is_delivered_after_a_redecode() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"), "the new base under our edit");
    assert_eq!(h.item("cal1", "a").mapping_version, 2);
    assert_eq!(states(&h, m), vec![DeliveryState::Pending]);
    goes_out(&h, &engine, e, m).await;
}

#[tokio::test]
async fn a_waiting_edit_is_delivered_before_the_redecode_comes_to_it() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    let engine = upgraded(&h, &log);
    goes_out(&h, &engine, e, m).await;
    engine.redecode(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"));
}

#[tokio::test]
async fn an_edit_accepted_before_the_redecode_comes_to_it() {
    let (h, e, rev, log) = described().await;
    let engine = upgraded(&h, &log);
    engine.replay(TENANT).await.unwrap();
    let acc = engine.accept(TENANT, retitle(e, rev, "mine"), log.submit()).await.unwrap();
    log.apply(&h);
    engine.project(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"));
    goes_out(&h, &engine, e, acc.pos).await;
}

/// An accepted edit the projection has not seen shows over the new base.
#[tokio::test]
async fn an_unprojected_edit_shows_over_the_new_base() {
    let (h, e, rev, log) = described().await;
    let engine = upgraded(&h, &log);
    engine.replay(TENANT).await.unwrap();
    let acc = engine.accept(TENANT, retitle(e, rev, "mine"), log.submit()).await.unwrap();
    engine.redecode(TENANT).await.unwrap();
    let v = engine.entity(TENANT, e).await.unwrap().unwrap();
    let doc: serde_json::Value = serde_json::from_str(v.canonical.unwrap().get()).unwrap();
    assert_eq!((&doc["title"], &doc["description"]), (&json!("mine"), &json!("TEXT")));
    log.apply(&h);
    engine.project(TENANT).await.unwrap();
    assert_eq!(stored(&h, e).rev, v.rev, "the revision the read showed");
    goes_out(&h, &engine, e, acc.pos).await;
}

/// A page read before the background re-decode reaches the item: the old
/// mapping's description is no edit of ours, so theirs is no conflict.
#[tokio::test]
async fn an_incoming_change_before_the_redecode_is_no_conflict() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    let engine = upgraded(&h, &log);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    engine.run_until_idle().await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "THEIRS"));
    assert!(h.store().conflicts(e).unwrap().is_empty());
    engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "mine");
    assert_eq!(remote(&h, "a")["description"], "theirs");
}

#[tokio::test]
async fn an_edit_waiting_for_consent_survives_a_redecode() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    record(&h, &log, e, m, DeliveryState::Failed, "missing_scope");
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"));
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    goes_out(&h, &engine, e, m).await;
}

/// The write reached the provider, its answer was lost with the process.
#[tokio::test]
async fn a_sent_edit_survives_a_redecode() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    log.sent(&h);
    log.apply(&h);
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"));
    goes_out(&h, &engine, e, m).await;
}

#[tokio::test]
async fn an_uncertain_edit_survives_a_redecode() {
    let (h, e, rev, log) = described().await;
    let m = projected(&h, &log, retitle(e, rev, "mine")).await;
    log.sent(&h);
    log.apply(&h);
    record(&h, &log, e, m, DeliveryState::Uncertain, "ambiguous");
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    engine.deliver(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "TEXT"));
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain], "still the application's to settle");
}

#[tokio::test]
async fn a_waiting_delete_survives_a_redecode() {
    let (h, e, rev, log) = described().await;
    let delete = Proposal {
        entity: e,
        kind: EntityKind::Event,
        op: MutationOp::Delete,
        base_rev: Some(rev),
        patch: patch(json!({})),
    };
    let m = projected(&h, &log, delete).await;
    let journal = h.journal().len();
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    assert!(stored(&h, e).tombstone);
    assert!(starts(&h).is_empty(), "a deleted event has no occurrence");
    assert_eq!(h.journal().len(), journal, "nothing changed for a reader");
    engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert!(h.fake.object(&cal("cal1"), &RemoteKey("a".into())).is_none());
}

/// A field an earlier merge gave to the provider stays theirs: the re-decode
/// does not bring our losing value back.
#[tokio::test]
async fn a_lost_field_stays_theirs_through_a_redecode() {
    let (h, e, rev, log) = described().await;
    let both = update(e, rev, json!({"title": "mine", "description": "ours"}));
    let m = projected(&h, &log, both).await;
    change_remote(&h, "a", "v2", |d| d["description"] = json!("theirs"));
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "theirs"));
    let lost = h.store().conflicts(e).unwrap().len();
    assert_eq!(lost, 1);
    let engine = upgraded(&h, &log);
    engine.redecode(TENANT).await.unwrap();
    assert_eq!(texts(&h, e), pair("mine", "THEIRS"));
    engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "mine");
    assert_eq!(remote(&h, "a")["description"], "theirs");
    assert_eq!(h.store().conflicts(e).unwrap().len(), lost);
}
