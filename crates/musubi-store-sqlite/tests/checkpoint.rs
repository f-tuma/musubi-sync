//! The background checkpointer: it moves every commit to `main.db` without
//! being asked again, and leaves a WAL with nothing new alone (plan 3.2). A
//! small one collects commits first, across a close too, because the first
//! commit after a checkpoint of everything syncs a new WAL header.
//!
//! What was moved is read from the WAL index file (`main.db-shm`,
//! <https://sqlite.org/walformat.html#the_wal_index_file_format>), so the
//! tests run no checkpoint of their own.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use musubi_model::{Storage, TenantId, TenantStore};
use musubi_store_sqlite::{SqliteStorage, SqliteTenant};
use musubi_testkit::wal::{between_writes, zeros_ahead};
use rusqlite::Connection;

/// How long most tests leave a commit in the WAL.
const AFTER: Duration = Duration::from_secs(1);
/// Longer than any test.
const LONG: Duration = Duration::from_secs(600);

/// A storage that writes its WALs ahead, whatever the file system here.
fn opened(dir: &Path, capacity: usize, after: Duration) -> SqliteStorage {
    let s = SqliteStorage::with_checkpoint_after(dir, capacity, after).unwrap();
    s.write_ahead_everywhere();
    s
}

fn moved(dir: &Path, t: TenantId) -> bool {
    let shm = dir.join("tenants").join(t.to_string()).join("main.db-shm");
    all_moved(&shm)
}

