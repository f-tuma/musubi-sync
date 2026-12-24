//! Z1, Z4, Z5, Z6 and Z7 (docs/plan/phase3.md 12.2) over the accept path without
//! HTTP: `Acceptor::accept` up to the acknowledgement, the applier running
//! behind. Measures and reports only, no guard. `MUSUBI_BENCH_SMOKE=1` runs
//! a tenth.
//!
//! - Z1: 1 and 16 tenants, one client each submitting back to back; p50,
//!   p99, p99.9 and commands per `fdatasync`.
//! - Z4: sparse traffic, one client arriving every 1–20 ms; the request may
//!   wait for the `fdatasync` of an idle flush (`commit_idle`).
//! - Z5: Z1 with 1 MiB segments, so the run rotates, runs barriers and
//!   deletes segments, against the 64 MiB default; then a retry of every
//!   key, answered from the outbox (`idem_lookup`).
//! - Z6: the node's start (recovery and replay) over a nearly full 64 MiB
//!   segment. The replay at tenant open is the ignored test
//!   `z6_replay_of_a_full_overlay` (`musubi-engine`), the torn tail scan the
//!   test `z6_worst_tail_scan` (this crate).
//! - Z7: 64, 128 and 512 tenants written in turn, with 64 outboxes open and
//!   with all of them: accept, apply after the acknowledgement, descriptors,
//!   the node's start and the opening of one outbox.
//! - `fold`: what folding the WALs of closed outboxes adds to the apply after
//!   the acknowledgement, without a pause and with 50 ms between the accepts.
//!   Takes a minute and runs only when named.
//!
//! Z1 with the deliveries' `Sent`/`Outcome` and during an import is the
//! `bench` binary's (`musubi-testkit`), over HTTP.
//! shortcut: no switch for the commit record in the next batch's write (Z4's second half); add one when `commit_idle` is tuned.
//!
//! Run: `cargo bench -p musubi-store-sqlite --features crash-points --bench acceptlog --locked`,
//! with `-- Z7` or `-- fold` only that one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use musubi_model::store::{AcceptBody, MutationOp, Pos};
use musubi_model::{ControlStore, EntityId, EntityKind, TenantId};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::acceptlog::{Accepted, Acceptor, AcceptorOptions, Event, SyncKind};
use musubi_store_sqlite::outbox::Outbox;

fn main() {
    let scale = if std::env::var_os("MUSUBI_BENCH_SMOKE").is_some() {
        1
    } else {
        10
    };
    let only = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    if only.as_deref() == Some("fold") {
        for gap in [0, 0, 0, 50] {
            fold(Duration::from_millis(gap));
        }
    }
    if only.is_none() {
        accepts(scale);
        z6_start(scale);
    }
    if only.is_none_or(|z| z == "Z7") {
        for (tenants, open) in [(64, 64), (128, 64), (128, 128), (512, 64), (512, 512)] {
            z7_in_turn(tenants, open, if scale == 1 { 1 } else { 4 });
        }
    }
}

/// Z1, Z4 and Z5.
fn accepts(scale: usize) {
    for tenants in [1, 16] {
        let r = run(&Run::new(tenants, 2_000 * scale / tenants));
        report(&format!("Z1 {tenants} tenant(s)"), r.lat, r.per_sync);
    }
    let r = run(&Run {
        gap_ms: Some((1, 20)),
        ..Run::new(1, 30 * scale)
    });
    report("Z4 sparse 1-20 ms", r.lat, r.per_sync);
    for (what, segment_bytes) in [("64 MiB segments", None), ("1 MiB segments", Some(1 << 20))] {
        let r = run(&Run {
            segment_bytes,
            retry: true,
            // 4 KiB patches: a smoke run writes 4 MiB, rotating 1 MiB segments.
            patch: 4 << 10,
            ..Run::new(1, 1_000 * scale)
        });
        report(
            &format!(
                "Z5 {what}, {} segments, {} unlinked",
                r.rotations, r.unlinked
            ),
            r.lat,
            r.per_sync,
        );
        let mut q = r.retries;
        q.sort();
        let us = |p: f64| q[((q.len() - 1) as f64 * p) as usize].as_secs_f64() * 1e6;
        println!(
            "Z5 idem_lookup, {} retries answered from the outbox: p50 {:.1} us, p99 {:.1} us",
            q.len(),
            us(0.5),
            us(0.99)
        );
    }
}

