//! One writer per Google user: Google asks for one People mutate request at a
//! time per user (O8). The adapter orders them in memory, which holds because
//! only one process at a time works on a data directory, and because accounts
//! of one user share the order whichever tenant connected them.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::whole::{BIN, World};
use common::{Node, until};
use jiff::Timestamp;
use musubi_google::PeopleCodec;
use musubi_model::capability::ProviderId;
use musubi_model::control::{AccountRecord, AccountState, ControlStore as _};
use musubi_model::provider::{Credential, Provider as _};
use musubi_model::write::{CodecWrite as _, ContactPatch};
use musubi_model::{
    AccountId, ApplyOutcome, CollectionRef, EntityKind, PlacementId, RemoteKey, WriteOp,
    WriteRequest,
};
use musubi_store_sqlite::LockFile;
use musubi_testkit::account_cx;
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

/// Two tenants connect the same Google user: their contacts go out one at a time.
#[tokio::test(flavor = "multi_thread")]
async fn tenants_of_one_google_user_write_contacts_in_turn() {
    let n = Node::start().await;
    let mut accounts = Vec::new();
    for id in 1..=2 {
        let account = AccountId::from_u128(id);
        let user = AccountRecord {
            id: account,
            tenant: n.tenant().await,
            provider: ProviderId("google".into()),
            subject: "ada".into(),
            state: AccountState::Active,
        };
        n.app.control().upsert_account(&user).expect("account");
        accounts.push(account);
    }
    assert_ne!(accounts[0], accounts[1]);
    let write = async |account: AccountId, client: u8| {
        let mut cx = account_cx(account, Timestamp::now());
        cx.credential = Credential::Bearer(n.google.access_token().into());
        let patch = serde_json::json!({ "uid": "ada", "name": { "given": "Ada" } });
        let serde_json::Value::Object(patch) = patch else {
            unreachable!("an object")
        };
        let req = WriteRequest::new(
            EntityKind::Contact,
            WriteOp::create(
                CollectionRef("people/me/connections".into()),
                RemoteKey(PlacementId::from_bytes([client; 16]).to_string()),
                PeopleCodec::encode(None, &ContactPatch(patch)).expect("encode"),
            ),
            Timestamp::now(),
        );
        let out = n
            .app
            .google()
            .writer()
            .expect("writer")
            .apply(&cx, &req)
            .await;
        assert!(matches!(out, Ok(ApplyOutcome::Applied { .. })), "{out:?}");
    };
    // The latency gives a second request room to overlap the first.
    n.google.set_latency(Duration::from_millis(100));
    tokio::join!(write(accounts[0], 1), write(accounts[1], 2));
    assert_eq!(n.google.max_in_flight(), 1);
}