fn wait_moved(dir: &Path, t: TenantId) {
    // One second after the commit, and room for a loaded machine.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !moved(dir, t) {
        assert!(Instant::now() < deadline, "{t}: frames left in the WAL");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn write(tn: &mut SqliteTenant, n: u32) {
    let col = tn.collections().unwrap()[0].id;
    tn.apply_page(&page(col, vec![event(&format!("e{n}"), "1", 1)]))
        .unwrap();
}

#[test]
fn a_wal_with_nothing_new_is_left_alone() {
    let d = TempDir::new();
    let s = opened(d.path(), 64, AFTER);
    let mut open: Vec<_> = (1..=64)
        .map(|i| {
            let t = TenantId::from_u128(i);
            s.create_tenant(t).unwrap();
            let mut tn = s.open(t).unwrap();
            collection(&mut tn, "a");
            (t, tn)
        })
        .collect();
    for (t, _) in &open {
        wait_moved(d.path(), *t);
    }
    // One more round for a checkpoint that ended just before the count.
    std::thread::sleep(Duration::from_millis(1500));
    let counts = |open: &[(TenantId, SqliteTenant)]| -> Vec<u64> {
        open.iter()
            .map(|(_, tn)| tn.passive_checkpoints())
            .collect()
    };
    let before = counts(&open);
    assert!(before.iter().all(|n| *n > 0), "{before:?}");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(counts(&open), before, "idle tenants were checkpointed");

    // A commit is moved with no other one after it, and only its WAL is.
    let (t, tn) = &mut open[7];
    write(tn, 0);
    assert!(!moved(d.path(), *t));
    wait_moved(d.path(), *t);
    std::thread::sleep(Duration::from_millis(1500));
    let mut want = before;
    want[7] += 1;
    assert_eq!(counts(&open), want);
}

#[test]
fn frames_a_reader_held_back_are_moved_once_it_ends() {
    let d = TempDir::new();
    let s = opened(d.path(), 1, AFTER);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    collection(&mut tn, "a");
    let main = d
        .path()
        .join("tenants")
        .join(TENANT.to_string())
        .join("main.db");
    let mut reader = Connection::open(main).unwrap();
    let snapshot = reader.transaction().unwrap();
    let _: i64 = snapshot
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .unwrap();
    write(&mut tn, 0);
    let tried = tn.passive_checkpoints();
    let deadline = Instant::now() + Duration::from_secs(20);
    while tn.passive_checkpoints() < tried + 2 {
        assert!(Instant::now() < deadline, "not tried again");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!moved(d.path(), TENANT), "the reader holds the frames back");
    drop(snapshot);
    wait_moved(d.path(), TENANT);
}

#[test]
fn a_wal_left_by_an_earlier_run_is_moved_after_open() {
    let d = TempDir::new();
    let s = opened(d.path(), 8, LONG);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    collection(&mut tn, "a");
    write(&mut tn, 0);
    // The files as a killed process leaves them.
    let copy = TempDir::new();
    let name = Path::new("tenants").join(TENANT.to_string());
    std::fs::create_dir_all(copy.path().join(&name)).unwrap();
    for f in ["main.db", "main.db-wal", "outbox.db"] {
        std::fs::copy(
            d.path().join(&name).join(f),
            copy.path().join(&name).join(f),
        )
        .unwrap();
    }
    let s = opened(copy.path(), 2, AFTER);
    // Once all of another tenant is moved the checkpointer sleeps for good.
    let other = TenantId::from_u128(99);
    s.create_tenant(other).unwrap();
    collection(&mut s.open(other).unwrap(), "a");
    wait_moved(copy.path(), other);
    std::thread::sleep(Duration::from_millis(1500));
    let tn = s.open(TENANT).unwrap();
    assert_eq!(tn.stats().unwrap().items, 1);
    assert!(!moved(copy.path(), TENANT));
    wait_moved(copy.path(), TENANT);
}

fn wal(dir: &Path) -> std::path::PathBuf {
    dir.join(format!("tenants/{TENANT}/main.db-wal"))
}

/// The header of the WAL: each start of it over changes the checkpoint number
/// and the salts (<https://sqlite.org/fileformat2.html#the_write_ahead_log>).
fn header(dir: &Path) -> Vec<u8> {
    std::fs::read(wal(dir)).unwrap()[..32].to_vec()
}

#[test]
fn a_small_wal_collects_commits_and_is_moved_once_it_grows() {
    let d = TempDir::new();
    let s = opened(d.path(), 8, LONG);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    let first = header(d.path());
    for n in 0..3 {
        // Apart as single edits are: each checkpoint between them is a header more.
        std::thread::sleep(Duration::from_millis(1200));
        write(&mut tn, n);
    }
    assert_eq!(tn.passive_checkpoints(), 0);
    assert_eq!(header(d.path()), first, "the WAL was started over");

    let items = (0..140).map(|i| big(&format!("b{i}"), 64 << 10)).collect();
    tn.apply_page(&page(col, items)).unwrap();
    assert!(tn.stats().unwrap().wal_bytes >= 8 << 20);
    wait_moved(d.path(), TENANT);
}

#[test]
fn a_small_wal_stays_at_the_close_and_the_next_open_goes_on_with_it() {
    let d = TempDir::new();
    let s = opened(d.path(), 8, LONG);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    write(&mut tn, 0);
    let _ = tn.stats().unwrap(); // a reader to close too
    let first = header(d.path());
    let open = std::fs::metadata(wal(d.path())).unwrap().len();
    assert!(open >= 256 << 10, "{open} bytes: not written ahead");
    drop((tn, s));
    assert_eq!(header(d.path()), first, "the close removed the WAL");
    let kept = std::fs::metadata(wal(d.path())).unwrap().len();
    assert!(kept < 256 << 10, "{kept} bytes: the close kept the room");

    let s = opened(d.path(), 1, LONG);
    let mut tn = s.open(TENANT).unwrap();
    write(&mut tn, 1);
    assert_eq!(tn.stats().unwrap().items, 2);
    assert_eq!(header(d.path()), first, "the WAL was started over");

    // One that grew is moved by the close and removed.
    let items = (0..8).map(|i| big(&format!("b{i}"), 64 << 10)).collect();
    tn.apply_page(&page(col, items)).unwrap();
    drop((tn, s));
    assert!(!wal(d.path()).exists());
    let s = opened(d.path(), 1, LONG);
    assert_eq!(s.open(TENANT).unwrap().stats().unwrap().items, 10);
}

#[test]
fn a_wal_with_everything_moved_is_removed_by_the_close() {
    let d = TempDir::new();
    let s = opened(d.path(), 1, AFTER);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    collection(&mut tn, "a");
    write(&mut tn, 0);
    let ran = tn.passive_checkpoints();
    wait_moved(d.path(), TENANT);
    let deadline = Instant::now() + Duration::from_secs(20);
    while tn.passive_checkpoints() == ran {
        assert!(Instant::now() < deadline, "the checkpoint did not end");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop((tn, s));
    assert!(!wal(d.path()).exists());
}

/// Tenants closed by one thread while others open and commit to them: each
/// close cuts the room of a WAL another may just write to.
#[test]
fn tenants_closed_and_written_at_once_lose_no_commit() {
    const THREADS: usize = 4;
    const COMMITS: usize = 150;
    let d = TempDir::new();
    let s = opened(d.path(), 1, LONG);
    let tenants = [TenantId::from_u128(1), TenantId::from_u128(2)];
    let cols = tenants.map(|t| {
        s.create_tenant(t).unwrap();
        collection(&mut s.open(t).unwrap(), "a")
    });
    std::thread::scope(|scope| {
        for th in 0..THREADS {
            let s = &s;
            scope.spawn(move || {
                for i in 0..COMMITS {
                    let k = (th + i) % 2;
                    let item = big(&format!("t{th}i{i}"), 20_000 + (i % 7) * 9_000);
                    let mut tn = s.open(tenants[k]).unwrap();
                    tn.apply_page(&page(cols[k], vec![item])).unwrap();
                }
            });
        }
    });
    drop(s);
    let s = opened(d.path(), 2, LONG);
    for t in tenants {
        let items = s.open(t).unwrap().stats().unwrap().items;
        assert_eq!(items, (THREADS * COMMITS / 2) as u64, "{t}");
        let main = d.path().join(format!("tenants/{t}/main.db"));
        let ok: String = Connection::open(main)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok", "{t}");
    }
}

#[test]
fn a_tenant_that_closes_and_opens_again_has_its_wal_moved_in_time() {
    let d = TempDir::new();
    // One tenant stays cached, so that opening the other closes it.
    let s = opened(d.path(), 1, AFTER);
    let other = TenantId::from_u128(99);
    s.create_tenant(TENANT).unwrap();
    s.create_tenant(other).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    collection(&mut tn, "a");
    write(&mut tn, 0);
    drop(tn);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut opens = 0;
    // Each open is much shorter than AFTER. A close removes a WAL with
    // everything moved.
    loop {
        s.open(other).unwrap();
        if !wal(d.path()).exists() {
            break;
        }
        assert!(Instant::now() < deadline, "not moved in {opens} opens");
        assert_eq!(s.open(TENANT).unwrap().stats().unwrap().items, 1);
        opens += 1;
    }
    assert!(opens > 0, "moved by the first close");
}

/// The bench takes the zeros out of what the node wrote and judges the rest,
/// so no byte of a frame may count as one: neither of a commit longer than the
/// room nor past the length up to which there are zeros.
#[test]
fn the_zeros_of_a_wal_are_told_from_its_frames() {
    let d = TempDir::new();
    let s = opened(d.path(), 1, LONG);
    s.create_tenant(TENANT).unwrap();
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    let wal = wal(d.path());
    let len = || std::fs::metadata(&wal).unwrap().len();
    let first = len();
    let (mut was, mut zeros, mut frames) = (first, 0, 0);
    // Short of 8 MiB, from which the WAL is moved between two commits and cut.
    for i in 0..45 {
        // Every tenth is longer than the room, the first with little of it.
        let size = if i % 10 == 0 { 300 << 10 } else { 40 << 10 };
        tn.apply_page(&page(col, vec![big(&format!("b{i}"), size)]))
            .unwrap();
        let one = zeros_ahead(&wal, was, len()).unwrap().expect("one commit");
        assert!(between_writes(len()), "{} bytes after a commit", len());
        let grown = len() - was;
        if was >= 4 << 20 {
            assert_eq!(one, 0, "zeros past 4 MiB");
        }
        zeros += one;
        frames += grown - one;
        was = len();
    }
    assert!(was > 4 << 20, "{was} bytes: the zeros did not end");
    assert!(zeros > 0 && frames > was - (4 << 20), "{zeros} {frames}");
    assert_eq!(zeros_ahead(&wal, first, was).unwrap(), Some(zeros));
    // A length the commits do not lead to.
    assert_eq!(zeros_ahead(&wal, first, was - 1).unwrap(), None);
}
