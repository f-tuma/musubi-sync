//! The whole `musubi-syncd` binary over the fake Google server: one tenant
//! with one connected account, the node restartable and killable, and the
//! store files read directly to compare with the fake (crash tests, backup
//! during sync).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use musubi_model::journal::{ChangeOp, ChangeTarget, ChangesPage};
use musubi_model::{Change, CollectionId, EntityId, PlacementId, Seq};
use musubi_store_sqlite::SqliteControl;
use musubi_testkit::google::{self, FakeGoogle};
use musubi_testkit::harness::{Api, Daemon, config, free_addr};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

pub const BIN: &str = env!("CARGO_BIN_EXE_musubi-syncd");

/// `(calendar, event id)` → validator (`etag`).
pub type Items = BTreeMap<(String, String), String>;

pub struct World {
    pub fake: FakeGoogle,
    pub dir: tempfile::TempDir,
    pub addr: SocketAddr,
    pub config: PathBuf,
    pub api: Api,
    pub node: Option<Daemon>,
    pub tenant: String,
    pub admin: String,
    pub read: String,
    /// Fake requests before the last (re)start.
    pub mark: usize,
    /// When the last (re)start began, in microseconds.
    pub started: i64,
}

impl World {
    /// Starts the fake and the node, creates a tenant and connects the account.
    pub async fn start(fake: google::Config, env: &[(&str, String)]) -> Self {
        Self::start_in(tempfile::tempdir().expect("tempdir"), fake, env).await
    }

    /// [`World::start`] in `dir`, whose `data` may already exist (a link to
    /// another file system, in the power-loss test).
    pub async fn start_in(
        dir: tempfile::TempDir,
        fake: google::Config,
        env: &[(&str, String)],
    ) -> Self {
        Self::start_prepared(dir, fake, env, |_, _| {}).await
    }

    /// [`World::start_in`] after `prepare`, which may add data to the fake and
    /// change the configuration file.
    pub async fn start_prepared(
        dir: tempfile::TempDir,
        fake: google::Config,
        env: &[(&str, String)],
        prepare: impl FnOnce(&FakeGoogle, &mut Value),
    ) -> Self {
        let fake = FakeGoogle::start(fake).await.expect("fake google");
        let addr = free_addr();
        let config = dir.path().join("config.json");
        let mut c = self::config(addr, &dir.path().join("data"), &fake);
        prepare(&fake, &mut c);
        std::fs::write(&config, c.to_string()).expect("config");
        let mut w = Self {
            fake,
            dir,
            addr,
            config,
            api: Api::new(addr),
            node: None,
            tenant: String::new(),
            admin: String::new(),
            read: String::new(),
            mark: 0,
            started: 0,
        };
        w.serve(env);
        w.tenant = w.api.tenant().await;
        w.admin = w.api.key(&w.tenant, "admin").await;
        w.read = w.api.key(&w.tenant, "read").await;
        w.api.connect(&w.admin).await;
        w
    }

    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// Edits the configuration file, which the next [`World::serve`] reads.
    pub fn configure(&self, edit: impl FnOnce(&mut Value)) {
        let text = std::fs::read(&self.config).expect("config");
        let mut c = serde_json::from_slice(&text).expect("json");
        edit(&mut c);
        std::fs::write(&self.config, c.to_string()).expect("config");
    }

    /// (Re)starts the node; a running one is killed first.
    pub fn serve(&mut self, env: &[(&str, String)]) {
        self.kill();
        // A new client: a pooled connection to the killed node would be reset.
        self.api = Api::new(self.addr);
        self.mark = self.fake.requests().len();
        self.started = jiff::Timestamp::now().as_microsecond();
        let config = self.config.clone();
        self.node = Some(tokio::task::block_in_place(|| {
            Daemon::serve(Path::new(BIN), &config, env)
        }));
    }

    /// SIGKILL.
    pub fn kill(&mut self) {
        if let Some(mut n) = self.node.take() {
            n.kill();
        }
    }

    pub fn node(&self) -> &Daemon {
        self.node.as_ref().expect("node running")
    }

    pub fn main_db(&self) -> Connection {
        open(
            &self
                .data()
                .join("tenants")
                .join(&self.tenant)
                .join("main.db"),
        )
    }

    pub fn control_db(&self) -> Connection {
        open(&self.data().join("control.db"))
    }

