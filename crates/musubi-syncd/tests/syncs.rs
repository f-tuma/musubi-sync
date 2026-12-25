//! What a write costs in syncs, exactly (docs/plan/phase1.md 6.5): every
//! `fsync` and `fdatasync` of the node's process, counted at the system call by
//! `syncs/count.c`. One more fails here on any machine; the smoke bench sees
//! only what stands out of the noise of the disk.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::until;
use common::whole::{World, open};
use jiff::Timestamp;
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Kind};
use musubi_testkit::google;
use serde_json::{Value, json};

/// Bytes of the lone commit record of an idle flush (phase3.md 3.1). It comes
/// 1 ms after a batch unless another batch does, so how many there are is up to
/// the timing; no write waits for one. One more record of just this size per
/// write would pass for an idle flush.
const IDLE_FLUSH: u64 = 34;

/// From this size the checkpointer moves the WAL of `main.db` at once, trying
/// every [`TRY`]; a smaller one collects commits for longer than this test runs.
const MOVED_FROM: i64 = 8 << 20;
const TRY: Duration = Duration::from_millis(50);
/// Bytes of the header of a WAL, which is written and synced alone.
const WAL_HEADER: u64 = 32;
/// A page of `main.db` with its header in the WAL.
const FRAME: i64 = 24 + 4096;

/// Read connections the store pools per tenant (`IDLE_READERS` in its storage.rs).
const IDLE_READERS: usize = 4;

/// Syncs by the file they stored.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Syncs {
    /// The accept log, without idle flushes.
    log: usize,
    main_wal: usize,
    /// `main.db` itself: one per checkpoint.
    main_db: usize,
    /// The size of the WAL at each.
    outbox_wal: Vec<u64>,
    /// `outbox.db` itself: one per fold of its WAL.
    outbox_db: usize,
    control_wal: usize,
    /// Commits of `main.db` that also synced a new header of its WAL, included in
    /// `main_wal`: the first one after a checkpoint that moved everything.
    headers: usize,
    /// The tenant's directory: a connection's first sync of a WAL.
    dir: usize,
}

/// The counted syncs, read one step after another.
struct Trace {
    file: PathBuf,
    data: PathBuf,
    tenant: PathBuf,
    /// Lines read.
    read: usize,
    /// The log's segment and the end of its records at its last sync.
    log: (PathBuf, u64),
}

impl Trace {
    /// The syncs since the last call. Panics on one of any other file.
    fn next(&mut self) -> Syncs {
        let text = std::fs::read_to_string(&self.file).expect("trace");
        let mut s = Syncs::default();
        for line in text.lines().skip(self.read) {
            self.read += 1;
            let mut parts = line.splitn(3, ' ');
            let mut number = || parts.next()?.parse::<u64>().ok();
            let (size, end) = (number().expect("size"), number().expect("end"));
            let path = PathBuf::from(parts.next().expect("path"));
            if path.parent() == Some(&self.data.join("accept-log")) {
                let (segment, before) = std::mem::replace(&mut self.log, (path.clone(), end));
                s.log += usize::from(segment != path || end != before + IDLE_FLUSH);
                continue;
            }
            let outbox_wal = self.tenant.join("outbox.db-wal");
            if path == outbox_wal {
                s.outbox_wal.push(size);
                continue;
            }
            let main_wal = self.tenant.join("main.db-wal");
            s.headers += usize::from(path == main_wal && end == WAL_HEADER);
            let count = [
                (main_wal, &mut s.main_wal),
                (self.tenant.join("main.db"), &mut s.main_db),
                (self.tenant.join("outbox.db"), &mut s.outbox_db),
                (self.data.join("control.db-wal"), &mut s.control_wal),
                (self.tenant.clone(), &mut s.dir),
            ]
            .into_iter()
            .find(|(p, _)| *p == path);
            let (_, n) = count.unwrap_or_else(|| panic!("a sync of {}", path.display()));
            *n += 1;
        }
        s
    }

    /// Leaves out everything so far: the start of the node.
    fn skip(&mut self) {
        self.read = std::fs::read_to_string(&self.file)
            .expect("trace")
            .lines()
            .count();
    }
}

/// `syncs/count.c`, built into `dir`.
fn counter(dir: &Path) -> String {
    let lib = dir.join("count.so");
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/syncs/count.c");
    let built = Command::new("cc")
        .args(["-std=gnu11", "-Wall", "-Wextra", "-Werror", "-O1"])
        .args(["-shared", "-fPIC", "-o"])
        .args([&lib, Path::new(src)])
        .status()
        .expect("the C compiler `cc`, which the build of SQLite needs too");
    assert!(built.success(), "count.c: {built}");
    lib.into_os_string().into_string().expect("path")
}

/// The node with a counted process, a Google account and a DAV collection, and
/// no poll of either: nothing syncs but what the test asks for.
struct Counted {
    w: World,
    _dav: FakeDav,
    /// The DAV collection: DAV has no push, so a write brings no echo.
    col: String,
    trace: Trace,
    writes: usize,
    /// The entity of the last write.
    last: String,
    /// Whether a checkpoint moved all of the WAL of `main.db` and no commit came since.
    moved: bool,
}

