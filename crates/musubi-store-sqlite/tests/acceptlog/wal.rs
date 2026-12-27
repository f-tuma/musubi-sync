use std::sync::Mutex;
use std::time::Instant;

use musubi_store_sqlite::acceptlog::HoldAt;

use super::held::{Held, STUCK};
use super::*;

/// What a closed outbox may keep in its WAL.
const KEPT: u64 = 256 << 10;

/// The size of the `-wal` file of the outbox at `outbox`.
fn wal(outbox: &Path) -> u64 {
    let wal = outbox.with_file_name("outbox.db-wal");
    std::fs::metadata(wal).unwrap().len()
}

fn tenants(n: u128) -> Vec<TenantId> {
    (1..=n).map(TenantId::from_u128).collect()
}

/// With more tenants writing in turn than outboxes stay open each change
/// closes one, and nothing but that bounds the WAL it leaves: without a
/// rotation the idle applier brings every closed outbox to 256 KB or less.
#[test]
fn acceptlog_closed_outboxes_keep_a_small_wal() {
    const OPEN: usize = 2;
    let ts = tenants(6);
    let d = TempDir::new().unwrap();
    let mut n = Node::new(d.path(), &ts);
    n.segment_bytes = 64 << 20;
    let mut o = n.options();
    o.open_outboxes = OPEN;
    let a = Acceptor::open(n.control.clone(), o).unwrap();
    for i in 0..60 {
        for &t in &ts {
            put(&a, t, &format!("{i}-{}", "x".repeat(400)), 1).unwrap();
        }
    }
    // Visits every tenant in turn, so the last ones stay open.
    applied(&a);
    assert_eq!(n.segments().len(), 1, "no rotation");
    let since = Instant::now();
    for &t in &ts[..ts.len() - OPEN] {
        while wal(&n.outbox(t)) > KEPT {
            assert!(since.elapsed() < STUCK, "{t} keeps {}", wal(&n.outbox(t)));
            std::thread::yield_now();
        }
    }
    a.close().unwrap();
}

/// A record that closes another outbox is applied before that one's WAL is
/// folded. An applier that is never idle lets at most nine wait, and closing
/// folds the rest.
#[test]
fn acceptlog_folds_after_the_record() {
    let ts = tenants(14);
    let d = TempDir::new().unwrap();
    let mut n = Node::new(d.path(), &ts);
    n.segment_bytes = 64 << 20;
    let mut o = n.options();
    o.open_outboxes = 1;
    let paths: Vec<_> = ts.iter().map(|&t| (t, n.outbox(t))).collect();
    // How many closed outboxes are over the limit when a tenant's first
    // record is applied, tenant by tenant.
    let waiting = Arc::new(Mutex::new(Vec::<(TenantId, usize)>::new()));
    let seen = waiting.clone();
    o.on_applied = Some(Arc::new(move |t, _| {
        let mut seen = seen.lock().unwrap();
        if seen.last().is_none_or(|l| l.0 != t) {
            let over = |(u, p): &&(TenantId, PathBuf)| *u != t && wal(p) > KEPT;
            seen.push((t, paths.iter().filter(over).count()));
        }
    }));
    // Everything is queued behind the first record, so there is no idle moment.
    let h = Held::open_with(&n, o, HoldAt::BeforeCommit);
    for &t in &ts {
        for i in 0..40 {
            put(&h.a, t, &format!("{i}-{}", "x".repeat(400)), 1).unwrap();
        }
    }
    h.reached();
    h.release.send(()).unwrap();
    h.a.close().unwrap();
    let want: Vec<_> = ts.iter().enumerate().map(|(i, &t)| (t, i.min(9))).collect();
    assert_eq!(*waiting.lock().unwrap(), want);
    for &t in &ts[..ts.len() - 1] {
        assert!(wal(&n.outbox(t)) <= KEPT, "{t} after the close");
    }
}

/// Outboxes that reach the limit together are not folded one after another in
/// front of the records that wait: the smaller the WAL, the more records lie
/// before its fold, and still every WAL stays small.
#[test]
fn acceptlog_spreads_the_folds_while_records_wait() {
    let ts = tenants(14);
    let d = TempDir::new().unwrap();
    let mut n = Node::new(d.path(), &ts);
    n.segment_bytes = 64 << 20;
    let mut o = n.options();
    o.open_outboxes = 1;
    let paths: Vec<_> = ts.iter().map(|&t| n.outbox(t)).collect();
    // The WAL of every tenant after each record.
    let sizes = Arc::new(Mutex::new(Vec::<Vec<u64>>::new()));
    let seen = sizes.clone();
    o.on_applied = Some(Arc::new(move |_, _| {
        let now = paths.iter().map(|p| {
            let wal = p.with_file_name("outbox.db-wal");
            std::fs::metadata(wal).map_or(0, |m| m.len())
        });
        seen.lock().unwrap().push(now.collect());
    }));
    // Everything is queued behind the first record, so there is no idle moment.
    let h = Held::open_with(&n, o, HoldAt::BeforeCommit);
    for i in 0..60 {
        for &t in &ts {
            put(&h.a, t, &format!("{i}-{}", "x".repeat(400)), 1).unwrap();
        }
    }
    h.reached();
    h.release.send(()).unwrap();
    h.a.close().unwrap();
    let sizes = sizes.lock().unwrap();
    assert_eq!(sizes.len(), 60 * ts.len(), "one record at a time");
    // Which record each fold came before, and the size it folded.
    let folds: Vec<_> = (1..sizes.len())
        .flat_map(|i| (0..ts.len()).map(move |t| (i, t)))
        .filter(|&(i, t)| sizes[i][t] < sizes[i - 1][t])
        .map(|(i, t)| (i, sizes[i - 1][t]))
        .collect();
    assert!(folds.len() >= ts.len(), "{folds:?}");
    let due = |w: &[(usize, u64)]| (w[1].0 - w[0].0) as u64 * w[1].1 >= 16 * KEPT;
    assert!(folds.windows(2).all(due), "{folds:?}");
    let largest = sizes.iter().flatten().max().unwrap();
    assert!(*largest < 4 * KEPT, "{largest} {folds:?}");
}