    /// What the store must hold: every event of the fake except deleted ones
    /// (a cancelled exception of a live series is a live item).
    pub fn expected(&self) -> Items {
        let mut out = Items::new();
        for cal in self.fake.calendars() {
            let events = self.fake.snapshot(&cal);
            for (id, e) in &events {
                let live_master = e["recurringEventId"]
                    .as_str()
                    .and_then(|m| events.get(m))
                    .is_some_and(|m| m["status"] != "cancelled");
                if e["status"] == "cancelled" && !live_master {
                    continue;
                }
                let id = id.clone();
                let etag = e["etag"].as_str().expect("etag").to_owned();
                out.insert((cal.clone(), id), etag);
            }
        }
        out
    }

    /// Live items of the store.
    pub fn items(&self) -> Items {
        let db = self.main_db();
        let mut q = db
            .prepare(
                "SELECT c.remote, i.key, i.validator FROM items i
                 JOIN collections c ON c.id = i.collection
                 WHERE i.tombstone = 0 AND c.gone = 0",
            )
            .expect("prepare");
        q.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))
            .expect("items")
            .collect::<Result<_, _>>()
            .expect("items")
    }

    /// Fake requests since the last (re)start, tokens decoded.
    pub fn since_start(&self) -> Vec<String> {
        self.fake.requests()[self.mark..]
            .iter()
            .map(|r| unhex(r))
            .collect()
    }

    /// Collections with their cursors, for failure messages.
    pub fn collections(&self) -> Vec<String> {
        let db = self.main_db();
        let mut q = db
            .prepare("SELECT remote, cursor, active_read, read_complete, coverage FROM collections")
            .expect("prepare");
        q.query_map([], |r| {
            let (remote, cursor, read, complete, cov): (
                String,
                Option<Vec<u8>>,
                Option<i64>,
                i64,
                i64,
            ) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            let cursor = cursor.map(|c| String::from_utf8_lossy(&c).into_owned());
            Ok(format!(
                "{remote} cursor {cursor:?} read {read:?} complete {complete} coverage {cov}"
            ))
        })
        .expect("collections")
        .collect::<Result<_, _>>()
        .expect("collections")
    }

    /// [`super::channels_open`] of the running node's `control.db`, which
    /// the store opens safely beside another process.
    pub fn channels_open(&self) -> bool {
        let control = SqliteControl::open(&self.data().join("control.db")).expect("control");
        let t = self.tenant.parse().expect("tenant id");
        super::channels_open(&control, t, &self.fake)
    }

    /// Rows of the job queue, for failure messages.
    pub fn jobs(&self) -> Vec<String> {
        let db = self.control_db();
        let mut q = db
            .prepare(
                "SELECT id, lane, kind, due, dedup, lease_until, attempts FROM jobs ORDER BY id",
            )
            .expect("prepare");
        q.query_map([], |r| {
            let (id, lane, kind, due, dedup, until, attempts): (
                i64,
                String,
                String,
                i64,
                Option<String>,
                Option<i64>,
                i64,
            ) = (
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            );
            let now = jiff::Timestamp::now().as_microsecond();
            Ok(format!(
                "{id} lane {lane} {kind} due {:+}s {dedup:?} lease {:?} attempts {attempts}",
                (due - now) / 1_000_000,
                until.map(|u| (u - now) / 1_000_000)
            ))
        })
        .expect("jobs")
        .collect::<Result<_, _>>()
        .expect("jobs")
    }

    /// The whole journal, in `seq` order.
    pub fn journal(&self) -> Vec<Change> {
        journal(&self.main_db())
    }

    /// Waits until the store holds what the fake does and `extra` holds.
    pub async fn converge(&self, timeout: Duration, mut extra: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let (want, have) = (self.expected(), self.items());
            if want == have && extra(self) {
                return;
            }
            if Instant::now() > deadline {
                let missing: Vec<_> = want
                    .iter()
                    .filter(|(k, v)| have.get(*k) != Some(v))
                    .take(5)
                    .collect();
                let extra: Vec<_> = have
                    .iter()
                    .filter(|(k, v)| want.get(*k) != Some(v))
                    .take(5)
                    .collect();
                panic!(
                    "no convergence in {timeout:?}: {} wanted, {} held; missing or stale {missing:?}; \
                     extra or stale {extra:?}\njobs {:#?}\nfake channels {:?}\nrequests since start {:#?}\ncollections {:#?}\n--- node log ---\n{}",
                    want.len(),
                    have.len(),
                    self.jobs(),
                    self.fake.channels(),
                    self.since_start(),
                    self.collections(),
                    self.node.as_ref().map_or(String::new(), |n| n.tail(60)),
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Decodes the fake's hex page and sync tokens in a request line.
fn unhex(r: &str) -> String {
    let mut out = String::new();
    for part in r.split('&') {
        if !out.is_empty() {
            out.push('&');
        }
        match part.split_once("Token=") {
            Some((k, v)) => {
                let bytes: Option<Vec<u8>> = (0..v.len() / 2)
                    .map(|i| u8::from_str_radix(v.get(2 * i..2 * i + 2)?, 16).ok())
                    .collect();
                let v = bytes.map_or(v.to_owned(), |b| String::from_utf8_lossy(&b).into_owned());
                out.push_str(&format!("{k}Token={v}"));
            }
            None => out.push_str(part),
        }
    }
    out
}

/// A read-write connection used only for reading (a read-only one cannot
/// recover a WAL left by a killed writer).
pub fn open(path: &Path) -> Connection {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    c.busy_timeout(Duration::from_secs(10))
        .expect("busy timeout");
    c
}

pub fn journal(db: &Connection) -> Vec<Change> {
    let mut q = db
        .prepare("SELECT seq, kind, target, op FROM changes ORDER BY seq")
        .expect("prepare");
    q.query_map([], |r| {
        let (seq, kind, target, op): (i64, i64, [u8; 16], i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        Ok(Change {
            seq: Seq(seq as u64),
            target: match kind {
                0 => ChangeTarget::Entity(EntityId::from_bytes(target)),
                1 => ChangeTarget::Placement(PlacementId::from_bytes(target)),
                _ => ChangeTarget::Collection(CollectionId::from_bytes(target)),
            },
            op: match op {
                0 => ChangeOp::Created,
                1 => ChangeOp::Updated,
                _ => ChangeOp::Deleted,
            },
        })
    })
    .expect("journal")
    .collect::<Result<_, _>>()
    .expect("journal")
}

/// Store invariants of plan 6.3 that hold at rest: one item per remote key,
/// a live entity behind every live item and a live item behind every live
/// entity, `entities.seq` the entity's last journal entry, and no job lease
/// expired, longer than the engine's 60 s term, or taken before the last
/// restart.
pub fn check_store(w: &World) {
    check_dbs(&w.main_db(), &w.control_db(), w.started);
}

/// [`check_store`] over a tenant's `main.db` and `control.db`, the node
/// (re)started at `started` (microseconds).
pub fn check_dbs(db: &Connection, ctl: &Connection, started: i64) {
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).expect(sql) };
    let checks = [
        (
            "keys with more than one item",
            "SELECT count(*) FROM (SELECT 1 FROM items GROUP BY collection, key HAVING count(*) > 1)",
        ),
        (
            "live items of a missing or deleted entity",
            "SELECT count(*) FROM items i LEFT JOIN entities e ON e.id = i.entity
             WHERE i.tombstone = 0 AND (e.id IS NULL OR e.tombstone = 1)",
        ),
        (
            "live entities without a live item",
            "SELECT count(*) FROM entities e WHERE e.tombstone = 0
             AND NOT EXISTS (SELECT 1 FROM items i WHERE i.entity = e.id AND i.tombstone = 0)",
        ),
        (
            "entities with more than one live item",
            "SELECT count(*) FROM (SELECT 1 FROM items WHERE tombstone = 0
             GROUP BY entity HAVING count(*) > 1)",
        ),
        (
            "entities whose seq is not their last journal entry",
            "SELECT count(*) FROM entities e WHERE e.seq IS NOT
             (SELECT max(seq) FROM changes c WHERE c.kind = 0 AND c.target = e.id)",
        ),
        (
            "journal entries above the AUTOINCREMENT high-water mark",
            "SELECT count(*) FROM changes WHERE seq >
             (SELECT seq FROM sqlite_sequence WHERE name = 'changes')",
        ),
    ];
    for (what, sql) in checks {
        assert_eq!(count(sql), 0, "{what}");
    }
    let now = jiff::Timestamp::now().as_microsecond();
    let leases: i64 = ctl
        .query_row(
            // A lease from before the restart ends before `started` + 60 s;
            // one taken after it, at or after that.
            "SELECT count(*) FROM jobs WHERE lease IS NOT NULL
             AND (lease_until < ?1 - 1000000 OR lease_until > ?1 + 61000000
                  OR lease_until < ?2 + 60000000)",
            [now, started],
            |r| r.get(0),
        )
        .expect("jobs");
    assert_eq!(
        leases, 0,
        "jobs with an expired, overlong or pre-restart lease"
    );
}

/// A client reading `/v1/changes` from 0 through every crash: by polling, or
/// only when `/v1/stream` announces a new head.
pub struct Follower {
    pub seen: Arc<Mutex<Seen>>,
    sse: bool,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
pub struct Seen {
    /// `polling` or `sse`, for log lines.
    kind: &'static str,
    pub cursor: u64,
    pub log: BTreeMap<u64, Change>,
    pub errors: Vec<String>,
    /// The last head the stream announced and the client read up to.
    pub announced: u64,
    /// `/v1/changes` reads failed in a row (node down, 503, timeout).
    pub page_failures: u64,
    /// Streams failed in a row (connect error, 503, no answer, silence).
    pub stream_failures: u64,
    /// Requests given up on and silent streams, over the whole run.
    pub timeouts: u64,
    /// The most recent failure, possibly long past.
    pub last_failure: String,
}

impl Seen {
    fn new(kind: &'static str) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            kind,
            ..Self::default()
        }))
    }

    fn failed(&mut self, stream: bool, what: String) {
        if stream {
            self.stream_failures += 1;
        } else {
            self.page_failures += 1;
        }
        self.last_failure = what;
    }

    /// A failure the client gave up waiting on; logged, so that a passing
    /// run still shows the node hanging.
    fn timed_out(&mut self, stream: bool, what: String, started: Instant) {
        self.timeouts += 1;
        let (kind, seq, took) = (self.kind, self.cursor, started.elapsed());
        eprintln!("follower: {kind} at seq {seq}: {what}, gave up after {took:?}");
        self.failed(stream, what);
    }
}

