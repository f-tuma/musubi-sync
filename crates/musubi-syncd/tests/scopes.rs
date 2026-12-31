//! `google.scopes`: the permissions the operator lets the node ask Google
//! for. The fake Google refuses a call its token's consent does not cover.

mod common;

use common::whole::World;
use common::{Node, until};
use musubi_syncd::App;
use musubi_syncd::config::Config;
use musubi_testkit::google::{self, FakeGoogle};
use serde_json::{Value, json};

/// What Musubi's Google project asks for.
const NARROW: [&str; 4] = [
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist",
    "https://www.googleapis.com/auth/calendar.calendars",
    "https://www.googleapis.com/auth/tasks",
];
const CONTACTS: &str = "https://www.googleapis.com/auth/contacts";

/// A node whose Google sign-in asks for [`NARROW`], over a Google user with
/// an event, a task list with a task, and a contact.
async fn narrow() -> (World, String) {
    let mut list = String::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let w = World::start_prepared(dir, google::Config::default(), &[], |g, c| {
        c["google"]["scopes"] = json!(NARROW);
        let when = |h: u32| json!({ "dateTime": format!("2026-12-01T{h}:00:00Z") });
        let event = json!({ "summary": "standup", "start": when(10), "end": when(11) });
        g.put_event(&g.primary(), event);
        list = g.put_task_list("todo");
        g.put_task(&list, json!({ "title": "pay rent" }));
        g.put_contact(json!({ "names": [{ "displayName": "Ada", "givenName": "Ada" }] }));
    })
    .await;
    (w, list)
}

async fn get(w: &World, path: &str) -> Value {
    let r = w.api.call("GET", path, Some(&w.read), None).await;
    let (s, v) = r.expect("request");
    assert_eq!(s, 200, "{path}: {v}");
    v
}

/// The account every collection of the tenant belongs to.
async fn account(w: &World) -> Value {
    let v = get(w, "/v1/collections").await;
    let all = v["collections"].as_array().expect("collections");
    let id = &all.first().expect("a collection")["account"];
    assert!(all.iter().all(|c| &c["account"] == id), "{v}");
    let id = id.as_str().expect("account");
    get(w, &format!("/v1/accounts/{id}")).await
}

/// The entities of `kind`, once there is one.
async fn entities(w: &World, kind: &str) -> Vec<Value> {
    let (path, list) = match kind {
        "event" => (
            "/v1/entities?kind=event&from=2026-12-01T00:00:00Z&to=2026-12-02T00:00:00Z".to_owned(),
            "occurrences",
        ),
        k => (format!("/v1/entities?kind={k}"), "entities"),
    };
    until(kind, async || {
        let v = get(w, &path).await;
        let found = v[list].as_array().expect(list).clone();
        (!found.is_empty()).then_some(found)
    })
    .await
}

/// `(kind, id)` of every collection; none may carry an error.
async fn collections(w: &World) -> Vec<(String, String)> {
    let v = get(w, "/v1/collections").await;
    let all = v["collections"].as_array().expect("collections");
    let text = |v: &Value| v.as_str().expect("text").to_owned();
    all.iter()
        .map(|c| {
            assert_eq!(c["error"], Value::Null, "{c}");
            (text(&c["remote"]["kind"]), text(&c["id"]))
        })
        .collect()
}

/// Sends a mutation and waits until Google has it.
async fn synced(w: &World, key: &str, body: Value) -> Value {
    let path = "/v1/mutations?wait=all&timeout_ms=20000";
    let key = [("Idempotency-Key", key)];
    let r = w
        .api
        .call_with("POST", path, Some(&w.admin), Some(body), &key);
    let (s, v) = r.await.expect("request");
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{key:?}: {v}");
    v
}

