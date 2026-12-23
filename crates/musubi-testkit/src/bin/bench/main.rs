//! Benchmarks B1–B7 (and B7n) of plan 6.5, D1, D2 and D4 of phase 2 plan 11.2
//! B3t of phase 2 plan 12.7 and the write benchmarks Z1–Z4, Z7 and Z8 of
//! phase 3 plan 12.2 (`writes.rs`, Z2 in `z2.rs`): the
//! release `musubi-syncd` binary as a child process over the fake Google or
//! DAV server, measured from the client side (HTTP over loopback included).
//! B8/B9 and D3 are crate benches (`musubi-google`, `musubi-recurrence`,
//! `musubi-ical`). W1–W3 (`counts.rs`) are counts with the same size and
//! limits in both modes. The resource costs C1–C5 (`cost.rs`) run only when named.
//!
//! `bench [--smoke] [--syncd PATH] [--only B1,D2,Z1,...]`
//!
//! `--smoke` runs small (and of the Z benchmarks only Z1, Z2, Z4 and Z7,
//! plan 12.1) against the budgets times [`smoke_factor`], loose enough for a
//! busy machine; without it the scale and budgets are plan 6.5's. Prints a
//! Markdown table; exits 1 when a budget is missed and 3 when none is, but the
//! disk was too slow to judge one, which `--smoke` never is.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jiff::SignedDuration;
use musubi_testkit::dav::{self, Config as DavConfig, FakeDav, Kind, Quirk};
use musubi_testkit::google::{self, FakeGoogle, Seed};
use musubi_testkit::harness::{ADMIN_KEY, Api, Daemon, Rng, Sse, config, free_addr};
use serde_json::{Value, json};
use tokio::sync::Mutex;

mod cost;
mod counts;
mod dav_sync;
mod disk;
mod resources;
mod wire;
mod writes;
mod z2;

use disk::Sync;

/// The engine's push coalescing window (`musubi_engine::COALESCE`).
const COALESCE: Duration = Duration::from_millis(150);

struct Opts {
    smoke: bool,
    syncd: PathBuf,
    only: Option<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Ok,
    Missed,
    /// The disk was too slow to judge the node: neither a pass nor a fail.
    NotValid,
}

impl Verdict {
    fn of(ok: bool) -> Self {
        if ok { Self::Ok } else { Self::Missed }
    }
}

struct Row {
    id: &'static str,
    what: String,
    value: String,
    budget: String,
    verdict: Verdict,
}

struct Node {
    fake: FakeGoogle,
    dir: tempfile::TempDir,
    api: Api,
    daemon: Daemon,
}

#[derive(Clone)]
struct Tenant {
    id: String,
    admin: String,
    read: String,
}

impl Node {
    async fn start(syncd: &Path, fake: google::Config) -> Self {
        Self::start_with(syncd, fake, |_| {}).await
    }

    /// [`Node::start`] with the configuration changed by `f`.
    async fn start_with(syncd: &Path, fake: google::Config, f: impl FnOnce(&mut Value)) -> Self {
        let fake = FakeGoogle::start(fake).await.expect("fake google");
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = free_addr();
        let cfg = dir.path().join("config.json");
        let mut c = config(addr, &dir.path().join("data"), &fake);
        f(&mut c);
        std::fs::write(&cfg, c.to_string()).expect("config");
        let daemon = tokio::task::block_in_place(|| Daemon::serve(syncd, &cfg, &[]));
        Self {
            fake,
            dir,
            api: Api::new(addr),
            daemon,
        }
    }

    async fn tenant(&self) -> Tenant {
        let id = self.api.tenant().await;
        let admin = self.api.key(&id, "admin").await;
        let read = self.api.key(&id, "read").await;
        Tenant { id, admin, read }
    }

    async fn get(&self, path: &str, key: &str) -> Value {
        let (s, v) = self
            .api
            .call("GET", path, Some(key), None)
            .await
            .expect("request");
        assert_eq!(s, 200, "GET {path}: {v}");
        v
    }

