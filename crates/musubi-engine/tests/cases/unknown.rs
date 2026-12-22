// A create whose answer was lost, at a provider that names objects itself and
// finds them by content (Google Tasks), while objects nobody can place
// appeared in the collection (docs/plan/phase3.md 5.3, R6). Uses the
// delivering engine of `k7.rs` and `LostCreate` of `s3.rs`.

/// One pass of the delivery worker, past every delay after a failure.
async fn pass(h: &H) {
    h.advance(Duration::from_secs(30));
    h.engine.deliver(TENANT).await.unwrap();
}

/// The provider's next poll comes in.
async fn poll(h: &H) {
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
}

fn asked(h: &H, m: Pos) -> Vec<String> {
    assert_eq!(states(h, m), vec![DeliveryState::Uncertain]);
    let d = h.store().deliveries_of(m).unwrap();
    musubi_engine::candidates(d[0].outcome.as_deref())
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
        .map(|k| remote(h, &k.0)["title"].as_str().unwrap().to_owned())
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
    assert_eq!(asked(&c.h, c.m), [c.key.0.clone()]);
    assert_eq!(adopt(&c.h, c.m, &c.key.0).await, Resolved::Done);
    pass(&c.h).await;
    poll(&c.h).await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(titles(&c.h), ["edited there"], "one object, the edit kept");
    assert_eq!(at(&c.h, &c.key.0), (c.id, "edited there".into()));
    assert!(stored(&c.h, c.echo).tombstone);
}