/// Bound of one `/v1/changes` request or stream connect, well below the
/// tests' settle windows and the node's 30 s `REQUEST_TIMEOUT`: a hung
/// request is dropped and retried instead of eating the window.
const REQUEST: Duration = Duration::from_secs(5);
/// Longest silence on a stream before it reconnects: above the node's 15 s
/// SSE keep-alive.
const STREAM_IDLE: Duration = Duration::from_secs(20);

impl Follower {
    /// Polls `/v1/changes`.
    pub fn spawn(api: Api, key: String) -> Self {
        let seen = Seen::new("polling");
        let s = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                if read_page(&api, &key, &s).await != Some(true) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        Self {
            seen,
            sse: false,
            task,
        }
    }

    /// Follows `/v1/stream`, reconnecting with `Last-Event-ID` after every
    /// crash, and reads `/v1/changes` up to each announced head.
    pub fn sse(api: Api, key: String) -> Self {
        let seen = Seen::new("sse");
        let s = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                follow_stream(&api, &key, &s).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        Self {
            seen,
            sse: true,
            task,
        }
    }

    /// Everything the client read is still in the journal, unchanged, and
    /// the client has read up to the journal's end (announced by the stream,
    /// for an SSE client).
    pub fn check(&self, journal: &[Change]) {
        let s = self.seen.lock().expect("seen");
        assert!(s.errors.is_empty(), "follower: {:?}", s.errors);
        let by_seq: BTreeMap<u64, &Change> = journal.iter().map(|c| (c.seq.0, c)).collect();
        for (seq, c) in &s.log {
            assert_eq!(
                by_seq.get(seq),
                Some(&c),
                "the client read seq {seq} as {c:?}"
            );
        }
        assert_eq!(
            s.log.len(),
            journal.len(),
            "the client skipped journal entries"
        );
        if self.sse {
            assert_eq!(s.announced, head(journal), "the stream skipped the head");
        }
    }

