// What a codec cannot store (docs/plan/phase3.md 5.4), as accept and delivery
// judge it: only what a mutation changes, and each mutation by itself.

use musubi_engine::WriteFn;

fn canonical() -> WriteFn {
    WriteFn::of::<Event, CanonicalCodec>()
}

/// An engine over the stores of `h` that writes events by `wf`, as after an
/// upgrade of the codec.
fn upgrade(h: &mut H, log: &Log, wf: WriteFn) {
    let codecs = Codecs {
        event: Some(DecodeFn::of::<CanonicalCodec>()),
        event_write: Some(wf),
        ..Codecs::default()
    };
    h.engine = h.engine_codecs(h.vault.clone(), codecs);
    h.engine.record_log(records(log, h));
}

/// The provider has no descriptions: the projection drops them, the codec
/// writes none, and refuses nothing.
fn no_description() -> WriteFn {
    WriteFn {
        encode: |base, patch| {
            let mut patch = patch.clone();
            patch.remove("description");
            (canonical().encode)(base, &patch)
        },
        project: |v| {
            let mut v = v.clone();
            v.as_object_mut()?.remove("description");
            Some(v)
        },
    }
}

fn edit(entity: EntityId, base: u64, v: serde_json::Value) -> Proposal {
    let patch = patch(v);
    Proposal { patch, ..retitle(entity, base, "") }
}

fn description(v: &EntityView) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(v.canonical.as_ref()?.get()).unwrap();
    doc["description"].as_str().map(str::to_owned)
}

/// The fields a refusal of `p` names.
async fn refusal(h: &H, log: &Log, p: Proposal) -> Vec<String> {
    let before = log.0.lock().unwrap().len();
    let r = h.engine.accept(TENANT, p, log.submit()).await;
    assert_eq!(log.0.lock().unwrap().len(), before, "a refusal logs nothing");
    match r {
        Err(EngineError::Mutation(MutationError::UnsupportedField { fields })) => fields,
        r => panic!("not refused: {r:?}"),
    }
}

/// An entity whose description an older codec dropped without a word: the
/// entity has it, the provider does not.
async fn lost_before() -> (H, EntityId, Log) {
    let (mut h, e, rev, log) = delivering().await;
    let silent = WriteFn {
        encode: |base, patch| {
            let mut patch = patch.clone();
            patch.remove("description");
            (canonical().encode)(base, &patch)
        },
        project: canonical().project,
    };
    upgrade(&mut h, &log, silent);
    let doc = json!({ "title": "t1", "description": "old" });
    let m = projected(&h, &log, edit(e, rev, doc)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(description(&stored(&h, e)).as_deref(), Some("old"));
    assert_eq!(remote(&h, "a").get("description"), None);
    upgrade(&mut h, &log, no_description());
    (h, e, log)
}

#[tokio::test]
async fn a_value_lost_before_may_be_repeated() {
    let (mut h, e, log) = lost_before().await;
    let rev = stored(&h, e).rev;
    let same = json!({ "title": "t2", "description": "old" });
    let m = projected(&h, &log, edit(e, rev, same)).await;
    // Delivery reads from the record what of the patch is an edit.
    upgrade(&mut h, &log, no_description());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "t2");

    let rev = stored(&h, e).rev;
    let nothing = json!({ "title": "t2", "description": "old" });
    let m = projected(&h, &log, edit(e, rev, nothing)).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);

    let rev = stored(&h, e).rev;
    let new = json!({ "title": "t3", "description": "new" });
    assert_eq!(refusal(&h, &log, edit(e, rev, new)).await, ["description"]);
}

/// What an older codec lost, this one refuses to write. No edit asks for it,
/// so it stays out of the write.
#[tokio::test]
async fn an_old_loss_refuses_no_other_edit() {
    let (mut h, e, log) = lost_before().await;
    let refusing = WriteFn {
        encode: |base, patch| {
            if !patch.contains_key("description") {
                return (canonical().encode)(base, patch);
            }
            let mut u = musubi_model::write::Unsupported::new("no descriptions");
            u.fields = vec!["description".into()];
            Err(u)
        },
        project: canonical().project,
    };
    upgrade(&mut h, &log, refusing);
    let rev = stored(&h, e).rev;
    let m = projected(&h, &log, edit(e, rev, json!({ "title": "t2" }))).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let doc = remote(&h, "a");
    assert_eq!((&doc["title"], doc.get("description")), (&json!("t2"), None));
    let rev = stored(&h, e).rev;
    let new = json!({ "description": "new" });
    assert_eq!(refusal(&h, &log, edit(e, rev, new)).await, ["description"]);
}

