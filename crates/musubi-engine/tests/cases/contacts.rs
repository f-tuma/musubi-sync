// Contact deliveries. A provider that needs contacts written one at a time
// grants turns (`musubi-google`): a delivery that waits for its own is not
// recorded as sent and holds no request slot of the account.

/// A contact codec whose raw body is the canonical card as JSON.
struct ContactJson;

impl Codec<musubi_model::Contact> for ContactJson {
    const MAPPING_VERSION: u32 = 1;

    fn decode(raw: &Raw) -> Decoded<musubi_model::ContactCard> {
        match serde_json::from_slice(&raw.body) {
            Ok(c) => Decoded::Canonical(c),
            Err(e) => Decoded::Unsupported {
                reason: e.to_string(),
            },
        }
    }
}

impl musubi_model::write::CodecWrite<musubi_model::Contact> for ContactJson {
    fn encode(
        base: Option<&Raw>,
        patch: &musubi_model::write::ContactPatch,
    ) -> Result<Raw, musubi_model::write::Unsupported> {
        let mut doc = base.map_or(json!({}), |b| serde_json::from_slice(&b.body).unwrap());
        musubi_model::patch::apply(&mut doc, &patch.0)?;
        Ok(Raw {
            media_type: musubi_model::remote::MediaType::Json,
            body: serde_json::to_vec(&doc).unwrap(),
        })
    }

    fn project(canonical: &musubi_model::ContactCard) -> musubi_model::ContactCard {
        canonical.clone()
    }

    fn lift(
        base: &musubi_model::ContactCard,
        current: &Raw,
    ) -> Result<musubi_model::write::ContactPatch, musubi_model::write::Unsupported> {
        let base = patch(serde_json::to_value(base).unwrap());
        let current = patch(serde_json::from_slice(&current.body).unwrap());
        Ok(musubi_model::write::ContactPatch(musubi_model::patch::diff(
            &base, &current,
        )))
    }
}

/// A synced account that allows three requests at once, with the contacts
/// `keys` in the address book `people`, delivered in `turns`.
async fn address_book(keys: &[&str], turns: Option<musubi_engine::TurnFn>) -> H {
    let mut h = H::build(
        |_| {},
        |f| {
            let mut d = musubi_model::Provider::descriptor(&f);
            d.limits.max_concurrency_per_account = Some(3);
            d.kinds.push(KindCapabilities::new(
                EntityKind::Contact,
                DeltaSupport::CtagEtag,
                PushSupport::None,
            ));
            f.with_descriptor(d)
        },
    );
    h.fake.add_collection(RemoteCollection::new(
        cal("people"),
        EntityKind::Contact,
        "people",
        Access::Owner,
    ));
    for key in keys {
        let raw = Raw {
            media_type: musubi_model::remote::MediaType::Json,
            body: serde_json::to_vec(&json!({ "uid": key, "nicknames": ["old"] })).unwrap(),
        };
        let object = musubi_model::RemoteObject::new(
            RemoteKey((*key).into()),
            EntityKind::Contact,
            musubi_model::Validator("v1".into()),
            raw,
        );
        h.fake.put(&cal("people"), FakeObject { object, span: None });
    }
    let mut providers = Providers::new().with(
        Arc::new(h.fake.clone()),
        Codecs {
            event: Some(DecodeFn::of::<CanonicalCodec>()),
            contact: Some(DecodeFn::of::<ContactJson>()),
            contact_write: Some(musubi_engine::WriteFn::of::<
                musubi_model::Contact,
                ContactJson,
            >()),
            ..Codecs::default()
        },
    );
    if let Some(turns) = turns {
        providers = providers.with_turns(h.provider.clone(), turns);
    }
    h.engine = h.engine_providers(h.vault.clone(), providers);
    h.connect_and_sync().await;
    h
}

/// Turns that are the lock of `user`; counts in `asked` who asked for one.
fn turns_of(user: &Arc<tokio::sync::Mutex<()>>, asked: &Arc<AtomicU64>) -> musubi_engine::TurnFn {
    let (user, asked) = (user.clone(), asked.clone());
    Arc::new(move |_, kind| {
        assert_eq!(kind, EntityKind::Contact);
        let user = user.clone();
        asked.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move { Ok(Some(Box::new(user.lock_owned().await) as musubi_engine::Turn)) })
    })
}

