//! Tasks, contacts and the bodies recorded from Google.

use std::collections::BTreeSet;

use musubi_testkit::google::{Endpoint, Fault, Seed};
use serde_json::{Value, json};

use super::common::{get, keys, post_json, set, write};
use super::{common, start};

#[tokio::test]
async fn tasks_list_filters_hidden_and_deleted_by_default_and_pages_by_token() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let list = g.put_task_list("Inbox");
    let lists = get(&format!("{}/users/@me/lists", g.tasks_api()), &t).await;
    assert_eq!(lists.status, 200);
    assert_eq!(keys(&lists.json), set(&["etag", "items", "kind"]));
    assert_eq!(lists.json["items"][0]["id"], json!(list));

    let open = g.put_task(&list, json!({ "title": "open" }));
    let hidden = g.put_task(
        &list,
        json!({ "title": "h", "status": "completed", "hidden": true }),
    );
    let gone = g.put_task(&list, json!({ "title": "gone" }));
    g.delete_task(&list, &gone);
    let url = |q: &str| format!("{}/lists/{list}/tasks?{q}", g.tasks_api());
    let titles = |r: &Value| -> Vec<String> {
        r["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let r = get(&url(""), &t).await;
    assert_eq!(titles(&r.json), std::slice::from_ref(&open));
    let task = &r.json["items"][0];
    for k in [
        "kind", "id", "etag", "title", "updated", "selfLink", "position", "status", "links",
    ] {
        assert!(task.get(k).is_some(), "{k}: {task}");
    }
    let all = get(&url("showHidden=true&showDeleted=true&maxResults=1"), &t).await;
    assert_eq!(all.json["items"].as_array().unwrap().len(), 1);
    let next = all.json["nextPageToken"].as_str().unwrap();
    // A page token only works with the parameters that issued it.
    let wrong = get(&url(&format!("pageToken={next}")), &t).await;
    assert_eq!(wrong.status, 400);
    let mut seen = titles(&all.json);
    let mut page = Some(next.to_owned());
    while let Some(p) = page {
        let r = get(
            &url(&format!(
                "showHidden=true&showDeleted=true&maxResults=1&pageToken={p}"
            )),
            &t,
        )
        .await;
        seen.extend(titles(&r.json));
        page = r.json["nextPageToken"].as_str().map(str::to_owned);
    }
    assert_eq!(
        seen.into_iter().collect::<BTreeSet<_>>(),
        set(&[&open, &hidden, &gone])
    );
}

#[tokio::test]
async fn people_connections_sync_token_reports_deletions_and_expires() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let base = format!("{}/people/me/connections", g.people_api());
    assert_eq!(get(&base, &t).await.status, 400, "personFields is required");

    let people = g.seed_contacts(3);
    let full = get(
        &format!("{base}?personFields=names&requestSyncToken=true"),
        &t,
    )
    .await;
    assert_eq!(full.status, 200);
    assert_eq!(full.json["totalPeople"], 3);
    let person = &full.json["connections"][0];
    assert_eq!(
        keys(person),
        set(&["etag", "names", "resourceName"]),
        "only the requested fields"
    );
    let token = full.json["nextSyncToken"].as_str().unwrap().to_owned();

    g.delete_contact(&people[2]);
    let delta = get(
        &format!("{base}?personFields=names&requestSyncToken=true&syncToken={token}"),
        &t,
    )
    .await;
    let items = delta.json["connections"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["resourceName"], json!(people[2]));
    assert_eq!(items[0]["metadata"]["deleted"], json!(true));
    assert_eq!(
        get(
            &format!("{}/{}?personFields=names", g.people_api(), people[2]),
            &t
        )
        .await
        .status,
        404
    );

    g.expire_people_sync_tokens();
    let expired = get(&format!("{base}?personFields=names&syncToken={token}"), &t).await;
    assert_eq!(expired.status, 400);
    assert_eq!(expired.json["error"]["status"], "FAILED_PRECONDITION");
    assert_eq!(
        expired.json["error"]["details"][0]["reason"],
        "EXPIRED_SYNC_TOKEN"
    );
    let fresh = get(
        &format!("{base}?personFields=names&requestSyncToken=true"),
        &t,
    )
    .await;
    let token = fresh.json["nextSyncToken"].as_str().unwrap();
    assert_eq!(
        get(&format!("{base}?personFields=names&syncToken={token}"), &t)
            .await
            .status,
        200
    );
}

