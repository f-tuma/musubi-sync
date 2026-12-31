//! The expected effort of a task, `DURATION` of a VTODO, which RFC 5545
//! 3.6.2 does not allow beside `DUE`: the fake DAV server and Radicale serve
//! the same tasks and expect the same. A write that makes or changes that
//! pair is refused before anything is sent, naming what it changes of the
//! two (the codec names both; `fields` names only edits, `openapi.yaml`); a
//! pair another client wrote stays through other edits, and removing the
//! effort is written.

use serde_json::{Value, json};

use super::keys::Keys;

/// The tasks, as `(file name, body)`: a start with an effort, a due day,
/// and a daily series from a start with an effort.
pub const TASKS: [(&str, &str); 3] = [
    (
        "effort-start.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
         UID:effort-start\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261102T090000Z\r\n\
         DURATION:PT1H\r\nSUMMARY:Plan\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
    ),
    (
        "effort-due.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
         UID:effort-due\r\nDTSTAMP:20261101T000000Z\r\nDUE:20261105T170000Z\r\n\
         SUMMARY:Plan\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
    ),
    (
        "effort-series.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
         UID:effort-series\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261102T090000Z\r\n\
         DURATION:PT1H\r\nRRULE:FREQ=DAILY;COUNT=5\r\nSUMMARY:Plan\r\n\
         END:VTODO\r\nEND:VCALENDAR\r\n",
    ),
];

/// A due day with an effort, as another client may write it where the
/// server takes it (Radicale answers `400`).
pub const PAIR: (&str, &str) = (
    "effort-pair.ics",
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//effort//EN\r\nBEGIN:VTODO\r\n\
         UID:effort-pair\r\nDTSTAMP:20261101T000000Z\r\nDUE:20261105T170000Z\r\n\
         DURATION:PT1H\r\nSUMMARY:Plan\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
);

/// `422 unsupported_field` naming `fields`.
fn refused(s: u16, v: &Value, fields: &[&str], what: &str) {
    let got = (s, &v["error"], &v["fields"]);
    let want = (422, &json!("unsupported_field"), &json!(fields));
    assert_eq!(got, want, "{what}: {v}");
}

fn update(id: &str, rev: &Value, patch: Value) -> Value {
    json!({ "op": "update", "kind": "task", "entity": id, "base_rev": rev, "patch": patch })
}

fn synced(s: u16, v: &Value, what: &str) {
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{what}: {v}");
}

/// The cases over [`TASKS`], once the server holds them; `stored(file)`
/// reads the body the server holds, and a create goes to the first
/// collection of `kind` (`event` for a calendar that holds tasks too).
pub async fn check(k: &Keys<'_>, kind: &str, stored: impl AsyncFn(&str) -> String) {
    // Due beside an effort, set either way, is refused and nothing is sent.
    for (file, patch, field) in [
        (
            "effort-start.ics",
            json!({ "due": "2026-11-05T17:00:00" }),
            "due",
        ),
        (
            "effort-due.ics",
            json!({ "estimatedDuration": "PT2H" }),
            "estimatedDuration",
        ),
        // One occurrence: the series' effort beside its own due day.
        (
            "effort-series.ics",
            json!({ "recurrenceOverrides": { "2026-11-03T09:00:00": {
                "due": "2026-11-03T17:00:00" } } }),
            "recurrenceOverrides",
        ),
    ] {
        let uid = file.trim_end_matches(".ics");
        let (id, e) = k.entity("task", uid).await;
        let before = stored(file).await;
        let (s, v) = k
            .post(&format!("{uid}-pair"), &update(&id, &e["rev"], patch))
            .await;
        refused(s, &v, &[field], uid);
        assert_eq!(stored(file).await, before, "{uid}");
    }
    let col = k.collection(kind).await;
    let create = json!({ "op": "create", "kind": "task", "collection": col, "patch": {
        "uid": "effort-new", "title": "Plan", "due": "2026-11-05T17:00:00",
        "timeZone": "Etc/UTC", "estimatedDuration": "PT2H" } });
    let (s, v) = k.post("effort-new", &create).await;
    refused(s, &v, &["due", "estimatedDuration"], "create");

    // The start cleared: the effort is the task's own, and stays.
    let (id, e) = k.entity("task", "effort-start").await;
    let patch = json!({ "start": null, "timeZone": null });
    let (s, v) = k
        .post("start-cleared", &update(&id, &e["rev"], patch))
        .await;
    synced(s, &v, "no start");
    let body = stored("effort-start.ics").await;
    assert!(
        body.contains("DURATION:PT1H") && !body.contains("DTSTART"),
        "{body}"
    );
    let (_, e) = k.entity("task", "effort-start").await;
    assert_eq!(e["canonical"]["estimatedDuration"], "PT1H", "{e}");
}

/// The cases over [`PAIR`], once the server holds it: changing the due day
/// is refused, another edit keeps the pair, and the effort can be removed.
pub async fn check_pair(k: &Keys<'_>, stored: impl AsyncFn(&str) -> String) {
    let (id, e) = k.entity("task", "effort-pair").await;
    let before = stored(PAIR.0).await;
    let patch = json!({ "due": "2026-11-06T17:00:00" });
    let (s, v) = k.post("pair-due", &update(&id, &e["rev"], patch)).await;
    refused(s, &v, &["due"], "pair");
    assert_eq!(stored(PAIR.0).await, before);

    // A pair another client wrote stays through another edit, and the
    // effort can be removed from it.
    let (s, v) = k
        .post(
            "pair-title",
            &update(&id, &e["rev"], json!({ "title": "Plan more" })),
        )
        .await;
    synced(s, &v, "title");
    let body = stored("effort-pair.ics").await;
    assert!(body.contains("SUMMARY:Plan more"), "{body}");
    assert!(
        body.contains("DUE:20261105T170000Z") && body.contains("DURATION:PT1H"),
        "{body}"
    );
    let (_, e) = k.entity("task", "effort-pair").await;
    let (s, v) = k
        .post(
            "pair-effort",
            &update(&id, &e["rev"], json!({ "estimatedDuration": null })),
        )
        .await;
    synced(s, &v, "no effort");
    let body = stored("effort-pair.ics").await;
    assert!(
        body.contains("DUE:20261105T170000Z") && !body.contains("DURATION"),
        "{body}"
    );
    let (_, e) = k.entity("task", "effort-pair").await;
    assert_eq!(e["canonical"].get("estimatedDuration"), None, "{e}");
}
