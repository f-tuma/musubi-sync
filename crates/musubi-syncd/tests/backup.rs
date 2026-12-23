//! Plan 6.4: `musubi-syncd backup` of the whole binary while a sync is in
//! flight, the node stopped, its data directory lost, `restore`, and the
//! node back with the state of the backup, then catching up with the fake.

mod common;

use std::process::Command;
use std::time::Duration;

use common::whole::{BIN, World, check_store, head};
use jiff::SignedDuration;
use musubi_testkit::google::{self, Seed};
use musubi_testkit::harness::{ADMIN_KEY, Sse};
use serde_json::{Value, json};

/// The whole journal and every occurrence within 400 days of the fake's
/// epoch, through the API.
async fn state(w: &World) -> (Vec<Value>, Vec<Value>) {
    let mut changes = Vec::new();
    let mut since = 0;
    loop {
        let (s, v) = w.api.changes(&w.read, since, 1000).await.expect("changes");
        assert_eq!(s, 200, "{v}");
        let page = v["changes"].as_array().expect("changes").clone();
        if let Some(last) = page.last() {
            since = last["seq"].as_u64().expect("seq");
        }
        changes.extend(page);
        if v["more"] != json!(true) {
            break;
        }
    }
    let epoch = google::Config::default().epoch;
    let days = SignedDuration::from_hours(24 * 400);
    let (from, to) = ((epoch - days).to_string(), (epoch + days).to_string());
    let mut range = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut q = vec![
            ("from", from.clone()),
            ("to", to.clone()),
            ("limit", "500".into()),
        ];
        q.extend(after.take().map(|a| ("after", a)));
        let url = reqwest::Url::parse_with_params(&format!("{}/v1/entities", w.api.base), &q)
            .expect("url");
        let (s, v) = w
            .api
            .call("GET", url.as_str(), Some(&w.read), None)
            .await
            .expect("range");
        assert_eq!(s, 200, "{v}");
        range.push(v["unindexed"].clone());
        range.extend(
            v["occurrences"]
                .as_array()
                .expect("occurrences")
                .iter()
                .cloned(),
        );
        match v["next"].as_str() {
            Some(n) => after = Some(n.to_owned()),
            None => break,
        }
    }
    (changes, range)
}

fn new_event(summary: &str) -> Value {
    let start = google::Config::default().epoch + SignedDuration::from_hours(5);
    let end = start + SignedDuration::from_mins(30);
    json!({
        "summary": summary,
        "start": { "dateTime": start.to_string(), "timeZone": "UTC" },
        "end": { "dateTime": end.to_string(), "timeZone": "UTC" },
    })
}