#[tokio::test]
async fn an_unstorable_mutation_fails_without_the_others() {
    let (mut h, e, rev, log) = delivering().await;
    let one = projected(&h, &log, retitle(e, rev, "kept")).await;
    let both = json!({ "description": "lost", "privacy": "private" });
    let two = projected(&h, &log, edit(e, rev + 1, both)).await;
    let three = projected(&h, &log, edit(e, rev + 2, json!({ "freeBusyStatus": "free" }))).await;
    upgrade(&mut h, &log, no_description());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, one), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, two), vec![DeliveryState::Failed], "as a whole");
    assert_eq!(states(&h, three), vec![DeliveryState::Synced]);
    assert_eq!(reason(&log, two).as_deref(), Some("unsupported"));
    let doc = remote(&h, "a");
    assert_eq!((&doc["title"], &doc["freeBusyStatus"]), (&json!("kept"), &json!("free")));
    assert_eq!((doc.get("description"), &doc["privacy"]), (None, &json!("public")));
    // The entity is what the provider has.
    let v = stored(&h, e);
    assert_eq!((title(&v).as_str(), description(&v)), ("kept", None));
    assert_eq!(delivery(&h, e), Delivery::Synced);
}

/// A mutation that repeats a value another one is still bringing would
/// bring it back when that one fails: it fails with it.
#[tokio::test]
async fn a_repeated_pending_value_fails_with_the_mutation_that_set_it() {
    let (mut h, e, rev, log) = delivering().await;
    let set = json!({ "description": "lost" });
    let one = projected(&h, &log, edit(e, rev, set)).await;
    let repeat = json!({ "description": "lost", "title": "t" });
    let two = projected(&h, &log, edit(e, rev + 1, repeat)).await;
    let three = projected(&h, &log, edit(e, rev + 2, json!({ "freeBusyStatus": "free" }))).await;
    upgrade(&mut h, &log, no_description());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, one), vec![DeliveryState::Failed]);
    assert_eq!(states(&h, two), vec![DeliveryState::Failed]);
    assert_eq!(states(&h, three), vec![DeliveryState::Synced]);
    let v = stored(&h, e);
    assert_eq!((title(&v).as_str(), description(&v)), ("", None));
}

/// The mutation `m` in the log as one accepted before mutations recorded
/// what they change.
fn unrecorded(log: &Log, m: Pos) {
    let mut l = log.0.lock().unwrap();
    let (_, cmd) = l.iter_mut().find(|(p, _)| *p == m).unwrap();
    let mut body = AcceptBody::decode(&cmd.body).unwrap();
    body.edits = None;
    cmd.body = body.encode().unwrap();
}

/// Of a whole document that waited for the upgrade nobody can say which
/// values it only repeats: what the provider cannot store stays out, the
/// rest goes. A later one that repeats the value is no wiser.
#[tokio::test]
async fn an_unrecorded_mutation_brings_what_can_be_stored() {
    let (mut h, e, log) = lost_before().await;
    let rev = stored(&h, e).rev;
    let whole = |title: &str| json!({ "title": title, "description": "old" });
    let accept = async |rev, doc| {
        let p = edit(e, rev, doc);
        h.engine.accept(TENANT, p, log.submit()).await.unwrap().pos
    };
    let one = accept(rev, whole("t2")).await;
    unrecorded(&log, one);
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    upgrade(&mut h, &log, no_description());
    let two = projected(&h, &log, edit(e, rev + 1, whole("t3"))).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, one), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, two), vec![DeliveryState::Synced]);
    let doc = remote(&h, "a");
    assert_eq!((&doc["title"], doc.get("description")), (&json!("t3"), None));
}