/// A body T10 recorded from live Google; wrapped `{status, body}` files
/// yield their body.
fn recorded(name: &str) -> Value {
    let path = format!(
        "{}/../musubi-google/tests/fixtures/live/t10/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path);
    match v.get("body") {
        Some(body) if v.get("status").is_some() => body.clone(),
        _ => v,
    }
}

/// The structure of a JSON value: object keys, array element shape and
/// leaf types, without the values.
fn shape(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), shape(x))).collect()),
        Value::Array(a) => Value::Array(a.first().map(shape).into_iter().collect()),
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("bool"),
        Value::Null => Value::Null,
    }
}

/// The parts of an error body a client classifies by.
fn error_skeleton(v: &Value) -> Value {
    let e = &v["error"];
    let reasons = |a: &Value, only_info: bool| -> Vec<Value> {
        a.as_array()
            .into_iter()
            .flatten()
            .filter(|d| !only_info || d["@type"] == "type.googleapis.com/google.rpc.ErrorInfo")
            .map(|d| d["reason"].clone())
            .collect()
    };
    json!({
        "code": e["code"],
        "status": e["status"],
        "errors": reasons(&e["errors"], false),
        "errorInfo": reasons(&e["details"], true),
    })
}

#[tokio::test]
async fn tasks_match_recorded_t10_shapes() {
    let g = start(Seed::default()).await;
    let token = g.access_token();
    let t = token.as_str();
    let list = g.put_task_list("t10");
    let lists_url = format!("{}/users/@me/lists", g.tasks_api());
    let list_entry = || async { get(&lists_url, t).await.json["items"][0].clone() };
    let created = list_entry().await;
    assert_eq!(shape(&created), shape(&recorded("tasklists.get")));

    // A client `id` on insert is ignored.
    let open = g.put_task(
        &list,
        json!({ "id": "client-id", "title": "t10-d", "notes": "musubi t10" }),
    );
    assert_ne!(open, "client-id");
    let after_insert = list_entry().await;
    assert_ne!(
        after_insert["updated"], created["updated"],
        "an insert moves the list"
    );
    let done = g.put_task(
        &list,
        json!({ "title": "t10-c", "notes": "musubi t10", "status": "completed" }),
    );
    let gone = g.put_task(&list, json!({ "title": "t10-a" }));
    let after_inserts = list_entry().await;
    // A rename does not move tasklists.updated (T10).
    g.put_task(
        &list,
        json!({ "id": open, "title": "t10-d2", "notes": "musubi t10" }),
    );
    assert_eq!(list_entry().await["updated"], after_inserts["updated"]);

    let url = |q: &str| format!("{}/lists/{list}/tasks?{q}", g.tasks_api());
    let task = |id: &str| {
        let url = format!("{}/lists/{list}/tasks/{id}", g.tasks_api());
        async move { get(&url, t).await.json }
    };
    assert_eq!(shape(&task(&open).await), shape(&recorded("tasks.insert")));
    assert_eq!(
        shape(&task(&done).await),
        shape(&recorded("tasks.patch.completed"))
    );

    // Clear hides the completed task; then delete one.
    g.put_task(&list, json!({ "id": done, "title": "t10-c", "notes": "musubi t10", "status": "completed", "hidden": true }));
    g.delete_task(&list, &gone);
    let all = get(&url("showDeleted=true&showHidden=true"), t).await.json;
    let rec = recorded("tasks.list.deleted_hidden");
    assert_eq!(shape(&all)["kind"], shape(&rec)["kind"]);
    let shapes = |l: &Value| -> BTreeSet<String> {
        l["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| shape(i).to_string())
            .collect()
    };
    assert_eq!(shapes(&all), shapes(&rec), "open, hidden and deleted tasks");
    let deleted = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(gone))
        .unwrap();
    assert_eq!(
        deleted["status"], "needsAction",
        "a deleted task keeps its status"
    );

    // Without the flags, deleted and hidden tasks are left out, even with
    // updatedMin.
    for q in ["", "updatedMin=1970-01-01T00:00:00Z"] {
        let r = get(&url(q), t).await.json;
        assert_eq!(shapes(&r), shapes(&recorded("tasks.list.default")), "{q}");
        assert_eq!(r["items"].as_array().unwrap().len(), 1, "{q}");
    }
    let future = get(&url("updatedMin=2999-01-01T00:00:00Z"), t).await.json;
    assert_eq!(
        shape(&future),
        shape(&recorded("tasks.list.updatedMin_future"))
    );
}