/// An edit of each contact of `keys`, due for delivery.
async fn renamed(h: &H, keys: &[&str]) -> Vec<Pos> {
    let log = Log::default();
    h.engine.record_log(records(&log, h));
    let mut edits = Vec::new();
    for key in keys {
        let e = h.entity_of("people", key);
        let rename = Proposal {
            entity: e,
            kind: EntityKind::Contact,
            op: MutationOp::Update,
            base_rev: Some(stored(h, e).rev),
            patch: patch(json!({ "nicknames": ["new"] })),
        };
        edits.push(projected(h, &log, rename).await);
    }
    edits
}

/// The nickname each contact of `keys` has at the provider.
fn nicknames(h: &H, keys: &[&str]) -> Vec<String> {
    let of = |key: &&str| {
        let o = h.fake.object(&cal("people"), &RemoteKey((*key).into())).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&o.raw.body).unwrap();
        doc["nicknames"][0].as_str().unwrap().to_owned()
    };
    keys.iter().map(of).collect()
}

#[tokio::test]
async fn contact_deliveries_leave_the_account_a_slot_to_read() {
    const LIMIT: Duration = Duration::from_secs(20);
    let h = address_book(&["a", "b"], None).await;
    renamed(&h, &["a", "b"]).await;
    h.fake.hold(Op::Apply);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    // Neither delivery waits for the other in the engine.
    tokio::time::timeout(LIMIT, h.fake.reached(Op::Apply, 2))
        .await
        .expect("both writes are at the provider");

    // Both are still held: the account's third request reads.
    let deltas = h.fake.calls().deltas;
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    tokio::time::timeout(LIMIT, h.engine.run_until_idle())
        .await
        .expect("the sync ends beside the held writes")
        .unwrap();
    assert!(h.fake.calls().deltas > deltas, "the account was read");
    assert!(!run.is_finished(), "the writes are still held");

    h.fake.release(Op::Apply);
    run.await.unwrap().unwrap();
    assert_eq!(nicknames(&h, &["a", "b"]), ["new", "new"]);
}

/// Another account of the same user has its turn meanwhile.
#[tokio::test]
async fn a_contact_that_waits_for_its_turn_is_not_sent_and_holds_no_slot() {
    const LIMIT: Duration = Duration::from_secs(20);
    // As many as the account may have requests at once.
    let keys = ["a", "b", "c"];
    let (user, asked) = (Arc::new(tokio::sync::Mutex::new(())), Arc::new(AtomicU64::new(0)));
    let h = address_book(&keys, Some(turns_of(&user, &asked))).await;
    let edits = renamed(&h, &keys).await;
    let other = user.clone().lock_owned().await;
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    until(|| asked.load(Ordering::Relaxed) == 3).await;

    let (queued, deltas) = (h.clock_now(), h.fake.calls().deltas);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    tokio::time::timeout(LIMIT, h.engine.run_until_idle())
        .await
        .expect("the sync ends beside the waiting writes")
        .unwrap();
    assert!(h.fake.calls().deltas > deltas, "the account was read");
    for m in &edits {
        assert_eq!(states(&h, *m), [DeliveryState::Pending]);
    }

    // `locate` counts from when a write went out, not from when it queued.
    h.fake.hold(Op::Apply);
    drop(other);
    tokio::time::timeout(LIMIT, h.fake.reached(Op::Apply, 1))
        .await
        .expect("the first write goes out");
    let mut due = h.store().due_deliveries(10).unwrap();
    due.retain(|d| d.state == DeliveryState::Sent);
    assert_eq!(due.len(), 1, "one has its turn");
    assert!(due[0].sent_at > Some(queued), "{:?}, queued at {queued}", due[0].sent_at);
    h.fake.release(Op::Apply);
    run.await.unwrap().unwrap();
    assert_eq!(nicknames(&h, &keys), ["new"; 3]);
}