/// One that would bring nothing but the value must not end synced.
#[tokio::test]
async fn an_unrecorded_mutation_of_an_unstorable_value_fails() {
    let (mut h, e, rev, log) = delivering().await;
    let p = edit(e, rev, json!({ "description": "lost" }));
    let m = h.engine.accept(TENANT, p, log.submit()).await.unwrap().pos;
    unrecorded(&log, m);
    log.apply(&h);
    h.engine.project(TENANT).await.unwrap();
    upgrade(&mut h, &log, no_description());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Failed]);
    assert_eq!(description(&stored(&h, e)), None);
}

/// The provider has one guest, under a key of its own and without a name, and
/// no description of the event.
fn one_guest(v: &serde_json::Value) -> Option<serde_json::Value> {
    let mut v = v.clone();
    let doc = v.as_object_mut()?;
    doc.remove("description");
    if let Some(guests) = doc.get_mut("participants").and_then(|p| p.as_object_mut())
        && let Some(mut guest) = guests.remove("ours").or_else(|| guests.remove("theirs"))
    {
        guest.as_object_mut()?.remove("name");
        guests.clear();
        guests.insert("theirs".into(), guest);
    }
    Some(v)
}

/// Writes what [`one_guest`] leaves; if `STRICT`, the name is refused.
fn write_guest<const STRICT: bool>(
    base: Option<&Raw>,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<Raw, musubi_model::write::Unsupported> {
    let mut raw = (canonical().encode)(base, patch)?;
    let v: serde_json::Value = serde_json::from_slice(&raw.body).unwrap();
    if STRICT && v.pointer("/participants/ours/name").is_some() {
        let mut u = musubi_model::write::Unsupported::new("no name of a guest");
        u.fields = vec!["participants/ours/name".into()];
        return Err(u);
    }
    raw.body = serde_json::to_vec(&one_guest(&v).unwrap()).unwrap();
    Ok(raw)
}

/// An old loss beside a value that such a mutation only repeats is nothing it
/// brings: with an unstorable one it fails, unless it changes the value.
#[tokio::test]
async fn an_unrecorded_mutation_brings_no_old_loss() {
    for (reply, state) in [(false, DeliveryState::Failed), (true, DeliveryState::Synced)] {
        // Or no event could get a guest.
        let invites = |f: FakeProvider| {
            let mut d = musubi_model::Provider::descriptor(&f);
            d.scheduling.mode = musubi_model::capability::SchedulingMode::ProviderSide;
            f.with_descriptor(d)
        };
        let mut h = H::build(|_| {}, invites);
        h.put_at("a", 1);
        h.connect_and_sync().await;
        let (e, log) = (h.entity_of("cal1", "a"), Log::default());
        let rev = stored(&h, e).rev;
        let older = WriteFn { encode: write_guest::<false>, project: canonical().project };
        upgrade(&mut h, &log, older);
        let guest = json!({ "name": "Ann", "roles": { "attendee": true } });
        let made = edit(e, rev, json!({ "participants": { "ours": guest } }));
        let made = projected(&h, &log, made).await;
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, made), vec![DeliveryState::Synced]);
        let there = |h: &H| {
            let guest = remote(h, "a")["participants"]["theirs"].clone();
            (guest.get("name").cloned(), guest["expectReply"].clone())
        };
        assert_eq!(there(&h), (None, json!(false)));

        let rev = stored(&h, e).rev;
        let p = json!({ "participants/ours/expectReply": reply, "description": "lost" });
        let p = edit(e, rev, p);
        let m = h.engine.accept(TENANT, p, log.submit()).await.unwrap().pos;
        unrecorded(&log, m);
        log.apply(&h);
        h.engine.project(TENANT).await.unwrap();
        let strict = WriteFn { encode: write_guest::<true>, project: one_guest };
        upgrade(&mut h, &log, strict);
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![state], "expectReply {reply}");
        assert_eq!(there(&h), (None, json!(reply)));
    }
}

