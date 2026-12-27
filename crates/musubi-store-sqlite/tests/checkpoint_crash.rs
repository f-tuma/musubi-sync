//! `kill -9` at the checkpointer's crash points: a commit made and the
//! checkpointer not yet woken, a checkpoint about to start, and one that moved
//! every frame before that is noted.
//!
//! The test binary re-runs itself as the child (`checkpoint_crash_child`, a
//! no-op unless `MUSUBI_CC_DIR` is set). What the child knows of its WAL dies
//! with it, so the next run must find every page and move the WAL by itself.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use musubi_model::{Storage, TenantStore};
use musubi_store_sqlite::SqliteStorage;

/// How long the runs here leave a commit in the WAL.
const AFTER: Duration = Duration::from_secs(1);

const POINTS: [&str; 3] = ["checkpoint-ring", "checkpoint-start", "checkpoint-moved"];

/// Writes one item a page until killed, saying each page's number once it is
/// committed. Now and then it waits until its WAL is moved, so that the next
/// commit wakes a sleeping checkpointer and starts the WAL over.
#[test]
fn checkpoint_crash_child() {
    let Ok(dir) = std::env::var("MUSUBI_CC_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let s = SqliteStorage::with_checkpoint_after(dir, 1, AFTER).unwrap();
    if std::env::var_os("MUSUBI_CC_AHEAD").is_some() {
        s.write_ahead_everywhere();
    }
    let mut tn = s.open(TENANT).unwrap();
    let col = tn.collections().unwrap()[0].id;
    let shm = dir.join(format!("tenants/{TENANT}/main.db-shm"));
    let mut n = tn.stats().unwrap().items;
    loop {
        if n.is_multiple_of(8) {
            while !all_moved(&shm) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        tn.apply_page(&page(col, vec![event(&format!("p{n}"), "1", 1)]))
            .unwrap();
        n += 1;
        eprintln!("page {n}");
    }
}

#[test]
fn a_kill_at_each_point_loses_nothing_and_the_next_run_moves_the_wal() {
    std::thread::scope(|s| {
        for point in POINTS {
            for hit in 1..=3 {
                s.spawn(move || kill_at(point, hit, false));
                s.spawn(move || kill_at(point, hit, true));
            }
        }
    });
}

/// `ahead`: the child writes its WAL ahead on every file system.
fn kill_at(point: &str, hit: u32, ahead: bool) {
    let d = TempDir::new();
    {
        let s = storage(d.path());
        collection(&mut s.open(TENANT).unwrap(), "a");
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "checkpoint_crash_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_CC_DIR", d.path())
        .env("MUSUBI_CRASH_AT", format!("{point}:{hit}"))
        .envs(ahead.then_some(("MUSUBI_CC_AHEAD", "1")))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let want = format!("musubi-crashpoint: {point}");
    let (mut said, mut reached) = (0, false);
    for l in BufReader::new(child.stderr.take().unwrap()).lines() {
        let l = l.unwrap();
        if let Some(n) = l.strip_prefix("page ") {
            said = n.parse().unwrap();
        }
        if l == want {
            reached = true;
            break;
        }
    }
    child.kill().unwrap(); // SIGKILL
    child.wait().unwrap();
    assert!(reached, "{point}:{hit}: the child ended first");

    let s = SqliteStorage::with_checkpoint_after(d.path(), 1, AFTER).unwrap();
    let tn = s.open(TENANT).unwrap();
    let items = tn.stats().unwrap().items;
    assert!(items >= said, "{point}:{hit}: {items} of {said} pages");
    let shm = d.path().join(format!("tenants/{TENANT}/main.db-shm"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !all_moved(&shm) {
        assert!(Instant::now() < deadline, "{point}:{hit}: WAL not moved");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(tn.stats().unwrap().items, items);
    println!("{point}:{hit} ahead={ahead}: {items} pages, {said} said");
}