#[tokio::test]
async fn assigned_tasks_need_show_assigned() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let list = g.put_task_list("t10");
    let assigned = g.put_task(
        &list,
        json!({ "title": "from Docs", "assignmentInfo": { "surfaceType": "DOCUMENT", "linkToTask": "https://docs.google.com/" } }),
    );
    let url = |q: &str| format!("{}/lists/{list}/tasks?{q}", g.tasks_api());
    let by_default = get(&url(""), &t).await;
    assert_eq!(by_default.json["items"], json!([]));
    let shown = get(&url("showAssigned=true"), &t).await;
    assert_eq!(shown.json["items"][0]["id"], json!(assigned));
    assert_eq!(
        shown.json["items"][0]["assignmentInfo"]["surfaceType"],
        "DOCUMENT"
    );
}

#[tokio::test]
async fn people_match_recorded_t10_shapes() {
    let g = start(Seed::default()).await;
    let token = g.access_token();
    let t = token.as_str();
    let base = format!("{}/people/me/connections", g.people_api());
    let fields = "personFields=names,emailAddresses,metadata";
    let rec = recorded("people.createContact");
    let person = |family: &str| {
        let mut names = rec["names"].clone();
        names[0]["familyName"] = json!(family);
        json!({ "names": names, "emailAddresses": rec["emailAddresses"] })
    };
    let full = get(&format!("{base}?{fields}&requestSyncToken=true"), t)
        .await
        .json;
    let first = full["nextSyncToken"].as_str().unwrap().to_owned();
    let delta = |token: String, fields: &'static str| {
        let url = format!("{base}?{fields}&requestSyncToken=true&syncToken={token}");
        async move { get(&url, t).await.json }
    };

    let name = g.put_contact(person("T10"));
    let created = delta(first, fields).await;
    assert_eq!(shape(&created), shape(&recorded("people.delta.created")));
    let after_create = created["nextSyncToken"].as_str().unwrap().to_owned();

    let mut renamed = person("T10 v1");
    renamed["resourceName"] = json!(name);
    g.put_contact(renamed);
    let updated = delta(after_create.clone(), fields).await;
    assert_eq!(shape(&updated), shape(&recorded("people.delta.updated")));
    let after_update = updated["nextSyncToken"].as_str().unwrap().to_owned();

    g.delete_contact(&name);
    let deleted = delta(after_update.clone(), fields).await;
    assert_eq!(shape(&deleted), shape(&recorded("people.delta.deleted")));
    let after_delete = deleted["nextSyncToken"].as_str().unwrap().to_owned();

    // A token is reusable and accepts other personFields; nothing changed
    // means only a new token.
    let other = delta(after_delete.clone(), "personFields=names").await;
    assert_eq!(shape(&other), shape(&recorded("people.delta.other_fields")));
    assert_eq!(shape(&delta(after_delete, fields).await), shape(&other));
    assert_eq!(
        delta(after_create, fields).await["connections"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "an older token lists the later changes again"
    );

    let invalid = get(&format!("{base}?{fields}&syncToken=not-a-token"), t).await;
    assert_eq!(invalid.status, 400);
    assert_eq!(invalid.json, recorded("people.delta.invalid_token"));
}

#[tokio::test]
async fn scope_and_api_faults_match_recorded_t10_shapes() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let url = format!("{}/users/@me/lists", g.tasks_api());
    for (fault, fixture) in [
        (Fault::insufficient_permissions(), "tasks.403.missing_scope"),
        (Fault::tasks_api_disabled(), "tasks.403.api_disabled"),
        (Fault::scope_insufficient(), "people.403.missing_scope"),
        (Fault::api_disabled(), "people.403.api_disabled"),
    ] {
        g.fail(Endpoint::TaskLists, fault, 1);
        let r = get(&url, &t).await;
        assert_eq!(r.status, 403, "{fixture}");
        assert_eq!(
            error_skeleton(&r.json),
            error_skeleton(&recorded(fixture)),
            "{fixture}"
        );
    }
    assert_eq!(get(&url, &t).await.status, 200, "faults are counted");
}