    /// Whether the client has read up to `head` (and, over SSE, heard of it).
    pub fn at(&self, head: u64) -> bool {
        let s = self.seen.lock().expect("seen");
        s.cursor == head && (!self.sse || s.announced == head)
    }

    /// Where the client is, why it may not be further, and its timeouts so
    /// far: for a stall message and the end of a run.
    pub fn state(&self) -> String {
        let s = self.seen.lock().expect("seen");
        let n = |n: u64, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let mut out = format!("{} follower at seq {}", s.kind, s.cursor);
        if self.sse {
            out += &format!(", announced {}", s.announced);
        }
        out += &format!(", {} in a row", n(s.page_failures, "failed page read"));
        if self.sse {
            out += &format!(", {} in a row", n(s.stream_failures, "failed stream"));
        }
        let last = if s.last_failure.is_empty() {
            "none"
        } else {
            &s.last_failure
        };
        out + &format!(
            ", {} in the run, last failure: {last}",
            n(s.timeouts, "timeout")
        )
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Reads one page of `/v1/changes` after the client's cursor: whether more
/// follow, `None` while the node is down.
async fn read_page(api: &Api, key: &str, s: &Mutex<Seen>) -> Option<bool> {
    let since = s.lock().expect("seen").cursor;
    let failed = |what: String| {
        s.lock()
            .expect("seen")
            .failed(false, format!("changes since {since}: {what}"))
    };
    let started = Instant::now();
    match tokio::time::timeout(REQUEST, api.changes(key, since, 1000)).await {
        Ok(Ok((200, v))) => {
            let page: ChangesPage = serde_json::from_value(v).expect("changes page");
            let mut s = s.lock().expect("seen");
            s.page_failures = 0;
            for c in page.changes {
                if c.seq.0 <= s.cursor {
                    let e = format!("seq {} after cursor {}", c.seq.0, s.cursor);
                    s.errors.push(e);
                }
                s.cursor = c.seq.0;
                s.log.insert(c.seq.0, c);
            }
            Some(page.more)
        }
        Ok(Ok((status, v))) if status != 503 => {
            let e = format!("since {since}: {status} {v}");
            s.lock().expect("seen").errors.push(e);
            Some(false)
        }
        // The node is down, restarting or busy: retried.
        Ok(Ok((status, v))) => {
            failed(format!("{status} {v}"));
            None
        }
        Ok(Err(e)) => {
            failed(e.to_string());
            None
        }
        Err(_) => {
            let what = format!("changes since {since}: no answer");
            s.lock().expect("seen").timed_out(false, what, started);
            None
        }
    }
}

/// One connection of an SSE client; returns when the node drops it.
async fn follow_stream(api: &Api, key: &str, s: &Mutex<Seen>) {
    let error = |e: String| s.lock().expect("seen").errors.push(e);
    let last = s.lock().expect("seen").announced;
    let mut req = api
        .http
        .get(format!("{}/v1/stream", api.base))
        .bearer_auth(key);
    if last > 0 {
        req = req.header("last-event-id", last.to_string());
    }
    let failed = |what: &str| {
        s.lock()
            .expect("seen")
            .failed(true, format!("stream after {last}: {what}"))
    };
    let timed_out = |what: &str, started| {
        s.lock()
            .expect("seen")
            .timed_out(true, format!("stream after {last}: {what}"), started)
    };
    let started = Instant::now();
    let mut resp = match tokio::time::timeout(REQUEST, req.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => return failed(&e.to_string()),
        Err(_) => return timed_out("no answer", started),
    };
    match resp.status().as_u16() {
        200 => s.lock().expect("seen").stream_failures = 0,
        503 => return failed("503"),
        status => return error(format!("stream after {last}: {status}")),
    }
    let mut buf = String::new();
    loop {
        let started = Instant::now();
        let chunk = match tokio::time::timeout(STREAM_IDLE, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            // The node dropped the connection.
            Ok(_) => return,
            Err(_) => return timed_out("silent, reconnecting", started),
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(i) = buf.find("\n\n") {
            let ev: String = buf.drain(..i + 2).collect();
            // Keep-alive comments carry no id.
            let Some(id) = ev.lines().find_map(|l| l.strip_prefix("id: ")) else {
                continue;
            };
            let id: u64 = id.trim().parse().expect("event id");
            let last = s.lock().expect("seen").announced;
            // Without `Last-Event-ID` the stream starts at the current head.
            if last > 0 && id <= last {
                error(format!("stream announced {id} after {last}"));
            }
            while s.lock().expect("seen").cursor < id {
                match read_page(api, key, s).await {
                    None => return,
                    Some(false) if s.lock().expect("seen").cursor < id => {
                        let cursor = s.lock().expect("seen").cursor;
                        return error(format!("stream announced {id}, journal ends at {cursor}"));
                    }
                    Some(_) => {}
                }
            }
            // Only a head read up to counts: a reconnect resends any later one.
            s.lock().expect("seen").announced = id;
        }
    }
}

/// Head of a journal (0 when empty).
pub fn head(journal: &[Change]) -> u64 {
    journal.last().map_or(0, |c| c.seq.0)
}
