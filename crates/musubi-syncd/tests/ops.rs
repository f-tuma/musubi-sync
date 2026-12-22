//! `musubi-syncd backup` against a running node and `restore` into a stopped
//! one, and the stop signals of `serve`, through the binary.

mod common;

use std::path::Path;
use std::process::{Child, Command, Output};
use std::time::Duration;

use common::whole::World;
use common::{ADMIN_KEY, config_json, event};
use musubi_model::{AccountId, Storage, TenantId, TenantStore};
use musubi_store_sqlite::SqliteStorage;
use musubi_testkit::google::{Endpoint, FakeGoogle, Fault};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_musubi-syncd");

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("run musubi-syncd")
}

async fn serve(config: &Path, addr: &str) -> Server {
    let s = Server(
        Command::new(BIN)
            .args(["serve", "--config"])
            .arg(config)
            .spawn()
            .expect("spawn"),
    );
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the node did not start listening on {addr}");
}

async fn call(
    http: &reqwest::Client,
    method: &str,
    url: String,
    auth: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut r = http
        .request(method.parse().expect("method"), url)
        .bearer_auth(auth);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.expect("send");
    let s = resp.status().as_u16();
    (s, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn backup_of_a_running_node_restores_into_a_stopped_one() {
    let google = FakeGoogle::start(Default::default())
        .await
        .expect("fake google");
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .to_string();
    let data = dir.path().join("data");
    // A looser existing data directory is tightened at startup.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(&data)
            .expect("data dir");
    }
    let config = dir.path().join("config.json");
    std::fs::write(&config, config_json(&addr, &data, &google).to_string()).expect("config");
    let cfg = config.to_str().expect("utf8");
    let base = format!("http://{addr}");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = reqwest::Client::new();

    let node = serve(&config, &addr).await;
    let (s, v) = call(
        &http,
        "POST",
        format!("{base}/v1/admin/tenants"),
        ADMIN_KEY,
        None,
    )
    .await;
    assert_eq!(s, 201, "{v}");
    let t: TenantId = v["id"].as_str().expect("id").parse().expect("tenant");
    let (s, v) = call(
        &http,
        "POST",
        format!("{base}/v1/admin/tenants/{t}/keys"),
        ADMIN_KEY,
        Some(json!({ "scope": "read" })),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    let key = v["key"].as_str().expect("key").to_owned();
    // Data the engine would have written; SQLite shares the files between processes.
    let (col, head) = common::write(
        &SqliteStorage::new(&data, 1).expect("storage"),
        t,
        AccountId::from_u128(1),
        "cal",
        vec![event("e1", "1", 1)],
    );

    let backup = dir.path().join("backups/backup");
    let out = run(&[
        "backup",
        "--config",
        cfg,
        "--to",
        backup.to_str().expect("utf8"),
    ]);
    assert!(
        out.status.success(),
        "backup: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The node runs its accept log; the backup records its acknowledged head
    // (nothing accepted here: 0; `restore_older_backup` covers a real one).
    assert!(data.join("accept-log").is_dir());
    let record = std::fs::read(backup.join("backup-complete.json")).expect("record");
    let record: Value = serde_json::from_slice(&record).expect("json");
    assert_eq!(record["backup_log_head"], json!(0), "{record}");
    assert!(!backup.with_extension("partial").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&backup), 0o700, "a backup holds secrets");
        assert_eq!(mode(backup.parent().expect("parent")), 0o700);
        assert_eq!(mode(&backup.join("control.db")), 0o600);
        assert_eq!(mode(&backup.join("backup-complete.json")), 0o600);
        assert_eq!(mode(&data), 0o700);
    }
    let out = run(&[
        "backup",
        "--config",
        cfg,
        "--to",
        backup.to_str().expect("utf8"),
    ]);
    assert!(!out.status.success(), "a backup never overwrites another");

    let out = run(&[
        "restore",
        "--config",
        cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    assert!(
        !out.status.success(),
        "restore refuses a running node's data directory"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("running node"),
        "{out:?}"
    );

    drop(node);
    std::fs::remove_dir_all(&data).expect("lose the data");
    let out = run(&[
        "restore",
        "--config",
        cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    assert!(
        out.status.success(),
        "restore: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&[
        "restore",
        "--config",
        cfg,
        "--from",
        backup.to_str().expect("utf8"),
    ]);
    assert!(
        !out.status.success(),
        "restore refuses a non-empty data directory"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(data.join("control.db"))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "restored files stay private");
    }
    let _node = serve(&config, &addr).await;
    let (s, v) = call(&http, "GET", format!("{base}/v1/collections"), &key, None).await;
    assert_eq!(s, 200, "the key survived: {v}");
    assert_eq!(v["collections"][0]["id"], col.to_string(), "{v}");
    let (s, v) = call(
        &http,
        "GET",
        format!("{base}/v1/changes?since=0"),
        &key,
        None,
    )
    .await;
    assert_eq!((s, &v["next"]), (200, &json!(head.0)), "{v}");
    let stored = SqliteStorage::new(&data, 1).expect("storage");
    assert_eq!(stored.open(t).expect("tenant").head().expect("head"), head);
}

/// SIGINT and SIGTERM stop `serve` within a bounded time, also with a
/// `/v1/stream` open (it never ends by itself).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn stop_signal_ends_serve_with_a_stream_open() {
    let google = FakeGoogle::start(Default::default())
        .await
        .expect("fake google");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = reqwest::Client::new();
    for sig in ["-INT", "-TERM"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free port")
            .to_string();
        let config = dir.path().join("config.json");
        let c = config_json(&addr, &dir.path().join("data"), &google);
        std::fs::write(&config, c.to_string()).expect("config");
        let base = format!("http://{addr}");
        let mut node = serve(&config, &addr).await;

        let (_, v) = call(
            &http,
            "POST",
            format!("{base}/v1/admin/tenants"),
            ADMIN_KEY,
            None,
        )
        .await;
        let t = v["id"].as_str().expect("id").to_owned();
        let body = json!({ "scope": "read" });
        let url = format!("{base}/v1/admin/tenants/{t}/keys");
        let (_, v) = call(&http, "POST", url, ADMIN_KEY, Some(body)).await;
        let key = v["key"].as_str().expect("key");
        let stream = http
            .get(format!("{base}/v1/stream"))
            .bearer_auth(key)
            .send()
            .await
            .expect("stream");
        assert_eq!(stream.status(), 200);

        let pid = node.0.id().to_string();
        let kill = Command::new("kill").args([sig, &pid]).status();
        assert!(kill.expect("kill").success());
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(s) = node.0.try_wait().expect("wait") {
                break s;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{sig}: still running"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(status.success(), "{sig}: {status:?}");
        drop(stream);
    }
}

/// A permanent provider error is logged once, by the engine with its job
/// and collection, not again by the adapter.
#[tokio::test(flavor = "multi_thread")]
async fn a_permanent_provider_error_is_logged_once() {
    let w = World::start(Default::default(), &[]).await;
    w.converge(Duration::from_secs(30), |w| {
        !w.fake.channels().is_empty() && w.channels_open()
    })
    .await;
    let forbidden = Fault::forbidden();
    w.fake.fail(Endpoint::EventsList, forbidden, 1);
    // Notified: the delta answers 403.
    let start = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24);
    let when = json!({ "dateTime": start.to_string(), "timeZone": "UTC" });
    w.fake.put_event(
        &w.fake.primary(),
        json!({ "summary": "x", "start": when, "end": when }),
    );
    let mark = "permanent provider error";
    let line = w.node().wait_line(mark, Duration::from_secs(30));
    assert!(line.is_some(), "{}", w.node().tail(40));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = w.node().tail(usize::MAX);
    assert_eq!(log.matches(mark).count(), 1, "{log}");
}

/// `restore` writes the restore marker (docs/plan/phase3.md 3.5): into
/// control.db's `meta.restored_at_pos` and every outbox. A kept log behind the backup refuses the restore with nothing
/// written; `--discard-log` sets it aside and restores as without a log.
#[tokio::test(flavor = "multi_thread")]
async fn restore_writes_the_marker_and_guards_the_log() {
    use musubi_model::ControlStore;
    use musubi_model::store::{Cmd, CmdKind};
    use musubi_store_sqlite::SqliteControl;
    use musubi_store_sqlite::acceptlog::{AcceptLog, Options, RESTORE_GAP};
    use musubi_store_sqlite::outbox::Outbox;

    let google = FakeGoogle::start(Default::default())
        .await
        .expect("fake google");
    let dir = tempfile::tempdir().expect("tempdir");
    let t = TenantId::from_u128(0xA);
    // A backup taken at log head 5.
    let backup = dir.path().join("backup");
    {
        let node = dir.path().join("node");
        let storage = SqliteStorage::new(&node, 1).expect("storage");
        storage.create_tenant(t).expect("tenant");
        let c = SqliteControl::open(&node.join("control.db")).expect("control");
        c.insert_tenant(t).expect("tenant");
        let copied = musubi_store_sqlite::backup::copy(&node, &storage, &backup).expect("copy");
        copied.finish(5).expect("finish");
    }
    let restore = |data: &Path, discard: bool| {
        let cfg = data.with_extension("json");
        std::fs::write(&cfg, config_json("127.0.0.1:1", data, &google).to_string())
            .expect("config");
        let mut args = vec![
            "restore",
            "--config",
            cfg.to_str().expect("utf8"),
            "--from",
            backup.to_str().expect("utf8"),
        ];
        if discard {
            args.push("--discard-log");
        }
        run(&args)
    };
    let marker = |data: &Path| {
        let (id, r) = SqliteControl::open(&data.join("control.db"))
            .expect("control")
            .accept_log()
            .expect("meta");
        assert!(id.is_some(), "the restored control.db names the log");
        let m = Outbox::read_meta(&data.join("tenants").join(t.to_string()).join("outbox.db"))
            .expect("outbox");
        assert_eq!((m.applied, m.restored_at_pos), (r, r));
        r
    };

    // No log: R = backup_log_head + the gap.
    let fresh = dir.path().join("fresh");
    let out = restore(&fresh, false);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(marker(&fresh), 5 + RESTORE_GAP);
    // A finished restore starts; an interrupted one, or tenants without
    // control.db, refuse.
    let config: musubi_syncd::config::Config =
        serde_json::from_value(config_json("127.0.0.1:1", &fresh, &google)).expect("config");
    assert!(!fresh.join("restore-in-progress").exists());
    drop(musubi_syncd::App::open(&config).expect("a finished restore starts"));
    std::fs::write(fresh.join("restore-in-progress"), "").expect("flag");
    let e = musubi_syncd::App::open(&config).err().expect("refused");
    assert!(e.contains("restore interrupted"), "{e}");
    std::fs::remove_file(fresh.join("restore-in-progress")).expect("flag");
    std::fs::rename(fresh.join("control.db"), dir.path().join("aside.db")).expect("aside");
    let e = musubi_syncd::App::open(&config).err().expect("refused");
    assert!(e.contains("no control.db"), "{e}");
    assert!(!fresh.join("control.db").exists(), "no control.db created");

    // A kept log at head 1, behind the backup.
    let behind = dir.path().join("behind");
    let (log, _) = AcceptLog::open(Options::new(behind.join("accept-log"), 7)).expect("log");
    log.submit(Cmd {
        tenant: t,
        kind: CmdKind::Accept {
            idem_key: "k".into(),
            request_hash: [0; 32],
        },
        body: vec![],
    })
    .expect("submit")
    .wait()
    .expect("ack");
    log.close().expect("close");
    let out = restore(&behind, false);
    assert!(!out.status.success(), "a log behind the backup refuses");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--discard-log"),
        "{out:?}"
    );
    assert!(!behind.join("control.db").exists() && !behind.join("tenants").exists());

    let out = restore(&behind, true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(marker(&behind), 5 + RESTORE_GAP);
    let aside = std::fs::read_dir(&behind)
        .expect("ls")
        .filter(|e| {
            e.as_ref()
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .starts_with("accept-log.discarded-")
        })
        .count();
    assert_eq!(aside, 1, "the old log is kept aside");
}
