//! docs/plan/phase3.md K10, `crash_replay`: the node is killed between step
//! 1 and step 2 of a projection (crash point `deliveries-committed`: step 1
//! is committed in `outbox.db`, `main.db` does not have the new state). While it is down, a
//! change of the same entity lands at the provider, so the first ingest page
//! after the restart carries it. After the restart:
//!
//! - replay runs first: when the node applies its first page (crash point
//!   `apply-page`), `meta.projected` already covers the mutation;
//! - the mutation is delivered once, merged with the remote change, and the
//!   provider ends with exactly one object for the entity, every object
//!   behind a placement.
//!
//! An account whose sign-in the provider refuses is marked in `control.db` and
//! has the reason in `main.db`: a kill at either side of the mark loses neither
//! (crash points `account-state` and `account-state-committed`). A sign-in
//! that is stored is also acted on: a kill right after its commit (crash point
//! `sign-in-committed`) leaves the discovery that resumes the account.
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --release --test crash_replay`.

mod common;

use std::time::Duration;

use common::until;
use common::whole::check_store;
use common::writes::{Target, Writes, meta};
use musubi_model::EntityId;
use musubi_testkit::harness::CRASH_MARK;
use serde_json::json;

/// Longest wait for a crash point the test drives the node to.
const POINT: Duration = Duration::from_secs(30);

async fn replay(t: Target) {
    let mut ws = Writes::start(&[]).await;
    let c = ws.create(t, "create", "replayed");
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let entity = v["entity"].as_str().expect("entity").to_owned();
    let id: EntityId = entity.parse().expect("entity id");
    let (at, _) = ws
        .placements()
        .into_iter()
        .find(|(_, p)| p.entity == id)
        .expect("placement");

    // Kill between step 1 and step 2 of the update's projection.
    ws.w.serve(&[("MUSUBI_CRASH_AT", "deliveries-committed:1".into())]);
    let rev = ws.rev(&entity).await.expect("rev").expect("entity");
    let u = ws.update(t, "update", &entity, rev, "ours");
    let (s, v) = ws.post(&u, "").await.expect("update");
    assert_eq!(s, 202, "{v}");
    let pos: u64 = v["position"]
        .as_str()
        .expect("position")
        .parse()
        .expect("pos");
    let mark = format!("{CRASH_MARK}deliveries-committed");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "no projection:\n{}", ws.w.node().tail(40));
    ws.w.kill();
    let outbox = ws.outbox_db();
    assert!(
        meta(&outbox, "applied") >= pos,
        "the outbox has the mutation"
    );
    let deliveries: i64 = outbox
        .query_row(
            "SELECT count(*) FROM deliveries WHERE mutation = ?1 AND state = 'pending'",
            [pos as i64],
            |r| r.get(0),
        )
        .expect("deliveries");
    assert_eq!(deliveries, 1, "step 1 left the update's delivery pending");
    assert!(ws.projected() < pos, "step 2 did not commit");

    // The provider changes the same entity while the node is down.
    ws.edit_remote(t, &at.1, false, "theirs");

    // Replay comes before the first page.
    ws.w.serve(&[("MUSUBI_CRASH_AT", "apply-page:1".into())]);
    let mark = format!("{CRASH_MARK}apply-page");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "no page applied:\n{}", ws.w.node().tail(40));
    ws.w.kill();
    assert!(
        ws.projected() >= pos,
        "a page was applied before the replay of position {pos}"
    );

    ws.w.serve(&[]);
    let v = ws.settle(&u).await;
    assert_eq!(v["state"], "synced", "{v}");
    ws.check(&[(id, t, c.uid.clone())]);
    let objects = ws.objects();
    let o = &objects[&at];
    assert_eq!(
        (o.title.as_str(), o.location.as_deref()),
        ("ours", Some("theirs")),
        "the provider has both changes"
    );
    check_store(&ws.w);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_runs_first_after_a_crash_between_the_steps_google() {
    replay(Target::Google).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_runs_first_after_a_crash_between_the_steps_dav() {
    replay(Target::Dav).await;
}

/// A record the killed node acknowledged but had not applied, in a tenant whose
/// `main.db` has a newer schema at the next start: the start applies it to
/// `outbox.db` and logs the refused tenant once; the node that knows the
/// schema delivers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_record_of_a_refused_tenant_is_kept_and_reported_once() {
    let mut ws = Writes::start(&[]).await;
    let v = ws
        .settle(&ws.create(Target::Google, "first", "first"))
        .await;
    assert_eq!(v["state"], "synced", "{v}");
    ws.w.serve(&[("MUSUBI_CRASH_AT", "outbox-apply:1".into())]);
    let c = ws.create(Target::Google, "create", "kept");
    let (s, v) = ws.post(&c, "").await.expect("create");
    assert_eq!(s, 202, "{v}");
    let pos = v["position"].as_str().expect("position");
    let pos: u64 = pos.parse().expect("a number");
    let mark = format!("{CRASH_MARK}outbox-apply");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "not applied:\n{}", ws.w.node().tail(40));
    ws.w.kill();
    assert!(meta(&ws.outbox_db(), "applied") < pos, "still to apply");

    let main = ws.w.data().join("tenants").join(&ws.w.tenant);
    let main = main.join("main.db");
    let bump = |by: i64| {
        let c = rusqlite::Connection::open(&main).expect("main.db");
        let n = c.execute("UPDATE meta SET v = v + ?1 WHERE k = 'schema'", [by]);
        assert_eq!(n.expect("schema"), 1);
    };
    bump(1);
    ws.w.serve(&[]);
    // The jobs run after the start looked at every tenant.
    let failed = ws.w.node().wait_line("job failed; retrying", POINT);
    assert!(failed.expect("a job").contains("is newer than supported"));
    let log = ws.w.node().tail(usize::MAX);
    let errors: Vec<_> = log.lines().filter(|l| l.contains("ERROR")).collect();
    assert_eq!(errors.len(), 1, "one error for the tenant:\n{log}");
    assert!(errors[0].contains("tenant not opened"), "{log}");
    ws.w.kill();
    assert!(meta(&ws.outbox_db(), "applied") >= pos, "applied");

    bump(-1);
    ws.w.serve(&[]);
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    check_store(&ws.w);
}

/// The DAV password changes and the node is killed at crash point `at`, before
/// or after it marks the account: the restarted node has the account marked
/// and the reason on each of its collections.
async fn refused_sign_in(at: &str) {
    let mut ws = Writes::start(&[]).await;
    ws.w.serve(&[("MUSUBI_CRASH_AT", at.into())]);
    ws.dav.set_password("changed");
    let mark = format!("{CRASH_MARK}{at}");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "not refused:\n{}", ws.w.node().tail(40));
    ws.w.kill();

    ws.w.serve(&[]);
    until("the account marked with its reason", async || {
        let v = ws.get("/v1/collections").await;
        let all = v["collections"].as_array().expect("collections");
        let calendar = all.iter().find(|c| c["id"] == ws.dav_col.as_str());
        let account = &calendar.expect("the DAV calendar")["account"];
        let path = format!("/v1/accounts/{}", account.as_str().expect("account"));
        let marked = ws.get(&path).await["state"] == "reauth_required";
        let own: Vec<_> = all.iter().filter(|c| c["account"] == *account).collect();
        assert_eq!(own.len(), 2, "the calendar and the address book: {v}");
        let named = own.iter().all(|c| c["error"]["message"] == "rejected");
        (marked && named).then_some(())
    })
    .await;
    check_store(&ws.w);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_sign_in_keeps_its_reason_after_a_kill_before_the_mark() {
    refused_sign_in("account-state").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_sign_in_keeps_its_reason_after_a_kill_after_the_mark() {
    refused_sign_in("account-state-committed").await;
}

/// The user signs in again and the node is killed before it answers: the
/// restarted node reads the account, which clears the old reason, without
/// another request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_sign_in_resumes_the_account_after_a_kill() {
    let mut ws = Writes::start(&[]).await;
    ws.dav.set_password("changed");
    let v = ws.get("/v1/collections").await;
    let all = v["collections"].as_array().expect("collections");
    let calendar = all.iter().find(|c| c["id"] == ws.dav_col.as_str());
    let account = calendar.expect("the DAV calendar")["account"].clone();
    let path = format!("/v1/accounts/{}", account.as_str().expect("account"));
    until("the account marked", async || {
        (ws.get(&path).await["state"] == "reauth_required").then_some(())
    })
    .await;

    ws.w.serve(&[("MUSUBI_CRASH_AT", "sign-in-committed".into())]);
    let connect = json!({
        "profile": "generic", "server_url": ws.dav.server_url(),
        "username": "alice", "password": "changed",
    });
    let mark = format!("{CRASH_MARK}sign-in-committed");
    let (api, admin) = (ws.w.api.clone(), ws.w.admin.clone());
    let answer = tokio::spawn(async move {
        api.call("POST", "/v1/accounts/dav", Some(&admin), Some(connect))
            .await
    });
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "not stored:\n{}", ws.w.node().tail(40));
    ws.w.kill();
    let answer = answer.await.expect("request task");
    answer.expect_err("killed before the answer");

    ws.w.serve(&[]);
    until("the account read without its old reason", async || {
        let active = ws.get(&path).await["state"] == "active";
        let v = ws.get("/v1/collections").await;
        let all = v["collections"].as_array().expect("collections");
        let own: Vec<_> = all.iter().filter(|c| c["account"] == account).collect();
        assert_eq!(own.len(), 2, "the calendar and the address book: {v}");
        (active && own.iter().all(|c| c["error"].is_null())).then_some(())
    })
    .await;
    check_store(&ws.w);
}

/// The variant where a rule changes between step 1 and the replay, so the
/// replay computes other deliveries: rules arrive in phase 5 (plan 11.2).
#[tokio::test]
#[ignore = "fáze 5"]
async fn replay_after_a_rule_change_leaves_no_orphan_copy() {
    panic!("rules and their deliveries arrive in phase 5 (docs/plan/phase3.md 11.2)");
}