impl Counted {
    async fn start() -> Self {
        let dav = FakeDav::start(DavConfig::default()).await.expect("dav");
        let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
        let mut w = World::start(google::Config::default(), &[]).await;
        let mut c: Value =
            serde_json::from_slice(&std::fs::read(&w.config).expect("config")).expect("json");
        c["dav"] = json!({ "allow_private": true });
        let never = json!({ "min": 86400, "max": 86400 });
        c["sync"] = json!({ "active": never, "normal": never, "sleeping": never });
        std::fs::write(&w.config, c.to_string()).expect("config");
        let file = w.dir.path().join("syncs");
        let lib = counter(w.dir.path());
        w.serve(&[
            ("LD_PRELOAD", lib),
            ("MUSUBI_SYNCS", file.display().to_string()),
        ]);
        let connect = json!({
            "profile": "generic", "server_url": dav.server_url(),
            "username": "alice", "password": "secret",
        });
        let (s, v) = w
            .api
            .call("POST", "/v1/accounts/dav", Some(&w.admin), Some(connect))
            .await
            .expect("connect dav");
        assert_eq!(s, 200, "{v}");
        let [_, col] = common::writes::collections(&w, "event", &cal).await;
        let trace = Trace {
            file,
            data: w.data(),
            tenant: w.data().join("tenants").join(&w.tenant),
            read: 0,
            log: Default::default(),
        };
        let mut n = Self {
            w,
            _dav: dav,
            col,
            trace,
            writes: 0,
            last: String::new(),
            moved: false,
        };
        n.moved = n.rest().await;
        n.trace.skip();
        n
    }

    /// Until no job is due or running, the outbox has every outcome and no
    /// checkpoint of `main.db` is due. Whether the last one moved everything.
    async fn rest(&self) -> bool {
        until("rest", async || {
            let soon = Timestamp::now().as_microsecond() + 60_000_000;
            let jobs: i64 = (self.w.control_db())
                .query_row(
                    "SELECT count(*) FROM jobs WHERE due < ?1 OR lease_until IS NOT NULL",
                    [soon],
                    |r| r.get(0),
                )
                .expect("jobs");
            let unsettled: i64 = open(&self.trace.tenant.join("outbox.db"))
                .query_row(
                    "SELECT count(*) FROM deliveries WHERE state IN ('pending', 'sent')",
                    [],
                    |r| r.get(0),
                )
                .expect("deliveries");
            let (frames, moved): (i64, i64) = (self.w.main_db())
                .query_row("PRAGMA wal_checkpoint(NOOP)", [], |r| {
                    Ok((r.get(1)?, r.get(2)?))
                })
                .expect("wal");
            let rest =
                jobs == 0 && unsettled == 0 && (frames == moved || frames * FRAME < MOVED_FROM);
            rest.then_some(frames == moved)
        })
        .await
    }

    /// Sends a mutation and waits for `synced`.
    async fn write(&mut self, body: Value) {
        self.writes += 1;
        let r = (self.w.api.http)
            .post(format!(
                "{}/v1/mutations?wait=primary&timeout_ms=30000",
                self.w.api.base
            ))
            .bearer_auth(&self.w.admin)
            .header("Idempotency-Key", format!("w{}", self.writes))
            .json(&body)
            .send()
            .await
            .expect("post");
        let v: Value = r.json().await.expect("json");
        assert_eq!(v["state"], "synced", "{v}");
        self.last = v["entity"].as_str().expect("entity").to_owned();
    }

    async fn create(&mut self) {
        let name = format!("e{}", self.writes);
        self.write(json!({
            "op": "create", "kind": "event", "collection": self.col,
            "patch": {
                "uid": format!("{name}@musubi.test"), "title": name,
                "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
            },
        }))
        .await
    }

    async fn rev(&self, entity: &str) -> Value {
        let path = format!("/v1/entities/{entity}");
        let (s, v) = (self.w.api.call("GET", &path, Some(&self.w.read), None))
            .await
            .expect("get");
        assert_eq!(s, 200, "{v}");
        v["rev"].clone()
    }

    /// Creates `writes` events in a row: their checked cost.
    async fn run(&mut self, writes: usize) -> Syncs {
        let start = Instant::now();
        for _ in 0..writes {
            self.create().await;
        }
        let took = start.elapsed();
        let s = self.cost().await;
        println!("{writes} created: {s:?}");
        check_writes(&s, writes, took);
        s
    }

    /// The syncs since the last call, once the node is at rest.
    async fn cost(&mut self) -> Syncs {
        let before = std::mem::replace(&mut self.moved, false);
        self.moved = self.rest().await;
        let s = self.trace.next();
        // A commit during the sync of `main.db` leaves the checkpoint without
        // everything: no header follows that one.
        let started = s.headers + usize::from(self.moved);
        assert!(started <= s.main_db + usize::from(before), "{s:?}");
        s
    }
}

