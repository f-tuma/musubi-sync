//! The disk's own part of a time that waits for syncs: the same number of
//! syncs in a row on the same filesystem without the node, right before each
//! sample. A budget is judged only when the disk alone leaves the node more
//! than half of its limit; otherwise the row is [`Verdict::NotValid`].

use std::io::Write as _;

use super::*;

pub(super) struct Disk {
    file: std::fs::File,
    syncs: usize,
    times: Vec<Duration>,
}

impl Disk {
    /// For samples of `n` that wait for `syncs` syncs one after another.
    pub(super) fn beside(n: &Node, syncs: usize) -> Self {
        let path = n.dir.path().join("probe");
        Self {
            file: std::fs::File::create_new(path).expect("probe"),
            syncs,
            times: Vec::new(),
        }
    }

    /// Appends a page and syncs it, `syncs` times in a row.
    pub(super) fn probe(&mut self) {
        let t0 = Instant::now();
        tokio::task::block_in_place(|| {
            for _ in 0..self.syncs {
                self.file.write_all(&[7; 4096]).expect("probe write");
                self.file.sync_data().expect("probe sync");
            }
        });
        self.times.push(t0.elapsed());
    }

    /// The row [`timed`] gives the percentile `p` of `node`.
    pub(super) fn judged(
        &self,
        o: &Opts,
        id: &'static str,
        what: String,
        (node, p): (&[Duration], f64),
        budget: Duration,
    ) -> Row {
        let (alone, half) = (pct(&self.times, p), limit(o, id, budget) / 2);
        let mut row = timed(o, id, what, pct(node, p), budget);
        row.budget += &format!(", judged with the disk alone < {}", ms(half));
        if alone >= half {
            row.verdict = Verdict::NotValid;
        }
        row
    }

    /// What the disk alone took, and how much more `node` did.
    pub(super) fn report(&self, id: &'static str, node: &[Duration]) -> Row {
        let disk = |p| pct(&self.times, p);
        let over = |p| ms(pct(node, p).saturating_sub(disk(p)));
        Row {
            id,
            what: format!(
                "the disk alone, {} synced appends in a row: p50 {}, p99 {}; the node adds",
                self.syncs,
                ms(disk(0.5)),
                ms(disk(0.99))
            ),
            value: format!("p50 {}, p99 {}", over(0.5), over(0.99)),
            budget: "report".into(),
            verdict: Verdict::Ok,
        }
    }
}
