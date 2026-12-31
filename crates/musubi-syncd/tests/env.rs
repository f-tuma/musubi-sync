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

/// As the first process of a container the node gets only the signals it
/// handles. Exit 0 says that it did; unhandled, the signal would be the status.
#[test]
fn a_stop_while_the_settings_are_read_ends_the_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = node("serve", "127.0.0.1:0", dir.path());
    let key = dir.path().join("held");
    let made = Command::new("mkfifo").arg(&key).status();
    assert!(made.expect("mkfifo").success());
    let mut d = {
        c.env("MUSUBI_ADMIN_KEY_FILE", &key);
        Daemon::spawn(c).expect("spawn")
    };
    // Opens once the node has it open, and waits in the read.
    let _held = std::fs::File::create(&key).expect("the node reads its key");
    let kill = Command::new("kill").arg(d.pid().to_string()).status();
    assert!(kill.expect("kill").success());
    let end = d.wait().expect("wait");
    assert_eq!(end.code(), Some(0), "{end:?} {}", d.tail(20));
    assert!(!dir.path().join("data").exists());
}

#[test]
fn a_secret_file_others_can_read_is_named() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut c = node("serve", &free_addr().to_string(), dir.path());
    let closed = dir.path().join("token_key");
    std::fs::write(&closed, SEED).expect("key file");
    for (file, mode) in [
        (dir.path().join("admin_key"), 0o644),
        (closed.clone(), 0o600),
    ] {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(file, mode).expect("mode");
    }
    c.env_remove("MUSUBI_TOKEN_KEY")
        .env("MUSUBI_TOKEN_KEY_FILE", closed);
    let d = Daemon::spawn(c).expect("spawn");
    let up = d.wait_line("listening on", Duration::from_secs(30));
    assert!(up.is_some(), "{}", d.tail(20));
    let log = d.into_log();
    let said: Vec<_> = log.lines().filter(|l| l.contains("readable by")).collect();
    assert_eq!(said.len(), 1, "{log}");
    assert!(said[0].contains("MUSUBI_ADMIN_KEY_FILE"), "{log}");
    assert!(!said[0].contains(&*dir.path().to_string_lossy()), "{log}");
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
