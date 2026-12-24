//! Resource costs of the node (docs/research/perf-baseline-2026-12.md): CPU,
//! memory, disk writes and provider traffic of C1 the idle node, C2 one
//! poll, C3 imports, bursts and writes, C4 sustained updates and C5 the
//! same over Radicale. They only report, and run only when `--only` names
//! them. Each measured phase is also a JSON line on stderr with its
//! `CLOCK_BOOTTIME` bounds, to cut a profile or a trace by.
//!
//! Disk numbers need `TMPDIR` on a real filesystem: tmpfs has no `write_bytes`
//! and syncs for free.

use std::collections::BTreeMap;

use musubi_testkit::radicale::Radicale;
use musubi_testkit::wal::{between_writes, zeros_ahead};

use super::wire::{Sum, Wire};
use super::writes::{Writer, collection, create, next, synced};
use super::*;

/// The node's counters at one moment.
pub(super) struct Usage {
    at: Instant,
    /// Seconds since boot.
    boot: f64,
    cpu_ms: u64,
    /// Bytes handed to `write`, `writev` and `pwrite`: files, thread wake-ups
    /// and vectored socket writes, but not `send`.
    wrote: u64,
    /// Length of the WAL of each `main.db`, the same before and after `wrote`
    /// was read, so zeros are in both or in neither. `None` if they never were.
    wals: Option<BTreeMap<PathBuf, u64>>,
    /// Bytes the kernel sent to the block device for the node.
    disk: u64,
}

fn proc_file(n: &Node, name: &str) -> String {
    std::fs::read_to_string(format!("/proc/{}/{name}", n.daemon.pid())).expect("/proc")
}

/// The number after `field` in a `/proc` file of `name: value` lines.
pub(super) fn field(text: &str, field: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .expect(field)
}

/// Readings of [`settled`] before it gives up.
const READINGS: usize = 100;

/// The first `value` read between two equal `lengths` that are `whole`, and
/// those lengths; `None` with the last value if none of [`READINGS`] was so. A
/// write stopped mid-way leaves equal lengths too, with its bytes in no counter.
fn settled<L: PartialEq, V>(
    mut lengths: impl FnMut() -> L,
    whole: impl Fn(&L) -> bool,
    mut value: impl FnMut() -> V,
) -> (Option<L>, V) {
    let mut before = lengths();
    for left in (0..READINGS).rev() {
        let v = value();
        let after = lengths();
        if after == before && whole(&after) {
            return (Some(after), v);
        }
        if left == 0 {
            return (None, v);
        }
        before = after;
    }
    unreachable!("the last reading returns")
}

impl Usage {
    pub(super) fn now(n: &Node) -> Self {
        let wals = || {
            let mut wals = paths(n);
            wals.retain(|p, _| p.ends_with("main.db-wal"));
            wals
        };
        let whole = |wals: &BTreeMap<_, u64>| wals.values().all(|len| between_writes(*len));
        let (wals, io) = settled(wals, whole, || proc_file(n, "io"));
        let stat = proc_file(n, "stat");
        // Fields after the parenthesised name; utime and stime are 14 and 15.
        let (_, rest) = stat.rsplit_once(") ").expect("stat");
        let ticks: u64 = rest
            .split(' ')
            .skip(11)
            .take(2)
            .map(|v| v.parse::<u64>().expect("ticks"))
            .sum();
        let up = std::fs::read_to_string("/proc/uptime").expect("uptime");
        Self {
            at: Instant::now(),
            boot: up
                .split(' ')
                .next()
                .and_then(|v| v.parse().ok())
                .expect("uptime"),
            // USER_HZ is 100 on every Linux ABI Rust supports.
            cpu_ms: ticks * 10,
            wrote: field(&io, "wchar:"),
            wals,
            disk: field(&io, "write_bytes:"),
        }
    }
}

/// What one phase cost.
pub(super) struct Cost {
    pub(super) secs: f64,
    pub(super) cpu_ms: f64,
    pub(super) wrote: f64,
    disk: f64,
    net: BTreeMap<String, Sum>,
    /// The part of `wrote` that is zeros written ahead of the WAL of `main.db`,
    /// or why it is not known.
    zeros: Result<f64, &'static str>,
}

