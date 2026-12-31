//! A creation of a tenant that can be repeated after a lost answer
//! (`reference`, contract v0.2) and the list of tenants.

mod common;

use common::{ADMIN_KEY, Node};
use serde_json::{Value, json};

const REF: &str = "ref_7Qm2x9-KfT4bZ1cV";
const PATH: &str = "/v1/admin/tenants";

async fn create(n: &Node, body: Value) -> (u16, Value) {
    n.call("POST", PATH, Some(ADMIN_KEY), Some(body)).await
}

async fn listed(n: &Node, query: &str) -> Value {
    let (s, v) = n.get(&format!("{PATH}{query}"), ADMIN_KEY).await;
    assert_eq!(s, 200, "{v}");
    v
}

#[tokio::test]
async fn a_repeat_gives_the_same_tenant_and_a_key_that_works() {
    let n = Node::start().await;
    let body = json!({ "reference": REF, "scope": "admin" });
    let (s, first) = create(&n, body.clone()).await;
    assert_eq!((s, &first["reference"]), (201, &json!(REF)), "{first}");
    // The first answer was lost, then another one arrived and was used.
    let (_, used) = create(&n, body.clone()).await;
    let key = |v: &Value| v["key"]["key"].as_str().expect("a key").to_owned();
    let status = async |v: &Value| n.get("/v1/collections", &key(v)).await.0;
    assert_eq!((status(&first).await, status(&used).await), (401, 200));
    let (s, again) = create(&n, body).await;
    assert_eq!((s, &again["id"]), (200, &first["id"]), "{again}");
    assert_eq!((status(&used).await, status(&again).await), (200, 200));

    // Without `scope` no key is made, without a body the answer is that of v0.1.
    let (s, v) = create(&n, json!({ "reference": REF })).await;
    assert_eq!(
        (s, v),
        (200, json!({ "id": first["id"], "reference": REF }))
    );
    let (s, v) = n.call("POST", PATH, Some(ADMIN_KEY), None).await;
    assert_eq!((s, v.as_object().map(|o| o.len())), (201, Some(1)), "{v}");
    let all = listed(&n, "").await;
    let refs: Vec<&Value> = all["tenants"].as_array().expect("tenants").iter().collect();
    assert_eq!(refs.len(), 2);
    assert!(refs.contains(&&json!({ "id": first["id"], "reference": REF })));
    assert!(refs.contains(&&json!({ "id": v["id"], "reference": null })));

    let one = listed(&n, "?limit=1").await;
    let next = one["next"].as_str().expect("next");
    let rest = listed(&n, &format!("?limit=10&after={next}")).await;
    assert_eq!(rest["next"], Value::Null);
    assert_eq!(rest["tenants"][0], all["tenants"][1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_at_once_make_one_tenant() {
    let n = Node::start().await;
    let body = || json!({ "reference": REF, "scope": "read" });
    let (a, b, c, d) = tokio::join!(
        create(&n, body()),
        create(&n, body()),
        create(&n, body()),
        create(&n, body())
    );
    let all = [a, b, c, d];
    assert_eq!(all.iter().filter(|(s, _)| *s == 201).count(), 1, "{all:?}");
    assert!(
        all.iter()
            .all(|(s, v)| *s < 300 && v["id"] == all[0].1["id"])
    );
    let tenants = listed(&n, "").await;
    assert_eq!(tenants["tenants"].as_array().map(Vec::len), Some(1));
    // The losers leave no data behind.
    assert_eq!(n.app.tenants().expect("tenants").len(), 1);
}

#[tokio::test]
async fn a_reference_is_random_text_and_free_after_the_deletion() {
    let n = Node::start().await;
    for bad in ["short", "someone@example.org-address", &"x".repeat(129)] {
        let (s, v) = create(&n, json!({ "reference": bad })).await;
        assert_eq!((s, &v["error"]), (400, &json!("bad_request")), "{v}");
        assert!(!v.to_string().contains(bad));
    }
    assert_eq!(create(&n, json!({ "id": "x" })).await.0, 400);
    assert_eq!(listed(&n, "").await["tenants"], json!([]));

    let (_, first) = create(&n, json!({ "reference": REF })).await;
    let path = format!("{PATH}/{}", first["id"].as_str().expect("id"));
    let (s, _) = n.call("DELETE", &path, Some(ADMIN_KEY), None).await;
    assert_eq!(s, 204);
    let (s, second) = create(&n, json!({ "reference": REF })).await;
    assert_eq!(s, 201, "{second}");
    assert_ne!(first["id"], second["id"]);
}
