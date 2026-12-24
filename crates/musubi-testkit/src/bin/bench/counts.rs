//! Benchmarks W1–W3 of plan 6.5: what the node writes per poll and per change
//! and how often it wakes with nothing to do. They judge counts, which the
//! speed of the machine does not change, at one size and with one limit.

use std::collections::BTreeMap;

use super::cost::{Cost, Usage, field, google_load, polls};
use super::*;

/// Seconds an idle node is watched.
const IDLE: usize = 10;

/// A count against its ceiling.
fn counted(id: &'static str, what: &str, value: f64, unit: &str, limit: f64) -> Row {
    Row {
        id,
        what: what.to_owned(),
        value: format!("{value:.2} {unit}"),
        budget: format!("≤ {limit} {unit}"),
        verdict: Verdict::of(value <= limit),
    }
}

/// The KiB written per `per` against their ceiling. Not judged when the zeros
/// among them are not known.
fn written(id: &'static str, what: &str, c: &Cost, per: f64, unit: &str, limit: f64) -> Row {
    match c.commits() {
        Ok(bytes) => counted(id, what, bytes / per / 1024.0, unit, limit),
        Err(why) => Row {
            value: why.to_owned(),
            verdict: Verdict::NotValid,
            ..counted(id, what, 0.0, unit, limit)
        },
    }
}

/// How often each thread of the node went to sleep so far.
fn sleeps(n: &Node) -> BTreeMap<std::ffi::OsString, u64> {
    let dir = format!("/proc/{}/task", n.daemon.pid());
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).expect("/proc").flatten() {
        // A thread may end between the listing and the read.
        if let Ok(s) = std::fs::read_to_string(e.path().join("status")) {
            out.insert(e.file_name(), field(&s, "voluntary_ctxt_switches:"));
        }
    }
    out
}

/// In how many of the next [`IDLE`] seconds a thread of the node woke. Unlike
/// the number of wake-ups it tells a timer of one second from a single event
/// that wakes every thread, such as the end of the start on a loaded machine.
async fn awake(n: &Node) -> usize {
    let mut seconds = 0;
    let mut before = sleeps(n);
    for _ in 0..IDLE {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = sleeps(n);
        seconds += usize::from(now.iter().any(|(t, count)| before.get(t) != Some(count)));
        before = now;
    }
    seconds
}

/// W1: a node with nothing to do.
pub(super) async fn w1(o: &Opts) -> Vec<Row> {
    let mut l = google_load(o, 1, 50, 21_600.0).await;
    let mut rows = Vec::new();
    for accounts in [0, 2] {
        l.connect(accounts).await;
        // The start, or the reads that follow the full ones and the checkpoint.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let phase = format!("idle {accounts}");
        let (c, awake) = tokio::join!(l.quiet("W1", &phase, IDLE as f64), awake(&l.n));
        let what = format!("idle node, {accounts} sleeping accounts");
        let unit = format!("s awake of {IDLE}");
        rows.push(counted("W1", &what, awake as f64, &unit, 5.0));
        rows.push(written("W1", &what, &c, c.secs, "KiB/s written", 0.1));
        rows.push(counted("W1", &what, c.cpu_ms / c.secs, "ms CPU/s", 5.0));
    }
    rows
}

/// W2: one poll of an unchanged collection, with the cheapest answer a server
/// gives and with the dearest.
pub(super) async fn w2(o: &Opts) -> Vec<Row> {
    let variants: [(&str, &[Quirk], f64, f64); 2] = [
        ("sync-token", &[], 64.0, 1.0),
        (
            "no ETag",
            &[Quirk::NoSync, Quirk::NoCtag, Quirk::NoEtag],
            95.0,
            2.5,
        ),
    ];
    let mut rows = Vec::new();
    for (name, quirks, kib, requests) in variants {
        let (c, polls) = polls(o, "W2", name, quirks, (2, 20), 0.5, 10.0).await;
        let what = format!("poll, {name}, 20 unchanged events");
        let polls = polls as f64;
        rows.push(written("W2", &what, &c, polls, "KiB written", kib));
        let sent = c.total().requests as f64 / polls;
        rows.push(counted("W2", &what, sent, "requests", requests));
    }
    rows
}

/// W3: changes at Google that two accounts follow, together (bursts) and one
/// by one, and the reads of their calendars before.
pub(super) async fn w3(o: &Opts) -> Vec<Row> {
    const ACCOUNTS: usize = 2;
    const EVENTS: usize = 50;
    const SINGLES: usize = 20;
    let mut rows = Vec::new();
    const UNIT: &str = "KiB written per change";
    let changes = |count: usize| (count * ACCOUNTS) as f64;
    // The longer a burst takes, the more reads it is split into: one per
    // account and coalescing window. A read costs about 1 KiB per change here.
    let burst = |c: Cost, what: &str| {
        let what = format!("burst of {EVENTS} {what}");
        let reads = c.total().requests as f64;
        let most = ACCOUNTS as f64 * (c.secs / COALESCE.as_secs_f64() + 1.0).floor();
        let limit = 4.5 + reads;
        [
            counted("W3", &what, reads, "reads", most),
            written("W3", &what, &c, changes(EVENTS), UNIT, limit),
        ]
    };
    let mut l = google_load(o, 1, 0, 21_600.0).await;
    l.connect(ACCOUNTS).await;
    // The delta that follows each full read.
    tokio::time::sleep(Duration::from_secs(5)).await;
    for (what, rev) in [("creates", 0), ("updates", 1)] {
        let c = l
            .burst("W3", what, EVENTS, async || {
                for i in 0..EVENTS {
                    l.put(0, i, rev).await;
                }
            })
            .await;
        rows.extend(burst(c, what));
    }
    // From the first to the last as one phase: a commit that follows the
    // notification of a change belongs to no phase of that change.
    let from = Usage::now(&l.n);
    for rev in 0..SINGLES {
        l.burst("W3", "single update", 1, async || {
            l.put(0, 0, rev + 2).await;
        })
        .await;
    }
    let singles = Cost::since(&l.n, None, from, "W3", "single updates");
    let what = "single updates";
    rows.push(written("W3", what, &singles, changes(SINGLES), UNIT, 125.0));
    let c = l
        .burst("W3", "deletes", EVENTS, async || {
            for i in 0..EVENTS {
                l.delete(0, i).await;
            }
        })
        .await;
    rows.extend(burst(c, "deletes"));
    rows
}
