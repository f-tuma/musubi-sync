//! `GET /v1/items?collection`: a collection's items, paged by key.

mod common;

use common::{Node, event, page};
use musubi_model::{AccountId, RemoteKey, Storage, TenantStore};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn items_of_one_collection_page_by_key() {
    let n = Node::start().await;
    let a = n.tenant().await;
    let (read, _) = n.key(a, "read").await;
    let acc = AccountId::from_u128(1);
    let (cal, _) = n.write(
        a,
        acc,
        "cal",
        vec![
            event("k3", "1", 1),
            event("k1", "1", 2),
            event("k2", "2", 3),
            event("k4", "1", 4),
        ],
    );
    // Deleted at the provider: listed as a tombstone.
    let mut gone = page(cal, Vec::new());
    gone.removals = vec![RemoteKey("k4".into())];
    n.app
        .storage()
        .open(a)
        .expect("tenant")
        .apply_page(&gone)
        .expect("removal");
    let (other, _) = n.write(a, acc, "other", vec![event("x1", "1", 4)]);

    let (s, whole) = n.get(&format!("/v1/items?collection={cal}"), &read).await;
    assert_eq!(s, 200, "{whole}");
    assert_eq!(whole["next"], Value::Null, "a short page ends the listing");
    let first = &whole["items"][0];
    assert_eq!(first["key"], "k1");
    assert_eq!(first["collection"], json!(cal));
    assert_eq!(first["validator"], "k1@1");
    assert_eq!(first["tombstone"], false);
    assert!(first.get("raw").is_none(), "{first}");
    // Each entry is what GET /v1/items/{id} answers.
    let id = first["id"].as_str().expect("id");
    let (s, single) = n.get(&format!("/v1/items/{id}"), &read).await;
    assert_eq!(s, 200, "{single}");
    assert_eq!(*first, single);

    let mut keys = Vec::new();
    let mut after = String::new();
    loop {
        let (s, v) = n
            .get(&format!("/v1/items?collection={cal}&limit=2{after}"), &read)
            .await;
        assert_eq!(s, 200, "{v}");
        let page = v["items"].as_array().expect("items");
        keys.extend(
            page.iter()
                .map(|i| i["key"].as_str().expect("key").to_owned()),
        );
        match v["next"].as_str() {
            Some(next) => after = format!("&after={next}"),
            None => break,
        }
    }
    assert_eq!(
        keys,
        ["k1", "k2", "k3", "k4"],
        "every item once, in key order"
    );
    assert_eq!(whole["items"][3]["tombstone"], true, "{whole}");

    // Without `limit` a page holds 100 items.
    let many: Vec<_> = (0..101)
        .map(|i| event(&format!("m{i:03}"), "1", 1))
        .collect();
    let (big, _) = n.write(a, acc, "big", many);
    let (s, v) = n.get(&format!("/v1/items?collection={big}"), &read).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(100));
    let next = v["next"].as_str().expect("a full page continues");
    let (s, v) = n
        .get(&format!("/v1/items?collection={big}&after={next}"), &read)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(v["items"][0]["key"], "m100");
    assert_eq!(v["next"], Value::Null);

    let (s, v) = n.get(&format!("/v1/items?collection={other}"), &read).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v["items"][0]["key"], "x1");

    let unknown = musubi_model::CollectionId::from_u128(99);
    let (s, v) = n
        .get(&format!("/v1/items?collection={unknown}"), &read)
        .await;
    assert_eq!(s, 404, "{v}");
    for bad in [
        "".to_owned(),
        "?collection=not-an-id".to_owned(),
        format!("?collection={cal}&after=%25%25"),
        format!("?collection={cal}&after=_w"),
        format!("?collection={cal}&limit=0"),
        format!("?collection={cal}&limit=1001"),
    ] {
        let (s, v) = n.get(&format!("/v1/items{bad}"), &read).await;
        assert_eq!(s, 400, "{bad}: {v}");
        assert!(v.get("items").is_none(), "{bad}: {v}");
    }
}
