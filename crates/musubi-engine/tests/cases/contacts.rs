// Contact deliveries. A provider that needs contacts written one at a time
// serialises them itself (`musubi-google`): the engine holds no request slot
// of the account for a delivery that waits.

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
/// `keys` in the address book `people`.
async fn address_book(keys: &[&str]) -> H {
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
    h.engine = h.engine_codecs(
        h.vault.clone(),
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
    h.connect_and_sync().await;
    h
}

#[tokio::test]
async fn contact_deliveries_leave_the_account_a_slot_to_read() {
    const LIMIT: Duration = Duration::from_secs(20);
    let h = address_book(&["a", "b"]).await;
    let log = Log::default();
    h.engine.record_log(records(&log, &h));
    for key in ["a", "b"] {
        let e = h.entity_of("people", key);
        let rename = Proposal {
            entity: e,
            kind: EntityKind::Contact,
            op: MutationOp::Update,
            base_rev: Some(stored(&h, e).rev),
            patch: patch(json!({ "nicknames": ["new"] })),
        };
        projected(&h, &log, rename).await;
    }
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
    for key in ["a", "b"] {
        let o = h.fake.object(&cal("people"), &RemoteKey(key.into())).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&o.raw.body).unwrap();
        assert_eq!(doc["nicknames"], json!(["new"]));
    }
}
