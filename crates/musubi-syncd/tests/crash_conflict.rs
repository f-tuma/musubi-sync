//! docs/plan/phase3.md R10, `crash_conflict`: the node is killed between
//! the two commits of an incoming page that leaves a mutation with nothing
//! to deliver (crash point `stale-marks`: `main.db` has the page and its
//! conflict rows, `outbox.db` not the delivery's stale mark). The provider
//! deleted the event while Google refused our update, so the update loses
//! whole. After the restart its delivery ends `conflict`, never `synced`:
//! the conflict rows name the mutation.
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --release --test crash_conflict`.

mod common;

use std::time::Duration;

use common::until;
use common::writes::{Target, Writes};
use musubi_model::EntityId;
use musubi_testkit::google::{Endpoint, Fault};
use musubi_testkit::harness::CRASH_MARK;

/// Longest wait for the crash point.
const POINT: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_row_settles_its_delivery_after_a_crash_between_commits() {
    let mut ws = Writes::start(&[]).await;
    let c = ws.create(Target::Google, "create", "deleted");
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let entity = v["entity"].as_str().expect("entity").to_owned();
    let id: EntityId = entity.parse().expect("entity id");
    let (at, _) = ws
        .placements()
        .into_iter()
        .find(|(_, p)| p.entity == id)
        .expect("placement");

    // A delta brings the deletion below only once the collections are read
    // whole. A first read still running sees an absence instead, and one of an
    // item no listing has confirmed is asked about again a minute later.
    until("the first full reads", async || {
        let reading: i64 =
            ws.w.main_db()
                .query_row(
                    "SELECT count(*) FROM collections
                     WHERE gone = 0 AND (coverage <> 2 OR active_read IS NOT NULL)",
                    [],
                    |r| r.get(0),
                )
                .expect("collections");
        (reading == 0).then_some(())
    })
    .await;

    // Google refuses the update's patch before applying it (`429`, retry
    // after 1 s): the account's reads go on after the second, the delivery
    // waits for the recovery pass. The patch is held until the event is
    // deleted: once it is in flight, the update is projected.
    ws.w.serve(&[("MUSUBI_CRASH_AT", "stale-marks:1".into())]);
    ws.w.fake.fail(
        Endpoint::EventsPatch,
        Fault::rate_limited(Some(1)),
        u32::MAX,
    );
    ws.w.fake.hold();
    let rev = ws.rev(&entity).await.expect("rev").expect("entity");
    let u = ws.update(Target::Google, "update", &entity, rev, "ours");
    let (s, v) = ws.post(&u, "").await.expect("update");
    assert_eq!(s, 202, "{v}");
    let pos: i64 = v["position"]
        .as_str()
        .expect("position")
        .parse()
        .expect("pos");
    ws.held(Target::Google).await;
    ws.w.fake.delete_event(&ws.w.fake.primary(), &at.1);
    ws.w.fake.release();

    // The incoming deletion: killed between its page and the stale marks.
    let mark = format!("{CRASH_MARK}stale-marks");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "no stale marks:\n{}", ws.w.node().tail(40));
    ws.w.kill();
    ws.w.fake.clear_faults();

    let rows: i64 =
        ws.w.main_db()
            .query_row(
                "SELECT count(*) FROM conflict_mutations WHERE pos = ?1",
                [pos],
                |r| r.get(0),
            )
            .expect("conflict rows");
    assert!(rows > 0, "main.db has the conflict rows of the update");
    let (state, stale): (String, bool) = ws
        .outbox_db()
        .query_row(
            "SELECT state, COALESCE(json_extract(CAST(outcome AS TEXT), '$.stale'), 0)
             FROM deliveries WHERE mutation = ?1",
            [pos],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("delivery");
    assert!(
        (state == "pending" || state == "sent") && !stale,
        "the stale mark is not written: {state}, stale {stale}"
    );

    ws.w.serve(&[]);
    let v = ws.settle(&u).await;
    assert_eq!(v["state"], "conflict", "{v}");
}