/// The zeros the node wrote ahead of its WALs between the two moments.
fn zeros(n: &Node, from: &Usage, to: &Usage) -> Result<f64, &'static str> {
    let ahead = n.daemon.writes_wal_ahead();
    if !ahead.ok_or("cannot compare: the node does not say whether it writes zeros ahead")? {
        return Ok(0.0);
    }
    let (Some(from), Some(to)) = (&from.wals, &to.wals) else {
        return Err("cannot compare: a WAL was being written at every reading");
    };
    let mut sum = 0;
    for (path, len) in to {
        let was = from.get(path).copied().unwrap_or(0);
        sum += zeros_ahead(path, was, *len)
            .expect("WAL")
            .ok_or("cannot compare: zeros written ahead not told from frames")?;
    }
    Ok(sum as f64)
}

impl Cost {
    /// The cost since `from`, logged under `id` and `phase`.
    pub(super) fn since(n: &Node, wire: Option<&Wire>, from: Usage, id: &str, phase: &str) -> Self {
        let to = Usage::now(n);
        let more = |to: u64, from: u64| to.checked_sub(from).expect("a counter went back") as f64;
        let c = Self {
            secs: (to.at - from.at).as_secs_f64(),
            cpu_ms: more(to.cpu_ms, from.cpu_ms),
            wrote: more(to.wrote, from.wrote),
            disk: more(to.disk, from.disk),
            net: wire.map(Wire::take).unwrap_or_default(),
            zeros: zeros(n, &from, &to),
        };
        let net: Value = c
            .net
            .iter()
            .map(|(k, s)| (k.clone(), json!([s.requests, s.up, s.down])))
            .collect::<serde_json::Map<_, _>>()
            .into();
        let mem = proc_file(n, "status");
        eprintln!(
            "{}",
            json!({
                "id": id, "phase": phase, "boot": [from.boot, to.boot], "secs": c.secs,
                "cpu_ms": c.cpu_ms, "wrote": c.wrote, "zeros": c.zeros.ok(), "disk": c.disk, "net": net,
                "rss_kib": field(&mem, "VmRSS:"), "anon_kib": field(&mem, "RssAnon:"),
                "files": files(n),
            })
        );
        c
    }

    /// Bytes written without the zeros, or why they are not known. The zeros
    /// come in steps that double the file, so a phase has all of a step or
    /// none of it.
    pub(super) fn commits(&self) -> Result<f64, &'static str> {
        let commits = self.wrote - self.zeros?;
        assert!(commits >= 0.0, "{commits} bytes written without the zeros");
        Ok(commits)
    }

    pub(super) fn total(&self) -> Sum {
        let mut t = Sum::default();
        self.net.values().for_each(|s| t.add(*s));
        t
    }

    /// A report row of the cost per `unit`, `count` of them.
    fn row(&self, id: &'static str, what: &str, count: usize, unit: &str) -> Row {
        let per = |v: f64| v / count as f64;
        let t = self.total();
        Row {
            id,
            what: format!(
                "{what}: {count} {unit} in {:.2} s; per {unit} {:.1} KiB written, {:.1} KiB to disk, {:.2} requests, {:.1} KiB up, {:.1} KiB down",
                self.secs,
                per(self.wrote) / 1024.0,
                per(self.disk) / 1024.0,
                per(t.requests as f64),
                per(t.up as f64) / 1024.0,
                per(t.down as f64) / 1024.0,
            ),
            value: format!("{:.3} ms CPU", per(self.cpu_ms)),
            budget: "report".into(),
            verdict: Verdict::Ok,
        }
    }
}

/// Bytes of the data directory by file name, summed over the tenants.
fn files(n: &Node) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for (path, len) in paths(n) {
        let name = path.file_name().expect("a file").to_string_lossy();
        *out.entry(name.into_owned()).or_default() += len;
    }
    out
}