    /// Waits until every collection of the tenant is fully read.
    async fn full(&self, t: &Tenant, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let v = self.get("/v1/collections", &t.read).await;
            let cols = v["collections"].as_array().cloned().unwrap_or_default();
            if !cols.is_empty() && cols.iter().all(|c| c["coverage"]["type"] == "full") {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no full read in {timeout:?}: {v}\n{}",
                self.daemon.tail(20)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn head(&self, t: &Tenant) -> u64 {
        let mut since = 0;
        loop {
            let (_, v) = self
                .api
                .changes(&t.read, since, 10_000)
                .await
                .expect("changes");
            if let Some(s) = v["changes"]
                .as_array()
                .and_then(|c| c.last())
                .and_then(|c| c["seq"].as_u64())
            {
                since = s;
            }
            if v["more"] != json!(true) {
                return since;
            }
        }
    }

    fn proc_status(&self, field: &str) -> u64 {
        let s =
            std::fs::read_to_string(format!("/proc/{}/status", self.daemon.pid())).expect("/proc");
        let line = s.lines().find(|l| l.starts_with(field)).expect(field);
        line.split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .expect(field)
    }
}

fn pct(v: &[Duration], p: f64) -> Duration {
    let mut v = v.to_vec();
    v.sort();
    v[((v.len() as f64 * p).ceil() as usize).clamp(1, v.len()) - 1]
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

fn epoch() -> jiff::Timestamp {
    google::Config::default().epoch
}

fn event(summary: &str, start: jiff::Timestamp, recurrence: Option<&str>) -> Value {
    let end = start + SignedDuration::from_mins(45);
    let mut e = json!({
        "summary": summary,
        "start": { "dateTime": start.to_string(), "timeZone": "UTC" },
        "end": { "dateTime": end.to_string(), "timeZone": "UTC" },
    });
    if let Some(r) = recurrence {
        e["recurrence"] = json!([r]);
    }
    e
}

/// What a budget of plan 6.5 is multiplied by in smoke mode. Loose, because
/// smoke judges on any machine, busy or not: under load it shows a time that
/// about tripled, on a quiet machine only a much larger one. What the node adds
/// to the disk has a closer limit ([`disk`]), and one sync more or less per
/// write is counted by `crates/musubi-syncd/tests/syncs.rs`. The measurements
/// behind each factor are in docs/plan/phase1.md 6.5.
fn smoke_factor(id: &str) -> u32 {
    match id {
        // Mostly the fake's 150 ms answers and the coalescing window.
        "B2" => 2,
        "B1" => 4,
        "B3" | "B3t" | "B4" => 5,
        // Medians that wait for one to five syncs of a disk others use too.
        "B5" | "Z2" => 10,
        "Z7" => 20,
        // 20 accounts share the node's fixed growth, which 10 000 hide.
        "B7" | "B7n" => 5,
        _ => panic!("{id} has no smoke factor"),
    }
}

/// `budget`, times [`smoke_factor`] in smoke mode.
fn limit(o: &Opts, id: &str, budget: Duration) -> Duration {
    budget * if o.smoke { smoke_factor(id) } else { 1 }
}

/// A time row against its [`limit`].
fn timed(o: &Opts, id: &'static str, what: String, value: Duration, budget: Duration) -> Row {
    let limit = limit(o, id, budget);
    Row {
        id,
        what,
        value: ms(value),
        budget: format!(
            "< {}{}",
            ms(limit),
            if o.smoke {
                format!(" (smoke: budget ×{})", smoke_factor(id))
            } else {
                String::new()
            }
        ),
        verdict: Verdict::of(value < limit),
    }
}

/// B1: from following the OAuth callback (token exchange included) to the
/// first event in `/changes`, 150 ms per fake request.
async fn b1(o: &Opts) -> Vec<Row> {
    let fake = google::Config {
        seed: Seed {
            seed: 1,
            calendars: 1,
            events: 50,
        },
        latency: Duration::from_millis(150),
        ..google::Config::default()
    };
    let n = Node::start(&o.syncd, fake).await;
    let mut runs = Vec::new();
    for _ in 0..if o.smoke { 1 } else { 5 } {
        let t = n.tenant().await;
        let callback = n.api.consent(&t.admin).await;
        let t0 = Instant::now();
        n.api
            .http
            .get(&callback)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .expect("callback");
        let mut since = 0;
        // Discovery's collection changes come first; data is an entity.
        'wait: loop {
            let (_, v) = n.api.changes(&t.read, since, 500).await.expect("changes");
            for c in v["changes"].as_array().expect("changes") {
                if c["target"]["type"] == "entity" {
                    break 'wait;
                }
                since = c["seq"].as_u64().expect("seq");
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "no data: {}",
                n.daemon.tail(20)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        runs.push(t0.elapsed());
    }
    let what = format!(
        "first event after the OAuth callback, worst of {}",
        runs.len()
    );
    vec![timed(
        o,
        "B1",
        what,
        pct(&runs, 1.0),
        Duration::from_secs(1),
    )]
}

/// Notification → SSE event, `iters` times, at `latency` per fake request,
/// and the disk's part: the commit of `main.db` that brings the event.
async fn push_to_sse(o: &Opts, latency: Duration, iters: usize) -> (Vec<Duration>, disk::Disk) {
    let fake = google::Config {
        seed: Seed {
            seed: 2,
            calendars: 0,
            events: 50,
        },
        latency,
        ..google::Config::default()
    };
    let n = Node::start(&o.syncd, fake).await;
    let t = n.tenant().await;
    n.api.connect(&t.admin).await;
    n.full(&t, Duration::from_secs(60)).await;
    while n.fake.channels().is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The delta right after the full read.
    tokio::time::sleep(COALESCE + latency * 2 + Duration::from_millis(200)).await;
    let mut sse = Sse::open(&n.api, &t.read).await;
    let mut last = sse.next_id().await;
    let primary = n.fake.primary();
    let (mut out, mut disk) = (Vec::new(), disk::Disk::beside(&n, &[Sync::Db]));
    for i in 0..iters {
        disk.probe();
        let t0 = Instant::now();
        n.fake
            .put_event(&primary, event(&format!("push {i}"), epoch(), None));
        last = sse.past(last).await;
        out.push(t0.elapsed());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (out, disk)
}

/// B2: notification → SSE at 150 ms per fake request.
async fn b2(o: &Opts) -> Vec<Row> {
    let (v, _) = push_to_sse(o, Duration::from_millis(150), if o.smoke { 5 } else { 20 }).await;
    let what = format!(
        "notification → SSE, 150 ms fake, worst of {} (p50 {})",
        v.len(),
        ms(pct(&v, 0.5))
    );
    vec![timed(
        o,
        "B2",
        what,
        pct(&v, 1.0),
        Duration::from_millis(500),
    )]
}

/// B5: notification → SSE with an instant fake, minus the coalescing window:
/// the engine's own cost of one increment (the fake's own time included).
async fn b5(o: &Opts) -> Vec<Row> {
    let (v, disk) = push_to_sse(o, Duration::ZERO, 200).await;
    let v: Vec<_> = v.iter().map(|d| d.saturating_sub(COALESCE)).collect();
    let what = format!(
        "increment overhead (SSE time − 150 ms coalescing) of {}",
        v.len()
    );
    let mut rows = disk.judged(o, &what, &v, &[("B5", 0.99, Duration::from_millis(20))]);
    rows.push(disk.report("B5", &v));
    rows
}

/// `reqs` paged range queries of `days` days from `start()` with the query
/// pairs `extra`, each timed over all its pages; the p99 and the mean number
/// of occurrences per query.
async fn ranges(
    n: &Node,
    t: &Tenant,
    reqs: usize,
    days: i64,
    extra: &[(&str, &str)],
    mut start: impl FnMut() -> jiff::Timestamp,
) -> (Duration, usize) {
    let mut lat = Vec::new();
    let mut occurrences = 0;
    for _ in 0..reqs {
        let start = start();
        let end = start + SignedDuration::from_hours(24 * days);
        let mut after: Option<String> = None;
        let t0 = Instant::now();
        loop {
            let mut q = vec![
                ("from", start.to_string()),
                ("to", end.to_string()),
                ("limit", "1000".into()),
            ];
            q.extend(extra.iter().map(|&(k, v)| (k, v.to_owned())));
            q.extend(after.take().map(|a| ("after", a)));
            let url = reqwest::Url::parse_with_params(&format!("{}/v1/entities", n.api.base), &q)
                .expect("url");
            let v = n.get(url.as_str(), &t.read).await;
            occurrences += v["occurrences"].as_array().map_or(0, Vec::len);
            match v["next"].as_str() {
                Some(a) => after = Some(a.to_owned()),
                None => break,
            }
        }
        lat.push(t0.elapsed());
    }
    (pct(&lat, 0.99), occurrences / reqs)
}

/// B3 and B4 over one tenant: single events over ±2.5 years and open weekly
/// series.
async fn b3_b4(o: &Opts) -> Vec<Row> {
    let (singles, series, reqs) = if o.smoke {
        (495, 5, 200)
    } else {
        (4950, 50, 500)
    };
    let n = Node::start(&o.syncd, google::Config::default()).await;
    let primary = n.fake.primary();
    let mut rng = Rng::new(3);
    let span_min = 5 * 365 * 24 * 60;
    let at = |rng: &mut Rng| {
        epoch() + SignedDuration::from_mins(rng.below(span_min) as i64 - span_min as i64 / 2)
    };
    for i in 0..singles {
        n.fake
            .put_event(&primary, event(&format!("single {i}"), at(&mut rng), None));
    }
    for i in 0..series {
        n.fake.put_event(
            &primary,
            event(
                &format!("series {i}"),
                at(&mut rng),
                Some("RRULE:FREQ=WEEKLY"),
            ),
        );
    }
    let t = n.tenant().await;
    n.api.connect(&t.admin).await;
    n.full(&t, Duration::from_secs(120)).await;
    // shortcut: the follow-up delta after a full read journals nothing, so no
    // API signal shows it has finished; the pause keeps it out of the measured
    // queries. Upgrade when collection state changes reach `/v1/stream`.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut rows = Vec::new();
    for (days, ids_only) in [(7, false), (7, true), (30, false), (30, true)] {
        let extra: &[(&str, &str)] = if ids_only {
            &[("kind", "event"), ("ids_only", "true")]
        } else {
            &[("kind", "event")]
        };
        let (p99, occurrences) = ranges(&n, &t, reqs, days, extra, || at(&mut rng)).await;
        let what = format!(
            "range {days} d{}, {singles}+{series} series, ~{occurrences} occurrences, p99 of {reqs}",
            if ids_only { " ids only" } else { "" },
        );
        rows.push(timed(o, "B3", what, p99, Duration::from_millis(10)));
    }

    let head = n.head(&t).await;
    let mut lat = Vec::new();
    for _ in 0..reqs {
        let since = rng.below(head.saturating_sub(500).max(1));
        let t0 = Instant::now();
        let (s, _) = n.api.changes(&t.read, since, 500).await.expect("changes");
        assert_eq!(s, 200);
        lat.push(t0.elapsed());
    }
    let what = format!("/changes by 500 of {head}, p99 of {reqs}");
    rows.push(timed(
        o,
        "B4",
        what,
        pct(&lat, 0.99),
        Duration::from_millis(10),
    ));
    rows
}

/// B3t (phase 2 plan 12.7): B3's events over a fake DAV calendar plus
/// 5 000 tasks in the same calendar: 500 open recurring (half daily, half
/// weekly), 1 000 without a date, 1 000 completed and the rest open one-off,
/// dated as B3's events. Ranges of events alone (guarded like B3), of both
/// kinds and of open tasks, and the size of `main.db`.
async fn b3t(o: &Opts) -> Vec<Row> {
    let (singles, series, recurring, undated, completed, tasks, reqs) = if o.smoke {
        (495, 5, 50, 100, 100, 500, 200)
    } else {
        (4950, 50, 500, 1000, 1000, 5000, 500)
    };
    let dav = FakeDav::start(DavConfig::default())
        .await
        .expect("fake dav");
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT", "VTODO"]), "home", "Home");
    let mut rng = Rng::new(3);
    let span_min = 5 * 365 * 24 * 60;
    let at = |rng: &mut Rng| {
        epoch() + SignedDuration::from_mins(rng.below(span_min) as i64 - span_min as i64 / 2)
    };
    for i in 0..singles {
        let uid = format!("single-{i}");
        dav.put(&cal, &format!("{uid}.ics"), &vevent(&uid, at(&mut rng)));
    }
    for i in 0..series {
        let uid = format!("series-{i}");
        let ics = vevent_rule(&uid, at(&mut rng), Some("FREQ=WEEKLY"));
        dav.put(&cal, &format!("{uid}.ics"), &ics);
    }
    for i in 0..tasks {
        let uid = format!("task-{i}");
        let start = at(&mut rng);
        let dated = format!(
            "DTSTART:{}\r\nDUE:{}\r\n",
            ics_time(start),
            ics_time(start + SignedDuration::from_hours(1))
        );
        let props = match i {
            i if i < recurring / 2 => format!("{dated}RRULE:FREQ=DAILY\r\n"),
            i if i < recurring => format!("{dated}RRULE:FREQ=WEEKLY\r\n"),
            i if i < recurring + undated => String::new(),
            i if i < recurring + undated + completed => format!("{dated}STATUS:COMPLETED\r\n"),
            _ => dated,
        };
        dav.put(&cal, &format!("{uid}.ics"), &vcal("VTODO", &uid, &props));
    }
    let (n, t) = dav_node(o, json!({})).await;
    connect_dav(&n, &t, &dav).await;
    n.full(&t, Duration::from_secs(600)).await;
    // shortcut: the follow-up delta after a full read journals nothing, so no
    // API signal shows it has finished; the pause keeps it out of the measured
    // queries. Upgrade when collection state changes reach `/v1/stream`.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let data = format!("{singles}+{series} series, {tasks} tasks ({recurring} recurring)");
    let mut rows = Vec::new();
    // `ids_only` splits the cost of the rows from that of their payload.
    let queries: [(&str, &[(&str, &str)]); 4] = [
        ("kind=event", &[("kind", "event")]),
        ("kind=event,task", &[("kind", "event,task")]),
        (
            "kind=event,task ids only",
            &[("kind", "event,task"), ("ids_only", "true")],
        ),
        (
            "kind=task&done=false",
            &[("kind", "task"), ("done", "false")],
        ),
    ];
    for days in [7, 30] {
        for (name, extra) in queries {
            // The same windows for every query of a length, so their costs compare.
            let mut rng = Rng::new(days as u64);
            let (p99, occurrences) = ranges(&n, &t, reqs, days, extra, || at(&mut rng)).await;
            let what =
                format!("range {days} d {name}, {data}, ~{occurrences} occurrences, p99 of {reqs}");
            rows.push(if name == "kind=event" {
                timed(o, "B3t", what, p99, Duration::from_millis(10))
            } else {
                Row {
                    id: "B3t",
                    what,
                    value: ms(p99),
                    budget: "report".into(),
                    verdict: Verdict::Ok,
                }
            });
        }
    }
    let stats = n
        .get(&format!("/v1/admin/tenants/{}/stats", t.id), ADMIN_KEY)
        .await;
    let bytes = |k: &str| stats[k].as_u64().unwrap_or_else(|| panic!("{k}: {stats}"));
    let (main, wal) = (bytes("main_bytes"), bytes("wal_bytes"));
    rows.push(Row {
        id: "B3t",
        what: format!("main.db size, {data} (WAL {:.1} MB)", wal as f64 / 1e6),
        value: format!("{:.1} MB", main as f64 / 1e6),
        budget: "report".into(),
        verdict: Verdict::Ok,
    });
    rows
}

/// A node allowing private DAV servers, its `sync` section set to `sync`,
/// and a fresh tenant on it.
async fn dav_node(o: &Opts, sync: Value) -> (Node, Tenant) {
    let n = Node::start_with(&o.syncd, google::Config::default(), |c| {
        c["dav"] = json!({ "allow_private": true });
        c["sync"] = sync;
    })
    .await;
    let t = n.tenant().await;
    (n, t)
}

async fn connect_dav(n: &Node, t: &Tenant, dav: &FakeDav) {
    let body = json!({
        "profile": "generic", "server_url": dav.server_url(),
        "username": "alice", "password": "secret",
    });
    let (s, v) = n
        .api
        .call("POST", "/v1/accounts/dav", Some(&t.admin), Some(body))
        .await
        .expect("connect");
    assert_eq!(s, 200, "connect: {v}");
}

/// `t` as an iCalendar UTC date-time.
fn ics_time(t: jiff::Timestamp) -> String {
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// A calendar object of one `component` with `UID` `uid` and the
/// CRLF-terminated property lines `props`.
fn vcal(component: &str, uid: &str, props: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//bench//EN\r\nBEGIN:{component}\r\n\
         UID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nSUMMARY:{uid}\r\n{props}END:{component}\r\nEND:VCALENDAR\r\n"
    )
}

/// A 45-minute event, repeating by `rrule` if given.
fn vevent_rule(uid: &str, start: jiff::Timestamp, rrule: Option<&str>) -> String {
    let rule = rrule.map_or(String::new(), |r| format!("RRULE:{r}\r\n"));
    let end = start + SignedDuration::from_mins(45);
    let props = format!(
        "DTSTART:{}\r\nDTEND:{}\r\n{rule}",
        ics_time(start),
        ics_time(end)
    );
    vcal("VEVENT", uid, &props)
}

fn vevent(uid: &str, start: jiff::Timestamp) -> String {
    vevent_rule(uid, start, None)
}

/// The engine's first-impression window (`musubi_engine::Config` defaults):
/// 30 days back, 90 forward.
fn window(now: jiff::Timestamp) -> (jiff::Timestamp, jiff::Timestamp) {
    (
        now - SignedDuration::from_hours(30 * 24),
        now + SignedDuration::from_hours(90 * 24),
    )
}

fn opts() -> Opts {
    let default_syncd = std::env::current_exe()
        .expect("exe")
        .with_file_name("musubi-syncd");
    let mut o = Opts {
        smoke: false,
        syncd: default_syncd.clone(),
        only: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--smoke" => o.smoke = true,
            "--syncd" => o.syncd = args.next().expect("--syncd PATH").into(),
            "--only" => {
                o.only = Some(
                    args.next()
                        .expect("--only B1,B2")
                        .split(',')
                        .map(str::to_owned)
                        .collect(),
                )
            }
            _ => panic!("usage: bench [--smoke] [--syncd PATH] [--only B1,B3,Z1,...]"),
        }
    }
    // The daemon next to this binary is built by cargo, which knows whether it is current;
    // an explicit --syncd PATH is the caller's to keep current.
    if o.syncd == default_syncd {
        let release = cfg!(not(debug_assertions));
        let status = std::process::Command::new("cargo")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["build", "--locked", "-p", "musubi-syncd"])
            .args(release.then_some("--release"))
            .status()
            .expect("run cargo");
        assert!(status.success(), "cargo build -p musubi-syncd failed");
    }
    assert!(
        o.syncd.exists(),
        "{} not found; build it or pass --syncd",
        o.syncd.display()
    );
    o
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let o = opts();
    let want = |id: &str| match &o.only {
        Some(v) => v.iter().any(|x| x == id),
        None => !id.starts_with('C') && !(o.smoke && ["Z3", "Z8"].contains(&id)),
    };
    let mut rows = Vec::new();
    if want("B1") {
        rows.extend(b1(&o).await);
    }
    if want("B2") {
        rows.extend(b2(&o).await);
    }
    if want("B3") || want("B4") {
        rows.extend(b3_b4(&o).await);
    }
    if want("B3t") {
        rows.extend(b3t(&o).await);
    }
    if want("B5") {
        rows.extend(b5(&o).await);
    }
    if want("B6") {
        rows.extend(resources::b6(&o).await);
    }
    if want("B7") {
        rows.extend(resources::b7(&o, false).await);
    }
    if want("B7n") {
        rows.extend(resources::b7(&o, true).await);
    }
    if want("D1") {
        rows.extend(dav_sync::d1(&o).await);
    }
    if want("D2") {
        rows.extend(dav_sync::d2(&o).await);
    }
    if want("D4") {
        rows.extend(dav_sync::d4(&o).await);
    }
    if want("Z1") {
        rows.extend(writes::z1(&o).await);
    }
    if want("Z2") {
        rows.extend(z2::z2(&o).await);
    }
    if want("Z3") {
        rows.extend(writes::z3(&o).await);
    }
    if want("Z4") {
        rows.extend(writes::z4(&o).await);
    }
    if want("Z7") {
        rows.extend(writes::z7(&o).await);
    }
    if want("Z8") {
        rows.extend(writes::z8(&o).await);
    }
    if want("W1") {
        rows.extend(counts::w1(&o).await);
    }
    if want("W2") {
        rows.extend(counts::w2(&o).await);
    }
    if want("W3") {
        rows.extend(counts::w3(&o).await);
    }
    if want("C1") {
        rows.extend(cost::c1(&o).await);
    }
    if want("C2") {
        rows.extend(cost::c2(&o).await);
    }
    if want("C3") {
        rows.extend(cost::c3(&o).await);
    }
    if want("C4") {
        rows.extend(cost::c4(&o).await);
    }
    if want("C5") {
        rows.extend(cost::c5(&o).await);
    }
    println!("| # | measured | value | budget | |\n| --- | --- | --- | --- | --- |");
    for r in &rows {
        let mark = match r.verdict {
            Verdict::Ok => "ok",
            Verdict::Missed => "MISSED",
            Verdict::NotValid => "NOT VALID",
        };
        println!(
            "| {} | {} | {} | {} | {mark} |",
            r.id, r.what, r.value, r.budget
        );
    }
    let any = |v| rows.iter().any(|r| r.verdict == v);
    if any(Verdict::Missed) {
        std::process::exit(1);
    }
    if any(Verdict::NotValid) {
        std::process::exit(3);
    }
}