/// Creates, renames and deletes a `kind` of `patch` in its first collection.
async fn write(w: &World, kind: &str, patch: Value) {
    let cols = collections(w).await;
    let col = cols.iter().find(|(k, _)| k == kind).expect("collection");
    let v = synced(
        w,
        &format!("{kind}-create"),
        json!({ "op": "create", "kind": kind, "collection": col.1, "patch": patch }),
    )
    .await;
    let entity = v["entity"].clone();
    let path = format!("/v1/entities/{}", entity.as_str().expect("entity"));
    let mut steps = vec![("delete", None)];
    if patch.get("title").is_some() {
        steps.insert(0, ("update", Some(json!({ "title": "renamed" }))));
    }
    for (op, patch) in steps {
        let rev = get(w, &path).await["rev"].clone();
        let mut body = json!({ "op": op, "kind": kind, "entity": entity, "base_rev": rev });
        if let Some(p) = patch {
            body["patch"] = p;
        }
        synced(w, &format!("{kind}-{op}"), body).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn calendars_and_tasks_work_without_the_contacts_permission_until_it_is_added() {
    let (mut w, list) = narrow().await;
    let event = entities(&w, "event").await;
    let task = entities(&w, "task").await;
    let before = account(&w).await;
    assert_eq!(before["state"], "active", "{before}");
    assert_eq!(before["missing"], json!(["contact"]), "{before}");
    assert_eq!(before["error"], Value::Null, "{before}");
    let cols = collections(&w).await;
    assert!(cols.iter().all(|(k, _)| k != "contact"), "{cols:?}");

    let patch = json!({
        "uid": "lunch@musubi.test", "title": "lunch",
        "start": "2026-12-05T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
    });
    write(&w, "event", patch).await;
    let patch = json!({ "uid": "milk@musubi.test", "title": "buy milk" });
    write(&w, "task", patch).await;
    let gone = |v: &Value| v["status"] == "cancelled" || v["deleted"] == true;
    let events = w.fake.snapshot(&w.fake.primary());
    assert_eq!(events.values().filter(|e| gone(e)).count(), 1, "{events:?}");
    let tasks = w.fake.tasks(&list);
    assert_eq!(tasks.iter().filter(|t| gone(t)).count(), 1, "{tasks:?}");

    // The operator adds contacts; until the user consents nothing changes.
    w.configure(|c| {
        let scopes = c["google"]["scopes"].as_array_mut().expect("scopes");
        scopes.push(json!(CONTACTS));
    });
    w.serve(&[]);
    let v = account(&w).await;
    assert_eq!(v["missing"], json!(["contact"]), "{v}");

    let again = &v["reconsent"];
    let (method, path) = (again["method"].as_str(), again["path"].as_str());
    let (s, v) = w
        .api
        .call(
            method.expect("method"),
            path.expect("path"),
            Some(&w.admin),
            Some(again["body"].clone()),
        )
        .await
        .expect("request");
    assert_eq!(s, 201, "{v}");
    let consent = w
        .api
        .http
        .get(v["authorization_url"].as_str().expect("url"));
    let consent = consent.send().await.expect("consent");
    let callback = consent.headers()["location"].to_str().expect("ascii");
    let r = w.api.call("GET", callback, None, None).await;
    let (s, v) = r.expect("callback");
    assert_eq!((s, &v["account"]), (200, &before["id"]), "{v}");

    let contacts = entities(&w, "contact").await;
    assert_eq!(contacts.len(), 1, "{contacts:?}");
    let after = account(&w).await;
    assert_eq!(after["id"], before["id"], "{after}");
    assert_eq!(after["missing"], json!([]), "{after}");
    let now = collections(&w).await;
    assert!(cols.iter().all(|c| now.contains(c)), "{cols:?} {now:?}");
    assert_eq!(now.len(), cols.len() + 1, "{now:?}");
    assert_eq!(entities(&w, "event").await[0]["id"], event[0]["id"]);
    assert_eq!(entities(&w, "task").await[0]["id"], task[0]["id"]);
    let patch = json!({ "uid": "bob@musubi.test", "name": { "full": "Bob" } });
    write(&w, "contact", patch).await;
}

/// The scopes of the consent URL of a node with `scopes` in its file.
async fn asked(scopes: Option<Value>) -> String {
    let n = Node::start_with(|c| {
        if let Some(s) = scopes {
            c["google"]["scopes"] = s;
        }
    })
    .await;
    let t = n.tenant().await;
    let (admin, _) = n.key(t, "admin").await;
    let body = json!({ "provider": "google" });
    let (s, v) = n
        .call("POST", "/v1/accounts", Some(&admin), Some(body))
        .await;
    assert_eq!(s, 201, "{v}");
    let url = v["authorization_url"].as_str().expect("url");
    let url: reqwest::Url = url.parse().expect("url");
    let mut scope = url.query_pairs().filter(|(k, _)| k == "scope");
    let (_, asked) = scope.next().expect("scope");
    asked.into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_consent_asks_for_the_configured_permissions_or_the_usual_ones() {
    assert_eq!(
        asked(None).await,
        "openid https://www.googleapis.com/auth/calendar.readonly \
         https://www.googleapis.com/auth/calendar.events \
         https://www.googleapis.com/auth/tasks https://www.googleapis.com/auth/contacts"
    );
    let narrow = asked(Some(json!(NARROW))).await;
    assert_eq!(narrow, format!("openid {}", NARROW.join(" ")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_an_unknown_permission_does_not_start() {
    let g = FakeGoogle::start(google::Config::default());
    let g = g.await.expect("fake google");
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("data");
    let mut c = common::config_json("127.0.0.1:1", &data, &g);
    c["google"]["scopes"] = json!(["https://mail.google.com/"]);
    let c: Config = serde_json::from_value(c).expect("config");
    let Err(e) = App::open(&c) else {
        panic!("started")
    };
    assert!(
        e.contains("google.scopes") && !e.contains("mail.google.com"),
        "{e}"
    );
    assert!(!data.exists(), "refused before anything was written");
}