/// Bytes of each file of the data directory.
fn paths(n: &Node) -> BTreeMap<PathBuf, u64> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![n.dir.path().join("data")];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).expect("data dir").flatten() {
            // A file may go between the listing and the call (a WAL segment).
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                dirs.push(e.path());
            } else {
                out.insert(e.path(), m.len());
            }
        }
    }
    out
}

/// The provider behind a run.
enum Remote {
    Google,
    Dav(FakeDav),
    Radicale(Box<Radicale>),
}

/// N accounts (one tenant each) over the same M collections of K objects.
pub(super) struct Load {
    pub(super) n: Node,
    wire: Wire,
    remote: Remote,
    pub(super) cols: Vec<String>,
    accounts: Vec<Tenant>,
}

/// The fakes and the node stop one after the other, so the node may still
/// call a provider that is gone.
impl Drop for Load {
    fn drop(&mut self) {
        self.wire.stop();
    }
}

/// The node's configuration with every bound of the interest-free level at
/// `every` seconds.
fn polling(every: f64) -> Value {
    json!({ "normal": { "min": every, "max": every } })
}

pub(super) async fn google_load(o: &Opts, cols: u32, objects: u32, every: f64) -> Load {
    let fake = google::Config {
        seed: Seed {
            seed: 21,
            calendars: cols - 1,
            events: objects,
        },
        ..google::Config::default()
    };
    let mut wire = None;
    let n = Node::start_with(&o.syncd, fake, |c| {
        c["sync"] = polling(every);
        let g = &mut c["google"];
        let (w, _) = Wire::before(g["api_base"].as_str().expect("url"));
        for k in ["api_base", "tasks_api_base", "people_api_base"] {
            g[k] = w.rewrite(g[k].as_str().expect("url")).into();
        }
        wire = Some(w);
    })
    .await;
    let cols = n.fake.calendars();
    Load {
        n,
        wire: wire.expect("configured"),
        remote: Remote::Google,
        cols,
        accounts: Vec::new(),
    }
}

fn uid(i: usize) -> String {
    format!("cost-{i}")
}

/// Event `i`, near today; `rev` makes an update differ.
fn body(i: usize, rev: usize) -> String {
    let at = jiff::Timestamp::now() + SignedDuration::from_hours((i % 2000) as i64);
    vevent(&uid(i), at).replace(
        "SUMMARY:",
        &format!("LOCATION:Room {}\r\nSUMMARY:r{rev} ", i % 17),
    )
}

async fn dav_load(o: &Opts, remote: Remote, cols: usize, objects: usize, every: f64) -> Load {
    let mkcol = "<?xml version=\"1.0\"?><D:mkcol xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:set><D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop></D:set></D:mkcol>";
    let mut paths = Vec::new();
    for c in 0..cols {
        paths.push(match &remote {
            Remote::Dav(f) => {
                f.add_collection(Kind::Calendar(&["VEVENT"]), &format!("c{c}"), "Cost")
            }
            Remote::Radicale(r) => r.mkcol(&format!("/alice/c{c}/"), mkcol).await,
            Remote::Google => unreachable!("google_load"),
        });
    }
    let url = match &remote {
        Remote::Dav(f) => f.server_url(),
        Remote::Radicale(r) => r.url(),
        Remote::Google => unreachable!("google_load"),
    };
    let (n, _) = dav_node(o, polling(every)).await;
    let (wire, _) = Wire::before(&url);
    let l = Load {
        n,
        wire,
        remote,
        cols: paths,
        accounts: Vec::new(),
    };
    for c in 0..cols {
        for i in 0..objects {
            l.put(c, i, 0).await;
        }
    }
    l
}

impl Load {
    pub(super) async fn put(&self, col: usize, i: usize, rev: usize) {
        let (path, name) = (&self.cols[col], format!("{}.ics", uid(i)));
        match &self.remote {
            Remote::Google => {
                let at = epoch() + SignedDuration::from_hours((i % 2000) as i64);
                let mut e = event(&format!("r{rev} {}", uid(i)), at, None);
                e["id"] = json!(format!("cost{i:06}"));
                e["location"] = json!(format!("Room {}", i % 17));
                self.n.fake.put_event(path, e);
            }
            Remote::Dav(f) => {
                f.put(path, &name, &body(i, rev));
            }
            Remote::Radicale(r) => {
                r.put(path, &name, &body(i, rev)).await;
            }
        }
    }