/// A series can have hundreds of exceptions: a mutation that concerns none is
/// checked without them, here by a codec that takes none.
#[tokio::test]
async fn a_change_of_the_series_alone_leaves_its_exceptions_unread() {
    let mut h = H::new();
    let series = ev(json!({
        "uid": "a", "title": "t", "start": "2026-03-02T10:00:00", "duration": "PT1H",
        "timeZone": "Etc/UTC", "recurrenceRules": ["FREQ=DAILY"],
        "recurrenceOverrides": { "2026-03-03T10:00:00": { "title": "x" } },
    }));
    h.put("cal1", "a", "v1", &series, None);
    h.connect_and_sync().await;
    let (e, log) = (h.entity_of("cal1", "a"), Log::default());
    let without = |raw: &Raw, _: &std::collections::BTreeSet<_>| {
        let mut v: serde_json::Value = serde_json::from_slice(&raw.body).ok()?;
        v.as_object_mut()?.remove("recurrenceOverrides");
        Some(Raw { media_type: raw.media_type, body: serde_json::to_vec(&v).ok()? })
    };
    let codecs = |h: &mut H, excerpt| {
        let project = |v: &serde_json::Value| {
            v.get("recurrenceOverrides").is_none().then(|| v.clone())
        };
        let codecs = Codecs {
            event: Some(DecodeFn::of::<CanonicalCodec>()),
            event_write: Some(WriteFn { encode: canonical().encode, project }),
            excerpt,
            ..Codecs::default()
        };
        h.engine = h.engine_codecs(h.vault.clone(), codecs);
        h.engine.record_log(records(&log, h));
        stored(h, e).rev
    };
    // A codec that cannot tell them apart is given all of it.
    let rev = codecs(&mut h, None);
    let title = || json!({ "title": "t2" });
    assert_eq!(refusal(&h, &log, edit(e, rev, title())).await, ["title"]);
    codecs(&mut h, Some(without));
    let one = json!({ "recurrenceOverrides/2026-03-03T10:00:00/title": "y" });
    let named = refusal(&h, &log, edit(e, rev, one)).await;
    assert_eq!(named, ["recurrenceOverrides/2026-03-03T10:00:00/title"]);
    // Its keys follow the times of the series.
    let moved = json!({ "start": "2026-03-02T11:00:00" });
    refusal(&h, &log, edit(e, rev, moved)).await;
    h.engine.accept(TENANT, edit(e, rev, title()), log.submit()).await.unwrap();
}

/// A codec that refuses a write without naming a field: the edits are named,
/// not all that the patch repeats.
#[tokio::test]
async fn a_refusal_names_the_edits() {
    let (mut h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, edit(e, rev, json!({ "description": "d" }))).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let refusing = WriteFn {
        encode: |_, _| Err(musubi_model::write::Unsupported::new("no")),
        project: canonical().project,
    };
    upgrade(&mut h, &log, refusing);
    let rev = stored(&h, e).rev;
    let p = json!({ "title": "t", "description": "d" });
    assert_eq!(refusal(&h, &log, edit(e, rev, p)).await, ["title"]);
}

/// Where [`waits_once`] waits: it tells that it was reached, then waits.
static GATE: Mutex<
    Option<(tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>,
> = Mutex::new(None);

/// Projects everything; the first call after the gate is set waits there.
fn waits_once(v: &serde_json::Value) -> Option<serde_json::Value> {
    let gate = GATE.lock().unwrap().take();
    if let Some((reached, go)) = gate {
        reached.send(()).unwrap();
        go.recv().unwrap();
    }
    Some(v.clone())
}

/// The check holds up no other accept, and what it checked is accepted only
/// if the entity is still the same.
#[tokio::test]
async fn an_accept_during_the_check_of_another_passes_and_makes_it_stale() {
    let (mut h, e, rev, log) = delivering().await;
    let waiting = WriteFn { encode: canonical().encode, project: waits_once };
    upgrade(&mut h, &log, waiting);
    let (reached, at_gate) = tokio::sync::oneshot::channel();
    let (go, gate) = std::sync::mpsc::channel();
    *GATE.lock().unwrap() = Some((reached, gate));
    let (engine, submit) = (h.engine.clone(), log.submit());
    let slow =
        tokio::spawn(async move { engine.accept(TENANT, retitle(e, rev, "slow"), submit).await });
    at_gate.await.unwrap();
    let fast = h.engine.accept(TENANT, retitle(e, rev, "fast"), log.submit()).await.unwrap();
    assert_eq!(fast.rev, Some(rev + 1));
    go.send(()).unwrap();
    let slow = slow.await.unwrap();
    assert!(
        matches!(
            slow,
            Err(EngineError::Mutation(MutationError::StaleRevision { current })) if current == rev + 1
        ),
        "{slow:?}"
    );
    assert_eq!(log.0.lock().unwrap().len(), 1);
}
