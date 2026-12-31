//! The settings from the environment, through the binary.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use common::ADMIN_KEY;
use common::whole::{BIN, World};
use musubi_testkit::harness::{Daemon, free_addr};

const SEED: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

/// `cmd` with the settings of a node at `addr` over `dir`, the admin key in a
/// file and nothing else in the environment.
fn node(cmd: &str, addr: &str, dir: &Path) -> Command {
    let key = dir.join("admin_key");
    std::fs::write(&key, format!("{ADMIN_KEY}\n")).expect("key file");
    let mut c = Command::new(BIN);
    c.arg(cmd)
        .env_clear()
        .env("MUSUBI_LISTEN", addr)
        .env("MUSUBI_DATA_DIR", dir.join("data"))
        .env("MUSUBI_PUBLIC_URL", format!("http://{addr}"))
        .env("MUSUBI_ADMIN_KEY_FILE", key)
        .env("MUSUBI_SIGNING_KEY", SEED)
        .env("MUSUBI_TOKEN_KEY", SEED)
        .env("MUSUBI_GOOGLE_CLIENT_ID", "id")
        .env("MUSUBI_GOOGLE_CLIENT_SECRET", "secret");
    c
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn a_node_runs_and_is_managed_without_a_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = free_addr().to_string();
    let d = Daemon::spawn(node("serve", &addr, dir.path())).expect("spawn");
    let up = d.wait_line("listening on", Duration::from_secs(30));
    assert!(up.is_some(), "{}", d.tail(20));

    let health = node("health", &addr, dir.path()).output().expect("health");
    assert!(health.status.success(), "{}", stderr(&health));
    let to = dir.path().join("backup");
    let mut backup = node("backup", &addr, dir.path());
    let backup = backup.arg("--to").arg(&to).output().expect("backup");
    assert!(backup.status.success(), "{}", stderr(&backup));
}

#[test]
fn a_wrong_setting_stops_the_start_before_the_data_directory_is_touched() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = node("serve", "127.0.0.1:0", dir.path());
    let c = c.env("MUSUBI_TOKEN_KEY", "hunter2").output().expect("run");
    assert_eq!(c.status.code(), Some(1));
    assert_eq!(
        stderr(&c),
        "musubi-syncd: the settings in the environment are missing or wrong:\n  \
         MUSUBI_TOKEN_KEY must be standard base64 of exactly 32 bytes\n"
    );
    assert!(!dir.path().join("data").exists());
}

/// The file alone counts, and a variable that is not read is named.
#[tokio::test(flavor = "multi_thread")]
async fn with_a_file_the_environment_changes_nothing() {
    let set = ("MUSUBI_LISTEN", "127.0.0.1:1".to_owned());
    let w = World::start(Default::default(), &[set]).await;
    let said = w.node().wait_line("MUSUBI_LISTEN", Duration::from_secs(5));
    let said = said.expect("a warning");
    assert!(said.contains("is set but not read"), "{said}");
}