/// A delivered write is two batches of the log (the accept and `Sent`) and two
/// commits of `main.db` (the projection and the provider's answer). Its outcome
/// goes with the next batch, or alone after a second without one: always so
/// for the last write.
fn check_writes(s: &Syncs, writes: usize, took: Duration) {
    let alone = 1 + (took.as_secs() as usize).min(writes - 1);
    let log = 2 * writes + 1..=2 * writes + alone;
    assert!(log.contains(&s.log), "not {log:?}: {s:?} in {took:?}");
    check_main(s, 2 * writes, took);
}

/// Checks what `commits` of `main.db` within `took` cost, from rest to rest: a
/// sync of the WAL each, and one of its header where [`Syncs::headers`] says.
/// A checkpoint syncs the WAL and then `main.db`, but not `main.db` if a commit
/// came meanwhile: it is then tried again.
fn check_main(s: &Syncs, commits: usize, took: Duration) {
    let least = commits + s.headers + s.main_db;
    let tries = match s.main_db {
        0 => 0,
        _ => took.div_duration_f64(TRY) as usize,
    };
    let wal = least..=least + tries;
    assert!(wal.contains(&s.main_wal), "not {wal:?}: {s:?} in {took:?}");
}

/// The first write of a collection, one of each kind, writes in a row until
/// SQLite checkpoints the outbox, and a change at Google; each from rest to rest.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_costs_exactly_its_syncs() {
    let mut n = Counted::start().await;

    let s = n.run(1).await;
    // It starts the WAL of the outbox, and queues the read that confirms what
    // the collection was sent (`CONFIRM_WITHIN` of the engine).
    assert_eq!(
        (s.outbox_wal.len(), s.outbox_db, s.control_wal),
        (1, 0, 1),
        "{s:?}"
    );

    let mut dirs = s.dir;
    let rename = json!({ "title": "renamed" });
    for (op, patch) in [("update", Some(rename)), ("delete", None)] {
        let mut body = json!({
            "op": op, "kind": "event", "entity": n.last, "base_rev": n.rev(&n.last).await,
        });
        if let Some(p) = patch {
            body["patch"] = p;
        }
        let start = Instant::now();
        n.write(body).await;
        let took = start.elapsed();
        let s = n.cost().await;
        println!("{op}: {s:?}");
        check_writes(&s, 1, took);
        assert_eq!(
            (s.outbox_wal.len(), s.outbox_db, s.control_wal),
            (0, 0, 0),
            "{s:?}"
        );
        dirs += s.dir;
    }

    let before = n.writes;
    let (mut outbox_wal, mut outbox_db) = (Vec::new(), 0);
    while outbox_db == 0 {
        assert!(n.writes - before < 200, "no checkpoint of the outbox");
        let s = n.run(10).await;
        assert_eq!(s.control_wal, 0, "{s:?}");
        dirs += s.dir;
        outbox_wal.extend(s.outbox_wal);
        outbox_db = s.outbox_db;
    }
    assert!(n.writes - before > 50, "after {} writes", n.writes - before);
    // The checkpoint may have come at the last commit of its run.
    let s = n.run(1).await;
    assert_eq!((s.outbox_db, s.control_wal), (0, 0), "{s:?}");
    dirs += s.dir;
    outbox_wal.extend(s.outbox_wal);
    // SQLite checkpoints at a commit that leaves 1000 pages in the WAL, and at
    // the next one again if a reader was in the way: the WAL is longer then.
    // The commit after that syncs the new header.
    let (header, tries) = outbox_wal.split_last().expect("syncs of the outbox");
    assert!(tries.is_sorted_by(|a, b| a < b), "{outbox_wal:?}");
    assert_eq!(
        (tries.last(), outbox_db),
        (Some(header), 1),
        "{outbox_wal:?}"
    );
    // The writer of the outbox and each pooled reader of `main.db`, once.
    assert!(dirs <= 1 + IDLE_READERS, "{dirs} syncs of the directory");

    let cal = n.w.fake.primary();
    for title in ["theirs", "theirs again"] {
        n.w.fake.put_event(
            &cal,
            json!({
                "id": "theirs", "summary": title,
                "start": { "dateTime": "2026-12-01T10:00:00Z" },
                "end": { "dateTime": "2026-12-01T11:00:00Z" },
            }),
        );
        let start = Instant::now();
        let (want, w) = (n.w.expected(), &n.w);
        until("the change", async || {
            let have = w.items();
            want.iter()
                .all(|(k, v)| have.get(k) == Some(v))
                .then_some(())
        })
        .await;
        let took = start.elapsed();
        let s = n.cost().await;
        println!("a change at Google: {s:?}");
        // `control.db`: the push queues a sync, which queues the next poll and
        // ends. `main.db`: the page with the state of the collection.
        assert_eq!(
            (s.log, s.outbox_wal.len(), s.outbox_db, s.control_wal),
            (0, 0, 0, 3),
            "{s:?}"
        );
        check_main(&s, 1, took);
    }
}