/// One run of `per_client` accepts from each of `tenants` clients.
struct Run {
    tenants: usize,
    per_client: usize,
    /// Spaces a client's accepts by a random gap in this range.
    gap_ms: Option<(u64, u64)>,
    segment_bytes: Option<u64>,
    /// Retries every key once the applier applied it.
    retry: bool,
    /// Bytes of each body's patch.
    patch: usize,
}

impl Run {
    fn new(tenants: usize, per_client: usize) -> Run {
        Run {
            tenants,
            per_client,
            gap_ms: None,
            segment_bytes: None,
            retry: false,
            patch: 480,
        }
    }
}

/// What a [`Run`] measured.
struct Ran {
    lat: Vec<Duration>,
    per_sync: f64,
    rotations: usize,
    unlinked: usize,
    retries: Vec<Duration>,
}

/// An accept of `key` for `t` and its wait for the acknowledgement.
fn accept(acc: &Acceptor, t: TenantId, key: String, body: &[u8]) -> Accepted {
    acc.accept(t, key, [1; 32], || {
        Ok::<_, musubi_store_sqlite::acceptlog::AcceptLogError>(body.to_vec())
    })
    .expect("accept")
}

/// A node directory on disk: `/tmp` may be tmpfs, where `fdatasync` costs nothing.
fn node_dir(tenants: usize) -> (tempfile::TempDir, Arc<SqliteControl>, Vec<TenantId>) {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let control = Arc::new(SqliteControl::open(&d.path().join("control.db")).expect("control"));
    let ids: Vec<TenantId> = (1..=tenants as u128).map(TenantId::from_u128).collect();
    for &t in &ids {
        control.insert_tenant(t).expect("tenant");
        let dir = d.path().join("tenants").join(t.to_string());
        std::fs::create_dir_all(&dir).expect("dir");
        Outbox::create(&dir.join("outbox.db")).expect("outbox");
    }
    (d, control, ids)
}

fn options(d: &tempfile::TempDir) -> AcceptorOptions {
    AcceptorOptions::new(d.path().join("accept-log"), d.path().join("tenants"))
}

/// An update with a patch of about `patch` bytes, without placements.
fn body(patch: usize) -> Vec<u8> {
    AcceptBody {
        entity: EntityId::from_u128(1),
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(1),
        patch: serde_json::value::to_raw_value(&serde_json::json!({ "title": "x".repeat(patch) }))
            .expect("patch"),
        edits: None,
        placements: Vec::new(),
        at: jiff::Timestamp::now(),
    }
    .encode()
    .expect("body")
}