    pub(super) async fn delete(&self, col: usize, i: usize) {
        let path = format!("{}{}.ics", self.cols[col], uid(i));
        match &self.remote {
            Remote::Google => self
                .n
                .fake
                .delete_event(&self.cols[col], &format!("cost{i:06}")),
            Remote::Dav(f) => f.delete(&path),
            Remote::Radicale(r) => r.delete(&path).await,
        }
    }

    /// Connects `count` more accounts and waits for their full reads.
    pub(super) async fn connect(&mut self, count: usize) {
        let new = self.accounts.len();
        for _ in 0..count {
            let t = self.n.tenant().await;
            match &self.remote {
                Remote::Google => {
                    self.n.api.connect(&t.admin).await;
                }
                Remote::Dav(f) => self.connect_dav(&t, &f.server_url()).await,
                Remote::Radicale(r) => self.connect_dav(&t, &r.url()).await,
            }
            self.accounts.push(t);
        }
        for t in &self.accounts[new..] {
            self.n.full(t, Duration::from_secs(1800)).await;
        }
    }

    async fn connect_dav(&self, t: &Tenant, url: &str) {
        let body = json!({
            "profile": "generic", "server_url": self.wire.rewrite(url),
            "username": "alice", "password": "secret",
        });
        let (s, v) = self
            .n
            .api
            .call("POST", "/v1/accounts/dav", Some(&t.admin), Some(body))
            .await
            .expect("connect");
        assert_eq!(s, 200, "connect: {v}");
    }

    /// The cost of what `change` does to the provider until every account's
    /// journal has grown by `grow`.
    pub(super) async fn burst(
        &self,
        id: &'static str,
        phase: &str,
        grow: usize,
        change: impl AsyncFnOnce(),
    ) -> Cost {
        let mut followers = Vec::new();
        for t in &self.accounts {
            let last = self.n.head(t).await;
            followers.push((Sse::open(&self.n.api, &t.read).await, last + grow as u64));
        }
        let told = self.told();
        self.wire.take();
        let from = Usage::now(&self.n);
        change().await;
        for (sse, until) in &mut followers {
            sse.past(*until - 1).await;
        }
        self.pushed(told + grow * self.accounts.len()).await;
        Cost::since(&self.n, Some(&self.wire), from, id, phase)
    }

    /// How many change notifications the fake Google has delivered.
    fn told(&self) -> usize {
        let all = self.n.fake.deliveries();
        all.iter().filter(|d| d.state == "exists").count()
    }

