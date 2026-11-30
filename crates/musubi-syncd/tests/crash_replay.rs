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
//! Run: `cargo test -p musubi-syncd --features crash-points --release --test crash_replay`.

mod common;

use std::time::Duration;

use common::whole::check_store;
use common::writes::{Target, Writes, meta};
use musubi_model::EntityId;
use musubi_testkit::harness::CRASH_MARK;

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

/// The variant where a rule changes between step 1 and the replay, so the
/// replay computes other deliveries: rules arrive in phase 5 (plan 11.2).
#[tokio::test]
#[ignore = "fáze 5"]
async fn replay_after_a_rule_change_leaves_no_orphan_copy() {
    panic!("rules and their deliveries arrive in phase 5 (docs/plan/phase3.md 11.2)");
}