fn run(r: &Run) -> Ran {
    let (d, control, ids) = node_dir(r.tenants);
    let mut o = options(&d);
    if let Some(b) = r.segment_bytes {
        o.log.segment_bytes = b;
    }
    let acc = Arc::new(Acceptor::open(control, o).expect("acceptor"));
    let (body, per_client, gap_ms) = (body(r.patch), r.per_client, r.gap_ms);
    let lat: Vec<Duration> = std::thread::scope(|s| {
        let hs: Vec<_> = ids
            .iter()
            .map(|&t| {
                let (acc, body) = (acc.clone(), body.clone());
                s.spawn(move || {
                    let mut rng = u64::from_le_bytes(t.to_bytes()[8..].try_into().expect("8"));
                    (0..per_client)
                        .map(|i| {
                            if let Some((lo, hi)) = gap_ms {
                                rng = rng
                                    .wrapping_mul(6364136223846793005)
                                    .wrapping_add(1442695040888963407);
                                std::thread::sleep(Duration::from_millis(
                                    lo + (rng >> 33) % (hi - lo + 1),
                                ));
                            }
                            let t0 = Instant::now();
                            match accept(&acc, t, format!("k{i}"), &body) {
                                Accepted::New(ticket) => ticket.wait().expect("ack"),
                                Accepted::Duplicate(_) => unreachable!("keys are unique"),
                            };
                            t0.elapsed()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter()
            .flat_map(|h| h.join().expect("client"))
            .collect()
    });
    let events = acc.log().expect("log").events();
    let syncs = events
        .iter()
        .filter(|e| matches!(e, Event::Sync(SyncKind::Batch)))
        .count();
    let acked: usize = events
        .iter()
        .map(|e| if let Event::Acked(n) = e { *n } else { 0 })
        .sum();
    let mut retries = Vec::new();
    if r.retry {
        // The applier works in order: once the prune came back, every key
        // left the pending set for the outbox.
        acc.prune().expect("prune");
        for &t in &ids {
            for i in 0..per_client {
                let t0 = Instant::now();
                let a = accept(&acc, t, format!("k{i}"), &body);
                retries.push(t0.elapsed());
                assert!(matches!(a, Accepted::Duplicate(_)), "k{i} is a retry");
            }
        }
    }
    // Counted after the prune: segments go once the applier passed them.
    let log = acc.log().expect("log").events();
    let count = |k: fn(&Event) -> bool| log.iter().filter(|e| k(e)).count();
    let rotations = count(|e| matches!(e, Event::Sync(SyncKind::Header)));
    // `Event::Unlink` is never recorded: the files left tell.
    let left = std::fs::read_dir(d.path().join("accept-log"))
        .expect("log dir")
        .count();
    let unlinked = rotations.saturating_sub(left);
    Arc::into_inner(acc)
        .expect("clients done")
        .close()
        .expect("close");
    Ran {
        rotations,
        lat,
        per_sync: acked as f64 / syncs.max(1) as f64,
        unlinked,
        retries,
    }
}

/// Z6: a node's start over a nearly full 64 MiB segment (recovery reads
/// and checks it all, the applier finds everything applied).
fn z6_start(scale: usize) {
    let (d, control, ids) = node_dir(1);
    let acc = Acceptor::open(control.clone(), options(&d)).expect("acceptor");
    // 16 KiB bodies; 3 900 of them stay under 64 MiB with their headers.
    let (body, n) = (body(16 << 10), 390 * scale);
    for i in 0..n {
        if let Accepted::New(t) = accept(&acc, ids[0], format!("k{i}"), &body) {
            t.wait().expect("ack");
        }
    }
    acc.close().expect("close");
    let seg: u64 = std::fs::read_dir(d.path().join("accept-log"))
        .expect("log dir")
        .map(|e| e.expect("entry").metadata().expect("meta").len())
        .max()
        .unwrap_or(0);
    let t0 = Instant::now();
    let acc = Acceptor::open(control, options(&d)).expect("reopen");
    let took = t0.elapsed();
    acc.close().expect("close");
    println!(
        "Z6 node start over a {:.1} MiB segment of {n} records: {:.0} ms",
        seg as f64 / f64::from(1 << 20),
        took.as_secs_f64() * 1e3
    );
}

/// When the applier had applied each position.
type Applied = Arc<Mutex<HashMap<Pos, Instant>>>;

/// What the accepts of [`in_turn`] took.
struct InTurn {
    lat: Vec<Duration>,
    /// From the ack to the apply.
    lag: Vec<Duration>,
    fds: usize,
}

/// `open` outboxes kept open, the applies noted in `applied`.
fn in_turn_options(d: &tempfile::TempDir, open: usize, applied: &Applied) -> AcceptorOptions {
    let mut o = options(d);
    o.open_outboxes = open;
    let applied = applied.clone();
    o.on_applied = Some(Arc::new(move |_, pos| {
        applied.lock().expect("applied").insert(pos, Instant::now());
    }));
    o
}

/// `rounds` accepts for each of `ids`, one tenant after another, `gap` after
/// each ack.
fn in_turn(
    acc: &Acceptor,
    ids: &[TenantId],
    applied: &Applied,
    rounds: usize,
    gap: Duration,
) -> InTurn {
    let body = body(480);
    let round = |r: usize| {
        let one = |&t: &TenantId| {
            let t0 = Instant::now();
            let Accepted::New(ticket) = accept(acc, t, format!("k{r}"), &body) else {
                unreachable!("keys are unique")
            };
            let pos = ticket.wait().expect("ack");
            let ack = Instant::now();
            std::thread::sleep(gap);
            (pos, ack - t0, ack)
        };
        ids.iter().map(one).collect::<Vec<_>>()
    };
    // The first applies; not measured. The prune comes back once all are applied.
    round(0);
    acc.prune().expect("prune");
    let acked: Vec<_> = (1..=rounds).flat_map(round).collect();
    let fds = std::fs::read_dir("/proc/self/fd").expect("fds").count();
    acc.prune().expect("prune");
    let at = applied.lock().expect("applied");
    InTurn {
        lat: acked.iter().map(|a| a.1).collect(),
        lag: acked
            .iter()
            .map(|(pos, _, ack)| at[pos].saturating_duration_since(*ack))
            .collect(),
        fds,
    }
}

/// The `p` quantile of `v` in ms.
fn quantile(v: &mut [Duration], p: f64) -> f64 {
    v.sort();
    v[((v.len() - 1) as f64 * p) as usize].as_secs_f64() * 1e3
}

/// `fold`: 20 tenants in turn with 4 outboxes open, 40 accepts each: enough for
/// the WAL of every closed outbox to be folded twice.
fn fold(gap: Duration) {
    let (d, control, ids) = node_dir(20);
    let applied = Applied::default();
    let acc = Acceptor::open(control, in_turn_options(&d, 4, &applied)).expect("acceptor");
    let mut r = in_turn(&acc, &ids, &applied, 40, gap);
    let wal = |t: &TenantId| {
        let dir = d.path().join("tenants").join(t.to_string());
        std::fs::metadata(dir.join("outbox.db-wal"))
            .expect("wal")
            .len()
    };
    let wal = ids.iter().map(wal).max().unwrap_or(0);
    acc.close().expect("close");
    let slow = r.lag.iter().filter(|l| l.as_millis() >= 5).count();
    println!(
        "fold, {} ms between accepts: {} accepts, p99 {:.2} ms; applied p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms after the ack, {slow} of them 5 ms or more; largest wal {} KiB",
        gap.as_millis(),
        r.lat.len(),
        quantile(&mut r.lat, 0.99),
        quantile(&mut r.lag, 0.95),
        quantile(&mut r.lag, 0.99),
        quantile(&mut r.lag, 1.0),
        wal >> 10,
    );
}

/// Z7: `rounds` accepts for each of `tenants`, one tenant after another, with
/// `open` outboxes kept open. In turn is the LRU's worst case: with fewer open
/// than tenants every apply and every key lookup opens an outbox.
fn z7_in_turn(tenants: usize, open: usize, rounds: usize) {
    let (d, control, ids) = node_dir(tenants);
    let applied = Applied::default();
    let opts = || in_turn_options(&d, open, &applied);
    let acc = Acceptor::open(control.clone(), opts()).expect("acceptor");
    let InTurn {
        mut lat,
        mut lag,
        fds,
    } = in_turn(&acc, &ids, &applied, rounds, Duration::ZERO);
    acc.close().expect("close");
    let t0 = Instant::now();
    let acc = Acceptor::open(control, opts()).expect("reopen");
    let start = t0.elapsed();
    acc.close().expect("close");
    let mut opens: Vec<Duration> = ids
        .iter()
        .map(|t| {
            let path = d.path().join("tenants").join(t.to_string());
            let t0 = Instant::now();
            let o = Outbox::open(&path.join("outbox.db")).expect("outbox");
            let took = t0.elapsed();
            drop(o);
            took
        })
        .collect();
    let q = quantile;
    println!(
        "Z7 {tenants} tenants in turn, {open} outboxes open: accept p50 {:.2} ms, p95 {:.2} ms; applied p50 {:.2} ms, p95 {:.2} ms after the ack; {fds} descriptors; node start {:.0} ms; opening one outbox p50 {:.2} ms, p95 {:.2} ms",
        q(&mut lat, 0.5),
        q(&mut lat, 0.95),
        q(&mut lag, 0.5),
        q(&mut lag, 0.95),
        start.as_secs_f64() * 1e3,
        q(&mut opens, 0.5),
        q(&mut opens, 0.95),
    );
}

fn report(name: &str, mut lat: Vec<Duration>, per_sync: f64) {
    lat.sort();
    let q = |p: f64| lat[((lat.len() - 1) as f64 * p) as usize].as_secs_f64() * 1e3;
    println!(
        "{name}: {} accepts, p50 {:.2} ms, p99 {:.2} ms, p99.9 {:.2} ms, {per_sync:.1} commands per batch fdatasync",
        lat.len(),
        q(0.5),
        q(0.99),
        q(0.999)
    );
}