/// Its stdout.
fn run(args: &[&str]) -> String {
    let out = tokio::task::block_in_place(|| Command::new(BIN).args(args).output())
        .expect("run musubi-syncd");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backup_during_sync_restores_its_state_and_catches_up_without_duplicates() {
    let fake = google::Config {
        seed: Seed {
            seed: 64,
            calendars: 1,
            events: 100,
        },
        max_page_size: 25,
        ..google::Config::default()
    };
    let mut w = World::start(fake, &[]).await;
    w.converge(Duration::from_secs(60), |w| {
        w.fake.channels().len() == 2 && w.channels_open()
    })
    .await;

    // A change whose delta stays in flight while the backup is taken.
    let latency = Duration::from_secs(5);
    w.fake.set_latency(latency);
    let cal = w.fake.primary();
    let requests = w.fake.requests().len();
    w.fake.put_event(&cal, new_event("during the backup"));
    let started = std::time::Instant::now();
    while w.fake.requests().len() == requests {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the notification started no sync"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let before = state(&w).await;
    let backup = w.dir.path().join("backup");
    let cfg = w.config.to_str().expect("utf8").to_owned();
    run(&[
        "backup",
        "--config",
        &cfg,
        "--to",
        backup.to_str().expect("utf8"),
    ]);
    assert_eq!(state(&w).await, before, "a commit landed during the backup");
    assert!(
        started.elapsed() < latency,
        "the sync was not in flight for the whole backup"
    );

    // `Storage::backup` copies main.db before outbox.db, so a restored outbox
    // never runs behind main.db's projection watermark.
    let mut files: Vec<_> = std::fs::read_dir(backup.join("tenants").join(&w.tenant))
        .expect("tenant backup")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
        .collect();
    files.sort();
    assert_eq!(files, ["main.db", "outbox.db"]);

    w.kill();
    std::fs::remove_dir_all(w.data()).expect("lose the data");
    run(&[
        "restore",
        "--config",
        &cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    // Still slow: the startup catch-up commits nothing before the comparison.
    w.serve(&[]);
    assert_eq!(
        state(&w).await,
        before,
        "the restored node answers as at the backup"
    );

    w.fake.set_latency(Duration::ZERO);
    w.fake.put_event(&cal, new_event("after the restore"));
    w.converge(Duration::from_secs(60), |_| true).await;
    check_store(&w);
    let after = state(&w).await;
    assert_eq!(
        after.0[..before.0.len()],
        before.0[..],
        "the journal of the backup is kept"
    );
    let journal = w.journal();
    assert!(
        head(&journal)
            > before
                .0
                .last()
                .and_then(|c| c["seq"].as_u64())
                .expect("head")
    );
}

/// Item rows in a tenant's `main.db`; every page of a full read adds its
/// items (the journal moves only when the read finishes).
fn items(db: &std::path::Path) -> i64 {
    common::whole::open(db)
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .expect("items")
}

/// Backups taken back to back while the initial full read commits page
/// after page: some span a page commit, every one holds whole pages only
/// and passes SQLite's integrity check, and one that spanned a commit
/// restores and finishes the sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backups_across_page_commits_hold_whole_pages() {
    const PAGE: i64 = 100;
    const EVENTS: i64 = 1000;
    let fake = google::Config {
        seed: Seed {
            seed: 65,
            calendars: 1,
            events: EVENTS as u32,
        },
        max_page_size: PAGE as u32,
        // The engine first reads a window around today. With the events around
        // today too it covers more than the pages checked here; past it, the
        // full read repeats stored items and a page adds fewer than PAGE.
        epoch: jiff::Timestamp::now(),
        ..google::Config::default()
    };
    let mut w = World::start(fake, &[]).await;
    let main = w.data().join("tenants").join(&w.tenant).join("main.db");
    // Google's rate limit spaces the pages ~100 ms apart; a backup takes a
    // few ms, so back to back they catch commits in flight.
    let (mut across, mut n) = (None, 0);
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        let to = w.dir.path().join(format!("backup-{n}"));
        n += 1;
        let before = items(&main);
        let (s, v) = w
            .api
            .call(
                "POST",
                "/v1/admin/backup",
                Some(ADMIN_KEY),
                Some(json!({ "to": to })),
            )
            .await
            .expect("backup");
        assert_eq!(s, 201, "{v}");
        let after = items(&main);
        let copy = to.join("tenants").join(&w.tenant).join("main.db");
        let at = items(&copy);
        assert!(
            before <= at && at <= after,
            "{at} not in {before}..={after}"
        );
        assert_eq!(at % PAGE, 0, "a backup with part of a page");
        let ok: String = common::whole::open(&copy)
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("integrity check");
        assert_eq!(ok, "ok");
        if before < after && at > 0 {
            across = Some(to);
        }
        if after >= EVENTS - PAGE {
            break;
        }
    }
    let backup = across.unwrap_or_else(|| panic!("none of {n} backups spanned a page commit"));

    w.kill();
    std::fs::remove_dir_all(w.data()).expect("lose the data");
    let cfg = w.config.to_str().expect("utf8").to_owned();
    run(&[
        "restore",
        "--config",
        &cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    w.serve(&[]);
    w.converge(Duration::from_secs(60), |_| true).await;
    check_store(&w);
}

/// `POST /v1/mutations?wait=all` of a new event titled `title` under `key`.
async fn create(w: &World, key: &str, title: &str) -> (u16, Value) {
    let (_, v) = w
        .api
        .call("GET", "/v1/collections", Some(&w.read), None)
        .await
        .expect("collections");
    let col = v["collections"]
        .as_array()
        .expect("collections")
        .iter()
        .find(|c| c["remote"]["kind"] == "event")
        .expect("an event collection")["id"]
        .clone();
    let body = json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": { "uid": format!("{key}@musubi.test"), "title": title,
                   "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H" },
    });
    let resp = w
        .api
        .http
        .post(format!(
            "{}/v1/mutations?wait=all&timeout_ms=20000",
            w.api.base
        ))
        .bearer_auth(&w.admin)
        .header("Idempotency-Key", key)
        .json(&body)
        .send()
        .await
        .expect("mutation");
    let s = resp.status().as_u16();
    (s, resp.json().await.unwrap_or(Value::Null))
}

fn position(v: &Value) -> u64 {
    v["position"]
        .as_str()
        .expect("position")
        .parse()
        .expect("number")
}

/// The id of the node's event titled `title` on 2026-12-01, once it has one.
async fn titled(w: &World, title: &str) -> Option<String> {
    let day = "/v1/entities?from=2026-12-01T00:00:00Z&to=2026-12-02T00:00:00Z&kind=event";
    let (s, v) = w
        .api
        .call("GET", day, Some(&w.read), None)
        .await
        .expect("range");
    assert_eq!(s, 200, "{v}");
    for o in v["occurrences"].as_array().expect("occurrences") {
        let id = o["entity"].as_str().expect("entity");
        let path = format!("/v1/entities/{id}");
        let (s, e) = w
            .api
            .call("GET", &path, Some(&w.read), None)
            .await
            .expect("entity");
        assert_eq!(s, 200, "{e}");
        if e["canonical"]["title"] == title {
            return Some(id.to_owned());
        }
    }
    None
}

/// Events at the fake titled `title`.
fn copies(w: &World, title: &str) -> usize {
    let cal = w.fake.primary();
    w.fake
        .snapshot(&cal)
        .values()
        .filter(|e| e["summary"] == title)
        .count()
}

/// What a restore has of the old node's accept log.
#[derive(Clone, Copy, PartialEq)]
enum Log {
    Lost,
    /// `accept_log_dir` is outside the lost data directory.
    Outside,
    /// Copied from the old data directory into the new one.
    Copied,
}

/// Plan 3.5: a backup, then mutations delivered to the fake, then the
/// backup restored into an empty data directory. The lost mutations answer
/// `410`, no position is used twice, and what was delivered comes back by
/// delta as a new entity. With the log lost too a retry with an old key is a
/// new mutation: a second copy at the fake, unless the delivered one was
/// deleted there first. With the log at hand the retry is `410`.
async fn restore_older_backup(log: Log) {
    let mut w = World::start(google::Config::default(), &[]).await;
    if log == Log::Outside {
        // Nothing accepted yet: the node moves to a log outside its data.
        w.kill();
        let mut c: Value =
            serde_json::from_slice(&std::fs::read(&w.config).expect("config")).expect("json");
        c["accept_log_dir"] = json!(w.dir.path().join("accept-log"));
        std::fs::write(&w.config, c.to_string()).expect("config");
        w.serve(&[]);
    }
    w.converge(Duration::from_secs(60), |w| !w.collections().is_empty())
        .await;
    let (s, v) = create(&w, "before", "before the backup").await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");
    let backup = w.dir.path().join("backup");
    let cfg = w.config.to_str().expect("utf8").to_owned();
    run(&[
        "backup",
        "--config",
        &cfg,
        "--to",
        backup.to_str().expect("utf8"),
    ]);

    let (s, lost) = create(&w, "after", "after the backup").await;
    assert_eq!((s, &lost["state"]), (200, &json!("synced")), "{lost}");
    assert!(position(&lost) > position(&v), "{lost}");
    assert_eq!(copies(&w, "after the backup"), 1);
    let (s, v) = create(&w, "after-2", "deleted by hand").await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "{v}");

    w.kill();
    let old = w.dir.path().join("old-data");
    std::fs::rename(w.data(), &old).expect("set the data aside");
    if log == Log::Copied {
        // Runbook 10.1 step 7: the new volume holds the old log and nothing else.
        std::fs::create_dir(w.data()).expect("new data directory");
        let copied = Command::new("cp")
            .arg("-a")
            .args([old.join("accept-log"), w.data()])
            .status()
            .expect("cp");
        assert!(copied.success());
    }
    std::fs::remove_dir_all(&old).expect("lose the data");
    let said = run(&[
        "restore",
        "--config",
        &cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    let keys = if log == Log::Lost {
        "has only 0 of"
    } else {
        "by their 2 idempotency keys"
    };
    assert!(said.contains(keys), "{said}");
    w.serve(&[]);
    let path = format!("/v1/mutations/{}", position(&lost));
    let (s, m) = w
        .api
        .call("GET", &path, Some(&w.read), None)
        .await
        .expect("mutation");
    assert_eq!((s, &m["error"]), (410, &json!("lost_in_restore")), "{m}");
    // The delivered create comes back from the fake under a new entity id.
    let mut sse = Sse::open(&w.api, &w.read).await;
    w.api
        .call("POST", "/v1/interest", Some(&w.read), None)
        .await
        .expect("interest");
    let back = sse
        .until(
            "the delivered create",
            Duration::from_secs(60),
            async || titled(&w, "after the backup").await,
        )
        .await;
    drop(sse);
    assert_ne!(json!(back), lost["entity"], "a new entity id");
    let entity = format!("/v1/entities/{}", lost["entity"].as_str().expect("entity"));
    let (s, e) = w
        .api
        .call("GET", &entity, Some(&w.read), None)
        .await
        .expect("entity");
    assert_eq!(s, 404, "the lost entity id does not come back: {e}");

    let (s, retry) = create(&w, "after", "after the backup").await;
    if log != Log::Lost {
        assert_eq!(
            (s, &retry["error"]),
            (410, &json!("lost_in_restore")),
            "{retry}"
        );
        assert_eq!(copies(&w, "after the backup"), 1);
    } else {
        // Admitted: without the log the old key is unknown, the write goes again.
        assert_eq!((s, &retry["state"]), (200, &json!("synced")), "{retry}");
        assert!(
            position(&retry) > position(&lost),
            "a position reused: {retry}"
        );
        assert_eq!(copies(&w, "after the backup"), 2);

        // Runbook 10.1 step 10: the delivered copy deleted at the provider
        // before the retry leaves the retry's as the only one.
        let cal = w.fake.primary();
        let events = w.fake.snapshot(&cal);
        let (id, _) = events
            .iter()
            .find(|(_, e)| e["summary"] == "deleted by hand")
            .expect("delivered before the restore");
        w.fake.delete_event(&cal, id);
        let (s, retry) = create(&w, "after-2", "deleted by hand").await;
        assert_eq!((s, &retry["state"]), (200, &json!("synced")), "{retry}");
        let live = w.fake.snapshot(&cal);
        let live = live
            .values()
            .filter(|e| e["summary"] == "deleted by hand" && e["status"] != "cancelled");
        assert_eq!(live.count(), 1);
    }
    let (s, next) = create(&w, "next", "after the restore").await;
    assert_eq!((s, &next["state"]), (200, &json!("synced")), "{next}");
    assert!(
        position(&next) > position(&lost),
        "a position reused: {next}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_older_backup_without_the_log() {
    restore_older_backup(Log::Lost).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_older_backup_with_the_log_kept() {
    restore_older_backup(Log::Outside).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_older_backup_with_the_log_copied() {
    restore_older_backup(Log::Copied).await;
}
