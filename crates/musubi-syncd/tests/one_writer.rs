//! One writer per Google user: Google asks for one People mutate request at a
//! time per user (O8). The node orders them in memory (`write.rs`,
//! `tenants_of_one_google_user_deliver_contacts_one_at_a_time`), which holds
//! because only one process at a time works on a data directory.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::until;
use common::whole::{BIN, World};
use musubi_store_sqlite::LockFile;
use musubi_testkit::google;
use musubi_testkit::harness::{CRASH_MARK, config, free_addr};

/// Whether process `pid` can still touch a file. The kernel takes its
/// descriptors away, and with them the lock, after its last thread stopped.
fn has_files(pid: u32) -> bool {
    std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|mut d| d.next().is_some())
}

/// A second node on the directory is refused, and the directory is free only
/// once the first process can do nothing any more: here a stopped node still
/// has a store call running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_directory_has_one_process_until_that_one_is_gone() {
    let parked = [("MUSUBI_CRASH_AT", "commit-sse".to_owned())];
    let w = World::start(google::Config::default(), &parked).await;
    let mark = format!("{CRASH_MARK}commit-sse");
    w.node()
        .wait_any_async(&[&mark], Duration::from_secs(20))
        .await
        .expect("a store call is parked");

    let other = w.dir.path().join("other.json");
    let c = config(free_addr(), &w.data(), &w.fake);
    std::fs::write(&other, c.to_string()).expect("config");
    let out = Command::new(BIN)
        .args(["serve".as_ref(), "--config".as_ref(), other.as_os_str()])
        .output()
        .expect("second node");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("in use"), "{out:?}");

    let pid = w.node().pid();
    let kill = Command::new("kill").arg(pid.to_string()).status();
    assert!(kill.expect("kill").success());
    let lock = w.data().join("musubi.lock");
    let _next = until("the lock of the data directory", async || {
        LockFile::try_lock(Path::new(&lock)).ok()
    })
    .await;
    assert!(!has_files(pid), "the stopped node still runs");
}
