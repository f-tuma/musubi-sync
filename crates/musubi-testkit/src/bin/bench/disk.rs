//! The disk's own part of a time that waits for syncs: the same kinds of
//! syncs in a row on the same filesystem without the node, right before each
//! sample. A strict budget is judged only when the disk alone leaves the node
//! more than half of it; otherwise the row is [`Verdict::NotValid`]. Smoke
//! judges two medians on any disk: the time itself against a loose limit, and
//! how much longer a sample was than the probe right before it.

use std::os::unix::fs::FileExt as _;

use super::*;

/// One sync the node waits for.
#[derive(Clone, Copy)]
pub(super) enum Sync {
    /// Of the accept log: `fdatasync` after a write over what the file already
    /// holds, as the segment has room behind its records on ext4 and XFS.
    Log,
    /// Of a commit in `main.db`: `fsync` (the bundled SQLite is built without
    /// `HAVE_FDATASYNC`) after frames written over the WAL's old ones.
    Db,
}

/// What the median of "a sample minus its own probe" may be in smoke, as a
/// multiple of the first budget. The disk's speed is mostly gone from it, so
/// it is much closer to the budget than [`smoke_factor`]; the measurements are
/// in docs/plan/phase1.md 6.5.
const ADDED_FACTOR: u32 = 2;

/// Three frames of a WAL with 4 KiB pages.
const FRAMES: [u8; 3 * (24 + 4096)] = [7; 3 * (24 + 4096)];

pub(super) struct Disk {
    log: std::fs::File,
    wal: std::fs::File,
    syncs: Vec<Sync>,
    /// One per sample, taken right before it.
    times: Vec<Duration>,
}

impl Disk {
    /// For samples of `n` that wait for `syncs` one after another. The files
    /// already hold what a probe writes over, so the first one is like the rest.
    pub(super) fn beside(n: &Node, syncs: &[Sync]) -> Self {
        let file = |name, len| {
            let f = std::fs::File::create_new(n.dir.path().join(name)).expect("probe");
            f.write_all_at(&vec![0; len], 0).expect("probe fill");
            f.sync_all().expect("probe fill sync");
            f
        };
        Self {
            log: file("probe-log", 4096),
            wal: file("probe-wal", 32 + FRAMES.len()),
            syncs: syncs.to_vec(),
            times: Vec::new(),
        }
    }

    /// Does every sync once, one after another.
    pub(super) fn probe(&mut self) {
        let t0 = Instant::now();
        tokio::task::block_in_place(|| {
            for s in &self.syncs {
                match s {
                    Sync::Log => {
                        self.log.write_all_at(&[7; 4096], 0).expect("probe write");
                        self.log.sync_data().expect("probe sync");
                    }
                    Sync::Db => {
                        self.wal.write_all_at(&FRAMES, 32).expect("probe write");
                        self.wal.sync_all().expect("probe sync");
                    }
                }
            }
        });
        self.times.push(t0.elapsed());
    }

    /// The rows of `node` against `budgets`: each an id, a percentile and its
    /// time. Smoke has two rows, both medians against the first: the time, and
    /// what the node added to its probe.
    pub(super) fn judged(
        &self,
        o: &Opts,
        what: &str,
        node: &[Duration],
        budgets: &[(&'static str, f64, Duration)],
    ) -> Vec<Row> {
        let row = |id, p, budget| {
            let what = format!("{what}, p{:.0}", p * 100.0);
            timed(o, id, what, pct(node, p), budget)
        };
        if o.smoke {
            let (id, _, budget) = budgets[0];
            let (added, most) = (self.added(node, 0.5), budget * ADDED_FACTOR);
            let verdict = Verdict::of(added < most.as_secs_f64() * 1000.0);
            let added = Row {
                id,
                what: format!("{what}, a sample minus its own probe of the disk, p50"),
                value: format!("{added:+.1} ms"),
                budget: format!("< {}", ms(most)),
                verdict,
            };
            return vec![row(id, 0.5, budget), added];
        }
        let strict = |&(id, p, budget): &(_, _, Duration)| {
            let mut row = row(id, p, budget);
            row.budget += &format!(", judged with the disk alone < {}", ms(budget / 2));
            if pct(&self.times, p) >= budget / 2 {
                row.verdict = Verdict::NotValid;
            }
            row
        };
        budgets.iter().map(strict).collect()
    }

    /// The `p` percentile, in ms, of how much longer each sample of `node` was
    /// than the probe right before it. Two slow moments of the disk differ, so
    /// a sample can be the shorter one.
    fn added(&self, node: &[Duration], p: f64) -> f64 {
        assert_eq!(node.len(), self.times.len(), "a probe for each sample");
        let mut added: Vec<f64> = node
            .iter()
            .zip(&self.times)
            .map(|(n, d)| (n.as_secs_f64() - d.as_secs_f64()) * 1000.0)
            .collect();
        added.sort_by(f64::total_cmp);
        added[(added.len() as f64 * p).ceil() as usize - 1]
    }

    /// What the disk alone took, and what the node added to it.
    pub(super) fn report(&self, id: &'static str, node: &[Duration]) -> Row {
        Row {
            id,
            what: format!(
                "the disk alone, {} sync(s) in a row: p50 {}, p99 {}; p50 of the node: {}, p99 {}; \
                 a sample minus its own probe",
                self.syncs.len(),
                ms(pct(&self.times, 0.5)),
                ms(pct(&self.times, 0.99)),
                ms(pct(node, 0.5)),
                ms(pct(node, 0.99)),
            ),
            value: format!(
                "p50 {:+.1} ms, p99 {:+.1} ms",
                self.added(node, 0.5),
                self.added(node, 0.99)
            ),
            budget: "report".into(),
            verdict: Verdict::Ok,
        }
    }
}
