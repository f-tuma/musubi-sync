//! Z1 and Z4 (docs/plan/phase3.md 12.2) over the accept path without HTTP:
//! `Acceptor::accept` up to the acknowledgement, the applier running behind.
//! Measures and reports only, no guard. `MUSUBI_BENCH_SMOKE=1` runs a tenth.
//!
//! - Z1: 1 and 16 tenants, one client each submitting back to back; p50,
//!   p99, p99.9 and commands per `fdatasync`.
//! - Z4: sparse traffic, one client arriving every 1–20 ms; the request may
//!   wait for the `fdatasync` of an idle flush (`commit_idle`).
//!
//! shortcut: no `Sent`/`Outcome` mix (their producer is K7's delivery worker) and no concurrent import (K9), no
//! switch for the commit record in the next batch's write; the full Z1/Z4 adds them.
//!
//! Run: `cargo bench -p musubi-store-sqlite --features crash-points --bench acceptlog --locked`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use musubi_model::store::{AcceptBody, MutationOp};
use musubi_model::{ControlStore, EntityId, EntityKind, TenantId};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::acceptlog::{Accepted, Acceptor, AcceptorOptions, Event, SyncKind};

fn main() {
    let scale = if std::env::var_os("MUSUBI_BENCH_SMOKE").is_some() {
        1
    } else {
        10
    };
    for tenants in [1, 16] {
        let (lat, per_sync) = run(tenants, 2_000 * scale / tenants, None);
        report(&format!("Z1 {tenants} tenant(s)"), lat, per_sync);
    }
    let (lat, per_sync) = run(1, 30 * scale, Some((1, 20)));
    report("Z4 sparse 1-20 ms", lat, per_sync);
}

/// `per_client` accepts from each of `tenants` clients; `gap_ms` spaces them.
fn run(tenants: usize, per_client: usize, gap_ms: Option<(u64, u64)>) -> (Vec<Duration>, f64) {
    // On disk: `/tmp` may be tmpfs, where `fdatasync` costs nothing.
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let control = Arc::new(SqliteControl::open(&d.path().join("control.db")).expect("control"));
    let ids: Vec<TenantId> = (1..=tenants as u128).map(TenantId::from_u128).collect();
    for &t in &ids {
        control.insert_tenant(t).expect("tenant");
        std::fs::create_dir_all(d.path().join("tenants").join(t.to_string())).expect("dir");
    }
    let o = AcceptorOptions::new(d.path().join("accept-log"), d.path().join("tenants"));
    let acc = Arc::new(Acceptor::open(control, o).expect("acceptor"));
    // An update of about 512 bytes without placements.
    let body = AcceptBody {
        entity: EntityId::from_u128(1),
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(1),
        patch: serde_json::value::to_raw_value(&serde_json::json!({ "title": "x".repeat(480) }))
            .expect("patch"),
        placements: Vec::new(),
        at: jiff::Timestamp::now(),
    }
    .encode()
    .expect("body");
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
                            match acc
                                .accept(t, format!("k{i}"), [1; 32], || {
                                    Ok::<_, musubi_store_sqlite::acceptlog::AcceptLogError>(
                                        body.clone(),
                                    )
                                })
                                .expect("accept")
                            {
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
    Arc::into_inner(acc)
        .expect("clients done")
        .close()
        .expect("close");
    (lat, acked as f64 / syncs.max(1) as f64)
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
