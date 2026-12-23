//! docs/plan/phase3.md K10, `crash_write`: `kill -9` of the whole
//! `musubi-syncd` binary during write load against the fake Google server
//! and the fake DAV server at once. Every round starts the node, sends a
//! few creates and updates (some of them with a same-field change at the
//! provider first, so the losing value lands in `conflicts`; some with the
//! provider's answer lost after its commit, so delivery is uncertain) and
//! kills the node at a named crash point, right after the `k`-th acknowledged mutation, or
//! right after a client was answered `synced`, before the outcome is in the accept log. The
//! restarted node gets every request again under the same key; once all of
//! them ended, the provider check holds: every acknowledged mutation's
//! entity is on exactly one object of its provider, no UID is there twice,
//! and no object is without a placement (or placement without an object).
//!
//! `MUSUBI_WRITE_CRASH_ROUNDS` (200) rounds, `MUSUBI_CRASH_SEED` the seed.
//! A failing round prints the seed; `MUSUBI_CRASH_SEED=<seed>` replays the
//! plan (the kill moment inside a point's `n`-th hit is reproducible, the
//! interleaving with delivery is not).
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --release --test crash_write`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use common::whole::check_store;
use common::within;
use common::writes::{Request, Target, WAIT, Writes};
use musubi_model::EntityId;
use musubi_testkit::dav::{Fault as DavFault, Req};
use musubi_testkit::google::{Endpoint, Fault};
use musubi_testkit::harness::{CRASH_MARK, Rng};

/// Named crash points on the write path: the accept log (accepts, `Sent`
/// and `Outcome` alike), its applier, and both steps of the projection.
const POINTS: [&str; 6] = [
    "acceptlog-before-write",
    "acceptlog-after-sync",
    "outbox-apply",
    "deliveries-committed",
    "project",
    "project-committed",
];

/// What a round of [`Kill::Synced`] reached: its outcome was not in the outbox.
const UNWRITTEN: &str = "synced before its outcome was written";

/// How often the mark of a parked node is looked for.
const POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy)]
enum Kill {
    /// Right after the `k`-th acknowledged mutation of the round.
    Acked(usize),
    /// Right after the first request answered `synced`: its outcome still
    /// waits for the next sync of the log.
    Synced,
    /// At the `n`-th hit of a crash point.
    Point(&'static str, u64),
}

fn plan(round: u64, rng: &mut Rng) -> Kill {
    if round % 6 == 3 {
        return Kill::Synced;
    }
    if round.is_multiple_of(3) {
        return Kill::Acked(1 + rng.below(4) as usize);
    }
    let name = POINTS[(round / 3 * 2 + round % 3 - 1) as usize % POINTS.len()];
    Kill::Point(name, 1 + rng.below(4))
}

/// An entity a create made: its provider and UID.
type Made = (EntityId, Target, Option<String>);

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn writes_survive_sigkill_without_duplicates_or_orphans() {
    let rounds: u64 =
        std::env::var("MUSUBI_WRITE_CRASH_ROUNDS").map_or(200, |v| v.parse().expect("rounds"));
    let seed: u64 = std::env::var("MUSUBI_CRASH_SEED").map_or_else(
        |_| jiff::Timestamp::now().as_nanosecond() as u64,
        |v| v.parse().expect("seed"),
    );
    println!("crash_write: seed {seed}, {rounds} rounds");
    let mut rng = Rng::new(seed);
    let mut ws = Writes::start(&[]).await;
    let mut made: Vec<Made> = Vec::new();
    let mut reached = BTreeSet::new();
    let mut ends = BTreeMap::new();
    for r in 0..rounds {
        let kill = plan(r, &mut rng);
        let hit = round(&mut ws, &mut rng, &mut made, &mut ends, r, kill).await;
        if let Some(name) = hit {
            reached.insert(name);
        }
        ws.check(&made);
        check_store(&ws.w);
        println!(
            "crash_write: round {r} {kill:?} hit {hit:?}, {} entities",
            made.len()
        );
    }
    let conflicts: i64 =
        ws.w.main_db()
            .query_row("SELECT count(*) FROM conflicts", [], |r| r.get(0))
            .expect("conflicts");
    println!("crash_write: ends {ends:?}, {conflicts} conflicts, kills {reached:?}");
    if rounds >= 50 {
        assert!(conflicts > 0, "the load made no conflict");
        for p in POINTS.into_iter().chain([UNWRITTEN]) {
            assert!(reached.contains(p), "no kill at {p}; reached {reached:?}");
        }
    }
}

/// One round: load, kill, restart, every request answered.
async fn round(
    ws: &mut Writes,
    rng: &mut Rng,
    made: &mut Vec<Made>,
    ends: &mut BTreeMap<String, u64>,
    r: u64,
    kill: Kill,
) -> Option<&'static str> {
    let env = match kill {
        Kill::Point(name, n) => vec![("MUSUBI_CRASH_AT", format!("{name}:{n}"))],
        Kill::Acked(_) | Kill::Synced => Vec::new(),
    };
    ws.w.serve(&env);
    let reqs = load(ws, rng, made, r).await;
    let mut acked = BTreeSet::new();
    let mut synced = None;
    let hit = {
        let send = send(ws, &reqs, kill, &mut acked, &mut synced);
        let parked = parked(ws, kill);
        tokio::select! {
            () = send => None,
            name = parked => Some(name),
        }
    };
    ws.w.kill();
    let unwritten = synced.is_some_and(|i: usize| {
        ws.outbox_db()
            .query_row(
                "SELECT d.state = 'sent' FROM deliveries d JOIN mutations m ON m.pos = d.mutation
                 WHERE m.idem_key = ?1",
                [&reqs[i].key],
                |r| r.get(0),
            )
            .expect("delivery")
    });
    ws.w.serve(&[]);
    let mut landed = Vec::new();
    for (i, q) in reqs.iter().enumerate() {
        let (s, v) = ws.answer(q).await;
        let end = v["state"]
            .as_str()
            .or(v["error"].as_str())
            .unwrap_or_default();
        *ends.entry(end.to_owned()).or_default() += 1;
        if s == 409 && v["error"] == "stale_revision" && !acked.contains(&i) {
            // A provider change came in before the first send: never accepted.
            continue;
        }
        assert_eq!(s, 200, "round {r}: {} ended {v}", q.key);
        let state = v["state"].as_str().unwrap_or_default();
        assert!(
            synced != Some(i) || state == "synced",
            "round {r}: {} was synced and ended {v}",
            q.key
        );
        assert!(
            state == "synced" || state == "conflict",
            "round {r}: {} ended {v}",
            q.key
        );
        let entity: EntityId = v["entity"].as_str().expect("entity").parse().expect("id");
        if q.uid.is_some() {
            made.push((entity, q.target, q.uid.clone()));
        }
        // Each entity has one request a round: a synced one is the last word.
        if state == "synced" {
            let title = q.body["patch"]["title"].as_str().expect("title");
            landed.push((entity, title.to_owned()));
        }
    }
    ws.landed(&landed);
    if unwritten { Some(UNWRITTEN) } else { hit }
}

/// The round's requests: creates in either provider, and updates of known
/// entities, some after a same-field edit at the provider (a conflict).
/// Some writes lose their answer after the provider committed.
async fn load(ws: &Writes, rng: &mut Rng, made: &[Made], r: u64) -> Vec<Request> {
    let placements = ws.placements();
    let mut reqs = Vec::new();
    let mut touched = BTreeSet::new();
    for i in 0..1 + rng.below(4) {
        let key = format!("r{r}-{i}");
        let t = if rng.below(2) == 0 {
            Target::Google
        } else {
            Target::Dav
        };
        let pick = (!made.is_empty() && rng.below(2) == 0)
            .then(|| &made[rng.below(made.len() as u64) as usize]);
        let Some((entity, t, _)) = pick.filter(|m| touched.insert(m.0)) else {
            reqs.push(ws.create(t, &key, &format!("e{r}x{i}")));
            continue;
        };
        let Some(rev) = ws.rev(&entity.to_string()).await.expect("rev") else {
            continue;
        };
        if rng.below(3) == 0 {
            let (at, _) = placements
                .iter()
                .find(|(_, p)| p.entity == *entity)
                .expect("placement");
            ws.edit_remote(*t, &at.1, true, &format!("theirs {key}"));
        }
        reqs.push(ws.update(*t, &key, &entity.to_string(), rev, &format!("ours {key}")));
    }
    let lose = rng.below(3) == 0;
    let plan: Vec<_> = reqs
        .iter()
        .map(|q| (&q.key, q.target, q.uid.is_some()))
        .collect();
    println!("crash_write: round {r} load {plan:?}, answers lost {lose}");
    if lose {
        ws.w.fake.lose_answers(Endpoint::EventsInsert, 1);
        ws.w.fake.lose_answers(Endpoint::EventsPatch, 1);
        ws.dav
            .fail(Req::Method("PUT"), DavFault::TimeoutAfterCommit, 1);
    }
    reqs
}

/// Sends every request once, then waits for their deliveries; returns at
/// once after the `k`-th acknowledgement for [`Kill::Acked`], and after the
/// first request answered `synced`, put in `synced`, for [`Kill::Synced`].
async fn send(
    ws: &Writes,
    reqs: &[Request],
    kill: Kill,
    acked: &mut BTreeSet<usize>,
    synced: &mut Option<usize>,
) {
    for (i, q) in reqs.iter().enumerate() {
        let Ok((s, _)) = ws.post(q, "").await else {
            continue;
        };
        if s == 200 || s == 202 {
            acked.insert(i);
        }
        if matches!(kill, Kill::Acked(k) if acked.len() >= k) {
            return;
        }
    }
    // The node may park or die under these; the answers after the restart count.
    for (i, q) in reqs.iter().enumerate() {
        let answer = ws.post(q, "?wait=all&timeout_ms=30000").await;
        if matches!(kill, Kill::Synced) && matches!(&answer, Ok((200, v)) if v["state"] == "synced")
        {
            *synced = Some(i);
            return;
        }
    }
}

/// Returns once the node parked at the crash point of `kill`; never for
/// the other kills.
async fn parked(ws: &Writes, kill: Kill) -> &'static str {
    let Kill::Point(name, _) = kill else {
        return std::future::pending().await;
    };
    let mark = format!("{CRASH_MARK}{name}");
    loop {
        if ws.w.node().wait_line(&mark, Duration::ZERO).is_some() {
            return name;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Items in `main.db` matching `filter`, tombstoned ones too: one per
/// create unless an ingest ever made a second entity of it.
fn items(ws: &Writes, filter: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM items {filter}");
    ws.w.main_db()
        .query_row(&sql, [], |r| r.get(0))
        .expect("items")
}

/// The answer of a Google insert is lost after the commit and `locate`
/// cannot ask yet; a poll brings the new event in first. It lands on our
/// provisional item (stored under the event id Google derives from the
/// reserved key): no second entity ever exists, and the delivery settles
/// `synced` on that one object (Google stamps `created`, which the create
/// did not carry).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_insert_answer_settles_on_one_object() {
    let ws = Writes::start(&[]).await;
    ws.w.fake.lose_answers(Endpoint::EventsInsert, 1);
    ws.w.fake
        .fail(Endpoint::EventsGet, Fault::backend_error(), u32::MAX);
    let c = ws.create(Target::Google, "lost", "lost");
    let before = items(&ws, "");
    let (s, v) = ws.post(&c, "").await.expect("post");
    assert!(s == 200 || s == 202, "{v}");
    // The provisional item gets a validator from the first page of it.
    within(WAIT, "the event from the poll", async {
        while items(&ws, "WHERE validator != ''") == before {
            tokio::time::sleep(POLL).await;
        }
    })
    .await;
    ws.w.fake.clear_faults();
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let id: EntityId = v["entity"].as_str().expect("entity").parse().expect("id");
    ws.check(&[(id, Target::Google, c.uid.clone())]);
    assert_eq!(items(&ws, ""), before + 1, "an ingest made a second entity");
}

/// A DAV create whose object changes between the `PUT` and its read back:
/// the change comes in on our item, not as a second entity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_changed_before_its_read_back_stays_one_entity() {
    let ws = Writes::start(&[]).await;
    ws.dav.fail(
        Req::Report("calendar-multiget"),
        DavFault::ChangeBeforeMultiget,
        1,
    );
    let c = ws.create(Target::Dav, "touched", "touched");
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let id: EntityId = v["entity"].as_str().expect("entity").parse().expect("id");
    ws.check(&[(id, Target::Dav, c.uid.clone())]);
    assert_eq!(items(&ws, ""), 1, "an ingest made a second entity");
}