/// The account is being removed, or needs a new sign-in, once the turn comes.
#[tokio::test]
async fn a_contact_whose_account_changed_while_it_waited_is_not_sent() {
    for (state, left) in [
        (AccountState::Removing, DeliveryState::Pending),
        (AccountState::ReauthRequired, DeliveryState::Failed),
    ] {
        let (user, asked) = (Arc::new(tokio::sync::Mutex::new(())), Arc::new(AtomicU64::new(0)));
        let h = address_book(&["a"], Some(turns_of(&user, &asked))).await;
        let edits = renamed(&h, &["a"]).await;
        let other = user.clone().lock_owned().await;
        let engine = h.engine.clone();
        let run = tokio::spawn(async move { engine.deliver(TENANT).await });
        until(|| asked.load(Ordering::Relaxed) == 1).await;
        h.control.set_account_state(ACCOUNT, state).unwrap();
        drop(other);
        run.await.unwrap().unwrap();
        assert_eq!(h.fake.calls().apply, 0, "{state:?}");
        assert_eq!(states(&h, edits[0]), [left], "{state:?}");
    }
}

#[tokio::test]
async fn a_contact_behind_a_rate_limited_one_waits_too() {
    let h = address_book(&["a", "b"], Some(turns_of(&Arc::default(), &Arc::default()))).await;
    renamed(&h, &["a", "b"]).await;
    let retry_after = Some(Duration::from_secs(60));
    h.fake.fail(Op::Apply, SyncError::RateLimited { retry_after });
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "sent into `Retry-After`");
    h.advance(Duration::from_secs(60));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(nicknames(&h, &["a", "b"]), ["new", "new"]);
}

#[tokio::test]
async fn a_contact_that_gets_no_turn_is_not_sent_and_tried_again() {
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let turns: musubi_engine::TurnFn = {
        let refuse = refuse.clone();
        Arc::new(move |_, _| {
            let refused = refuse.load(Ordering::Relaxed);
            Box::pin(async move {
                match refused {
                    true => Err(SyncError::Transient("no user".into())),
                    false => Ok(None),
                }
            })
        })
    };
    let h = address_book(&["a"], Some(turns)).await;
    let edits = renamed(&h, &["a"]).await;
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, edits[0]), [DeliveryState::Pending]);
    assert_eq!(h.fake.calls().apply, 0);
    refuse.store(false, Ordering::Relaxed);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, edits[0]), [DeliveryState::Synced]);
}

/// A write already at the provider is answered before its account goes:
/// the account stays `Removing` meanwhile, and the delivery ends `synced`.
#[tokio::test]
async fn a_removal_waits_for_a_write_at_the_provider() {
    const LIMIT: Duration = Duration::from_secs(20);
    let h = address_book(&["a"], None).await;
    let edits = renamed(&h, &["a"]).await;
    h.fake.hold(Op::Apply);
    let engine = h.engine.clone();
    let run = tokio::spawn(async move { engine.deliver(TENANT).await });
    tokio::time::timeout(LIMIT, h.fake.reached(Op::Apply, 1))
        .await
        .expect("the write is at the provider");

    let engine = h.engine.clone();
    let remove = tokio::spawn(async move { engine.remove_account(ACCOUNT).await });
    until(|| h.state() == Some(AccountState::Removing)).await;
    idle_for(Duration::from_secs(60)).await;
    assert!(!remove.is_finished(), "the removal waits for the write");
    assert_eq!(h.state(), Some(AccountState::Removing));

    h.fake.release(Op::Apply);
    run.await.unwrap().unwrap();
    remove.await.unwrap().unwrap();
    assert_eq!(h.state(), None);
    assert_eq!(h.fake.calls().apply, 1);
    assert_eq!(states(&h, edits[0]), [DeliveryState::Synced]);
}

/// A delivery that comes due once its account is `Removing` is not sent.
#[tokio::test]
async fn a_delivery_of_an_account_being_removed_is_not_sent() {
    let h = address_book(&["a"], None).await;
    let edits = renamed(&h, &["a"]).await;
    h.control
        .set_account_state(ACCOUNT, AccountState::Removing)
        .unwrap();
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 0);
    assert_eq!(states(&h, edits[0]), [DeliveryState::Failed]);
}