/// The fake's write errors are the bodies T13 recorded live (K5).
#[tokio::test]
async fn write_errors_match_recorded_t13_bodies() {
    let t13 = |name: &str| -> (u16, Value) {
        let path = format!(
            "{}/../musubi-google/tests/fixtures/live/t13/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path);
        (
            v["status"].as_u64().expect("status") as u16,
            v["body"].clone(),
        )
    };
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let stale = "\"stale\"";
    let got = |r: common::Resp| (r.status.as_u16(), r.json);

    let event = json!({ "id": "abcde12345", "start": { "date": "2026-12-01" }, "end": { "date": "2026-12-02" } });
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    assert_eq!(post_json(&events, &t, &event).await.status, 200);
    let dup = post_json(&events, &t, &event).await;
    assert_eq!(got(dup), t13("calendar.events.insert.duplicate"));
    let one = format!("{events}/abcde12345");
    let r = write("PATCH", &one, &t, stale, Some(&json!({}))).await;
    assert_eq!(got(r), t13("calendar.events.patch.if-match.stale"));
    let r = write("DELETE", &one, &t, stale, None).await;
    assert_eq!(got(r), t13("calendar.events.delete.if-match.stale"));

    let list = g.put_task_list("Inbox");
    let id = g.put_task(&list, json!({ "title": "T" }));
    let task = format!("{}/lists/{list}/tasks/{id}", g.tasks_api());
    let r = write("PATCH", &task, &t, stale, Some(&json!({}))).await;
    assert_eq!(got(r), t13("tasks.patch.if-match.stale"));
    let r = write("DELETE", &task, &t, stale, None).await;
    assert_eq!(got(r), t13("tasks.delete.if-match.stale"));

    let name = g.put_contact(json!({ "names": [{ "givenName": "A" }] }));
    let url = format!(
        "{}/{name}:updateContact?updatePersonFields=names",
        g.people_api()
    );
    let body = json!({ "etag": "%Egstale", "names": [] });
    let r = write("PATCH", &url, &t, "*", Some(&body)).await;
    assert_eq!(got(r), t13("people.updateContact.stale"));
    let r = write("PATCH", &url, &t, "*", Some(&json!({ "names": [] }))).await;
    assert_eq!(got(r), t13("people.updateContact.no-etag"));
    let gone = format!("{}/people/c1:deleteContact", g.people_api());
    let r = write("DELETE", &gone, &t, "*", None).await;
    let (status, live) = t13("people.deleteContact.missing");
    assert_eq!(
        (r.status.as_u16(), &r.json["error"]["status"]),
        (status, &live["error"]["status"])
    );
}

#[tokio::test]
async fn silent_writes_of_events_with_attendees_are_refused() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let events = format!("{}/calendars/primary/events", g.calendar_api());
    let event = |id: &str| json!({ "id": id, "start": { "date": "2026-12-01" }, "end": { "date": "2026-12-02" }, "attendees": [{ "email": "c@example.com" }] });
    let none = format!("{events}?sendUpdates=none");
    assert_eq!(post_json(&none, &t, &event("abcde12345")).await.status, 400);
    assert_eq!(
        post_json(&events, &t, &event("abcde12345")).await.status,
        200
    );
    let one = format!("{events}/abcde12345?sendUpdates=none");
    let r = write("PATCH", &one, &t, "*", Some(&json!({ "summary": "S" }))).await;
    assert_eq!(r.status, 400);
    assert_eq!(write("DELETE", &one, &t, "*", None).await.status, 400);
    // Without attendees `none` is accepted.
    let plain = json!({ "id": "abcde67890", "start": { "date": "2026-12-01" }, "end": { "date": "2026-12-02" } });
    assert_eq!(post_json(&none, &t, &plain).await.status, 200);
    // The refused delete left the event live.
    assert_ne!(g.snapshot("primary")["abcde12345"]["status"], "cancelled");
}