    /// Waits until the fake Google has delivered `count` change notifications
    /// (one per change and account, one at a time): a phase pays for its own
    /// webhooks, and none is left for the next one.
    async fn pushed(&self, count: usize) {
        if !matches!(self.remote, Remote::Google) {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.told() < count {
            assert!(Instant::now() < deadline, "{} of {count}", self.told());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The cost of `secs` seconds in which nothing changes.
    pub(super) async fn quiet(&self, id: &str, phase: &str, secs: f64) -> Cost {
        self.wire.take();
        let from = Usage::now(&self.n);
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        Cost::since(&self.n, Some(&self.wire), from, id, phase)
    }
}

/// C1: the node with sleeping accounts, where only the scheduler and the
/// checkpointer run, and a restart over its data.
pub(super) async fn c1(o: &Opts) -> Vec<Row> {
    let steps: &[usize] = if o.smoke {
        &[0, 2]
    } else {
        &[0, 1, 16, 64, 256]
    };
    let secs = if o.smoke { 2.0 } else { 30.0 };
    let mut l = google_load(o, 1, 50, 21_600.0).await;
    let mut rows = Vec::new();
    for &accounts in steps {
        l.connect(accounts - l.accounts.len()).await;
        // The catch-up reads after the full ones. A full run also waits out the
        // writers' idle stop (30 s); a smoke run measures with them open.
        tokio::time::sleep(Duration::from_secs_f64(secs + 5.0)).await;
        let c = l.quiet("C1", &format!("idle {accounts}"), secs).await;
        rows.push(Row {
            id: "C1",
            what: format!(
                "idle node, {accounts} sleeping accounts: {:.1} KiB/s written, {:.1} KiB/s to disk, {} requests, RSS {:.1} MiB",
                c.wrote / c.secs / 1024.0,
                c.disk / c.secs / 1024.0,
                c.total().requests,
                l.n.proc_status("VmRSS:") as f64 / 1024.0,
            ),
            value: format!("{:.2} ms CPU/s", c.cpu_ms / c.secs),
            budget: "report".into(),
            verdict: Verdict::Ok,
        });
    }
    let cfg = l.n.dir.path().join("config.json");
    let mut runs = Vec::new();
    for _ in 0..if o.smoke { 1 } else { 5 } {
        l.n.daemon.kill();
        let t0 = Instant::now();
        l.n.daemon = tokio::task::block_in_place(|| Daemon::serve(&o.syncd, &cfg, &[]));
        runs.push(t0.elapsed());
    }
    rows.push(Row {
        id: "C1",
        what: format!(
            "SIGKILL → listening again with {} tenants, worst of {}",
            l.accounts.len(),
            runs.len()
        ),
        value: ms(pct(&runs, 1.0)),
        budget: "report".into(),
        verdict: Verdict::Ok,
    });
    rows
}

/// C2: one poll of an unchanged collection by what the server supports. The
/// idle node's own cost (measured first) is taken off.
pub(super) async fn c2(o: &Opts) -> Vec<Row> {
    let (accounts, objects, secs) = if o.smoke {
        (2, 20, 3.0)
    } else {
        (8, 500, 30.0)
    };
    let every = if o.smoke { 0.5 } else { 1.0 };
    let mut rows = Vec::new();
    let variants: [(&str, &[Quirk]); 4] = [
        ("sync-token", &[]),
        ("ctag", &[Quirk::NoSync]),
        ("ETag listing", &[Quirk::NoSync, Quirk::NoCtag]),
        ("no ETag", &[Quirk::NoSync, Quirk::NoCtag, Quirk::NoEtag]),
    ];
    for (name, quirks) in variants {
        let (c, polls) = self::polls(o, "C2", name, quirks, (accounts, objects), every, secs).await;
        let what = format!("poll, {name}, {objects} unchanged events");
        rows.push(c.row("C2", &what, polls, "poll"));
    }
    rows
}

/// The cost of `secs` seconds of polls every `every` seconds by `accounts` of
/// a collection of `objects`, without the idle node's own, and their number.
pub(super) async fn polls(
    o: &Opts,
    id: &'static str,
    name: &str,
    quirks: &[Quirk],
    (accounts, objects): (usize, usize),
    every: f64,
    secs: f64,
) -> (Cost, usize) {
    let fake = FakeDav::start(DavConfig::default())
        .await
        .expect("fake dav");
    let mut l = dav_load(o, Remote::Dav(fake), 1, objects, every).await;
    if let Remote::Dav(f) = &l.remote {
        quirks.iter().for_each(|q| f.quirk(&l.cols[0], *q));
    }
    let idle = l.quiet(id, "idle", secs).await;
    l.connect(accounts).await;
    tokio::time::sleep(Duration::from_secs_f64(every * 3.0)).await;
    let mut c = l.quiet(id, name, secs).await;
    c.cpu_ms -= idle.cpu_ms;
    c.wrote -= idle.wrote;
    c.zeros = c.zeros.and_then(|z| Ok(z - idle.zeros?));
    c.disk -= idle.disk;
    // Each poll of the one collection is one request of its cheapest kind.
    let first = c
        .net
        .iter()
        .filter(|(k, _)| !k.contains("multiget"))
        .map(|(_, s)| s.requests)
        .max()
        .unwrap_or(0);
    (c, (first as usize).max(1))
}

/// The size of a C3 or C5 run.
struct Size {
    accounts: usize,
    cols: usize,
    objects: usize,
    burst: usize,
    writes: usize,
}

/// Import, bursts of creates, updates and deletes, single updates and writes
/// through the API over `l`.
async fn operations(id: &'static str, name: &str, mut l: Load, s: &Size) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut row = |c: Cost, phase: &str, count, unit| {
        rows.push(c.row(id, &format!("{name}, {phase}"), count, unit));
    };
    l.wire.take();
    let from = Usage::now(&l.n);
    l.connect(s.accounts).await;
    let c = Cost::since(&l.n, Some(&l.wire), from, id, &format!("{name} import"));
    row(c, "import", s.accounts * s.cols * s.objects, "event");
    // The delta that follows each full read, before the first burst.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let ops = s.accounts * s.cols * s.burst;
    let span = s.objects..s.objects + s.burst;
    for (phase, rev) in [("create", 0), ("update", 1)] {
        let c = l
            .burst(
                id,
                &format!("{name} {phase}"),
                s.cols * s.burst,
                async || {
                    for col in 0..s.cols {
                        for i in span.clone() {
                            l.put(col, i, rev).await;
                        }
                    }
                },
            )
            .await;
        row(c, &format!("burst of {phase}s"), ops, "change");
    }
    let c = l
        .burst(
            id,
            &format!("{name} delete"),
            s.cols * s.burst,
            async || {
                for col in 0..s.cols {
                    for i in span.clone() {
                        l.delete(col, i).await;
                    }
                }
            },
        )
        .await;
    row(c, "burst of deletes", ops, "change");
    let from = Usage::now(&l.n);
    let mut net = BTreeMap::<String, Sum>::new();
    for rev in 0..s.writes {
        let one = l
            .burst(id, &format!("{name} single"), 1, async || {
                l.put(0, 0, rev + 2).await;
            })
            .await;
        for (k, v) in one.net {
            net.entry(k).or_default().add(v);
        }
    }
    // The CPU of the whole run: one update is below the 10 ms of a tick.
    let mut c = Cost::since(&l.n, None, from, id, &format!("{name} singles"));
    c.net = net;
    row(c, "single updates", s.accounts * s.writes, "change");
    let mut writers = Vec::new();
    for t in &l.accounts {
        let col = collection(&l.n, t, "event").await;
        writers.push(Writer { t: t.clone(), col });
    }
    let told = l.told();
    l.wire.take();
    let from = Usage::now(&l.n);
    let mut took = Vec::new();
    for _ in 0..s.writes {
        for w in &writers {
            let b = create(&w.col, &format!("cost-w{}", next()));
            took.push(synced(&l.n, w, &b).await.0);
        }
    }
    // Every account reads the shared collection, so each write reaches them all.
    l.pushed(told + took.len() * l.accounts.len()).await;
    let c = Cost::since(&l.n, Some(&l.wire), from, id, &format!("{name} write"));
    let phase = format!(
        "API creates through to the provider (p50 {})",
        ms(pct(&took, 0.5))
    );
    row(c, &phase, took.len(), "write");
    rows
}

/// C3: operations over the fakes.
pub(super) async fn c3(o: &Opts) -> Vec<Row> {
    let s = if o.smoke {
        Size {
            accounts: 2,
            cols: 2,
            objects: 20,
            burst: 10,
            writes: 2,
        }
    } else {
        Size {
            accounts: 8,
            cols: 4,
            objects: 500,
            burst: 100,
            writes: 25,
        }
    };
    let fake = FakeDav::start(DavConfig::default())
        .await
        .expect("fake dav");
    let l = dav_load(o, Remote::Dav(fake), s.cols, s.objects, 1.0).await;
    let mut rows = operations("C3", "DAV", l, &s).await;
    let l = google_load(o, s.cols as u32, s.objects as u32, 3600.0).await;
    rows.extend(operations("C3", "Google", l, &s).await);
    rows
}

/// C4: 20 updates a second of the same 50 events: memory and file growth
/// while the number of entities stays the same.
pub(super) async fn c4(o: &Opts) -> Vec<Row> {
    let (rounds, per) = if o.smoke { (2, 40) } else { (10, 600) };
    let fake = google_load(o, 1, 50, 3600.0);
    let mut l = fake.await;
    for i in 0..50 {
        l.put(0, i, 0).await;
    }
    l.connect(1).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let main = l.n.dir.path().join("data/tenants");
    let main = rusqlite::Connection::open(main.join(&l.accounts[0].id).join("main.db"));
    let main = main.expect("main.db");
    // Its pages with those still in the WAL, which stay there for minutes.
    let size = || -> i64 {
        main.query_row(
            "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
            [],
            |r| r.get(0),
        )
        .expect("size of main.db")
    };
    let (rss, db) = (l.n.proc_status("VmRSS:"), size());
    let from = Usage::now(&l.n);
    l.wire.take();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let mut rev = 1;
    for round in 0..rounds {
        let start = Usage::now(&l.n);
        for _ in 0..per {
            tick.tick().await;
            l.put(0, rev % 50, rev).await;
            rev += 1;
        }
        Cost::since(&l.n, Some(&l.wire), start, "C4", &format!("round {round}"));
    }
    // The last changes.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let c = Cost::since(&l.n, None, from, "C4", "all");
    let updates = rounds * per;
    let mut row = c.row("C4", "sustained updates of 50 events", updates, "update");
    row.what = format!(
        "{}; main.db +{:.2} KiB per update ({} → {} KiB), RSS {:.1} → {:.1} MiB",
        row.what,
        (size() - db) as f64 / 1024.0 / updates as f64,
        db / 1024,
        size() / 1024,
        rss as f64 / 1024.0,
        l.n.proc_status("VmRSS:") as f64 / 1024.0,
    );
    vec![row]
}

/// C5: C3's operations over Radicale (`MUSUBI_RADICALE`).
pub(super) async fn c5(o: &Opts) -> Vec<Row> {
    let s = if o.smoke {
        Size {
            accounts: 1,
            cols: 1,
            objects: 10,
            burst: 5,
            writes: 2,
        }
    } else {
        Size {
            accounts: 2,
            cols: 2,
            objects: 200,
            burst: 50,
            writes: 10,
        }
    };
    let r = Remote::Radicale(Box::new(Radicale::start().await));
    let l = dav_load(o, r, s.cols, s.objects, 5.0).await;
    operations("C5", "Radicale", l, &s).await
}

#[cfg(test)]
mod tests {
    use super::{READINGS, between_writes, settled};
    use std::cell::Cell;

    /// A WAL that grows while the counter is read is read again, so its zeros
    /// are in both numbers.
    #[test]
    fn a_reading_during_growth_is_not_taken() {
        let (len, wrote) = (Cell::new(0), Cell::new(0));
        let mut left = 3;
        let got = settled(
            || len.get(),
            |_| true,
            || {
                if left > 0 {
                    left -= 1;
                    len.set(len.get() + 10);
                    wrote.set(wrote.get() + 10);
                }
                wrote.get()
            },
        );
        assert_eq!(got, (Some(30), 30));
    }

    /// Zeros stopped mid-way stand still in the length and are not yet in the
    /// counter.
    #[test]
    fn a_reading_with_a_partial_length_is_not_taken() {
        const MIB: u64 = 1 << 20;
        let (len, wrote) = (Cell::new(MIB + MIB / 2), Cell::new(0));
        let mut left = 3;
        let got = settled(
            || len.get(),
            |len| between_writes(*len),
            || {
                if left > 0 {
                    left -= 1;
                } else {
                    len.set(2 * MIB);
                    wrote.set(MIB);
                }
                wrote.get()
            },
        );
        assert_eq!(got, (Some(2 * MIB), MIB));
    }

    #[test]
    fn a_wal_that_always_grows_gives_no_lengths() {
        let len = Cell::new(0);
        let (lengths, _) = settled(|| len.get(), |_| true, || len.set(len.get() + 1));
        assert_eq!((lengths, len.get()), (None, READINGS));
    }
}
