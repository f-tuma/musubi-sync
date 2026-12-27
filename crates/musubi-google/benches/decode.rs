//! B8 (plan 6.5): `GoogleCodec::decode` per event over the golden fixtures,
//! reported and guarded against regression by its CPU time.
//! `MUSUBI_BENCH_SMOKE=1` runs a tenth of the rounds.
//!
//! Run: `cargo bench -p musubi-google --bench decode --locked`.

use std::hint::black_box;

use musubi_google::GoogleCodec;
use musubi_model::provider::Codec;
use musubi_model::remote::MediaType;
use musubi_model::{Event, Raw};
use musubi_testkit::cpu::timed;

fn main() {
    let smoke = std::env::var_os("MUSUBI_BENCH_SMOKE").is_some();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/events");
    let raws: Vec<Raw> = std::fs::read_dir(dir)
        .expect("fixtures")
        .map(|e| Raw {
            media_type: MediaType::Json,
            body: std::fs::read(e.expect("entry").path()).expect("fixture"),
        })
        .collect();
    let rounds = if smoke { 2_000 } else { 20_000 };
    let ((), took) = timed(|| {
        for _ in 0..rounds {
            for r in &raws {
                black_box(<GoogleCodec as Codec<Event>>::decode(black_box(r)));
            }
        }
    });
    let [per, wall] =
        [took.cpu, took.wall].map(|d| d.as_secs_f64() * 1e6 / (rounds * raws.len()) as f64);
    println!(
        "B8 codec: decode {per:.2} µs of CPU per event ({wall:.2} µs on the wall, {} fixtures × {rounds})",
        raws.len()
    );
    assert!(
        per < GUARD_US,
        "B8 regression: {per:.2} µs of CPU per event, guard {GUARD_US} µs"
    );
}

/// 3.5 to 4 times the measurements on the development machine (1.26 and
/// 1.42 µs, docs/plan/phase1.md 6.5).
const GUARD_US: f64 = 5.0;
