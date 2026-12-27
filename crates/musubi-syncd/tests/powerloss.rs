//! Power loss of the whole node on LazyFS (docs/plan/phase3.md chapter 9,
//! K2; the accept log alone is `musubi-store-sqlite/tests/powerloss.rs`).
//!
//! `musubi-syncd` runs over the fake Google with its data directory on a
//! LazyFS mount and creates events. Each round cuts the power — `kill -9`,
//! then `lazyfs::clear-cache` (every byte without `fsync` is gone) — in one
//! of five moments, and the node starts on the remains (round 0 is always
//! `seen`, the others drawn):
//!
//! - `held`: the create reached Google and was done there, its answer held:
//!   the delivery is `Sent` without an `Outcome`. The restart must resolve
//!   it by `locate` (synced) and never send it again: no insert reaches the
//!   fake after the restart.
//! - `lost`: the create reached Google, which held it and then dropped it
//!   undone. The restart's `locate` finds nothing; one insert follows, so
//!   the event exists once.
//! - `done`: a client was answered `synced` and the `Outcome` waits for the
//!   next sync of the log, so it is gone. What `main.db` committed with the
//!   provider's answer settles the delivery: it is `synced` after the restart,
//!   and Google is asked neither to insert nor for the event.
//! - `acks`: creates back to back, stopped at a named crash point of the
//!   accept log, the outbox or the projection (or after some
//!   acknowledgements). A create without an answer is repeated with its
//!   key after the restart, as a client would. Every acknowledged create is
//!   there after the restart and reaches Google once.
//! - `seen`: an event put on Google is ingested; a client reads it in the
//!   journal, reads the entity and has an update of it acknowledged, and the
//!   power goes right after. What the client saw survives: the entity is
//!   still there under its id, the journal up to the client's cursor is
//!   unchanged, the update reaches Google, and the event has no second
//!   entity.
//!
//! Every mutation ends `synced`, never `uncertain`: an event's id is its
//! reserved key, so `locate` always decides.
//!
//! After every start and once the round settled, `meta.projected` of
//! `main.db` is never above `meta.applied` of `outbox.db` (chapter 9: the
//! replay makes up projections lost with the `synchronous=NORMAL` outbox).
//! No event is ever twice at Google. A round that stalls fails.
//!
//! Run by `scripts/powerloss/run.sh` (`powerloss` is ignored and fails
//! without its environment: a run that did not happen never passes).

#![cfg(feature = "crash-points")]

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use common::whole::{BIN, World, open};
use jiff::SignedDuration;
use musubi_model::journal::{ChangeOp, ChangeTarget, ChangesPage};
use musubi_model::{Change, EntityId};
use musubi_store_sqlite::outbox::Outbox;
use musubi_testkit::google::{self, Seed};
use musubi_testkit::harness::{CRASH_MARK, Daemon, Rng};
use musubi_testkit::lazyfs::Lazy;
use serde_json::{Value, json};

/// Crash points on a create's way, with the largest pass.
const POINTS: &[(&str, u64)] = &[
    ("acceptlog-after-write", 12),
    ("acceptlog-after-sync", 12),
    ("acceptlog-apply-committed", 12),
    ("outbox-apply", 12),
    ("insert-deliveries", 6),
    ("project", 6),
    ("project-committed", 6),
];
/// Most creates of an `acks` round; a crash point not reached by then is
/// counted as unreached.
const MAX_CREATES: u64 = 30;
/// Only notices a stall: everything waited on here takes well under it.
const STALL: Duration = Duration::from_secs(60);

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set: run scripts/powerloss/run.sh"))
}

/// (Re)starts the node, at a crash point `name:k` when given. Returns
/// whether it stopped at the point during the start, before listening.
fn start(w: &mut World, at: Option<&str>) -> bool {
    w.kill();
    let mut cmd = Command::new(BIN);
    cmd.arg("serve").arg("--config").arg(&w.config);
    match at {
        Some(a) => cmd.env("MUSUBI_CRASH_AT", a),
        None => cmd.env_remove("MUSUBI_CRASH_AT"),
    };
    let d = Daemon::spawn(cmd).expect("spawn musubi-syncd");
    let l = tokio::task::block_in_place(|| {
        d.wait_any(&["musubi-syncd: listening on", CRASH_MARK], STALL)
    })
    .unwrap_or_else(|| panic!("the start stopped:\n{}", d.tail(40)));
    w.node = Some(d);
    l.contains(CRASH_MARK)
}

/// `kill -9`, then the power loss.
fn power_off(w: &mut World, lazy: &mut Lazy) {
    w.kill();
    tokio::task::block_in_place(|| lazy.clear_cache());
}

/// The body that creates the event `uid` in `col`.
fn create(col: &str, uid: &str) -> Value {
    json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": {
            "uid": format!("{uid}@musubi.test"), "title": uid,
            "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
        },
    })
}

/// A create of the event `uid` in `col`; the position once acknowledged
/// (`202`). `None` when the node stopped at the crash point marked `crash`
/// first (a crash point in the accept log's writer holds the answer for
/// good) or when the node is gone.
async fn post(w: &World, col: &str, uid: &str, crash: Option<&str>) -> Option<String> {
    let send = w
        .api
        .http
        .post(format!("{}/v1/mutations", w.api.base))
        .bearer_auth(&w.admin)
        .header("Idempotency-Key", uid)
        // Only notices a stall: an acknowledgement takes milliseconds.
        .timeout(STALL)
        .json(&create(col, uid))
        .send();
    let stopped = async {
        match crash {
            Some(m) => w.node().wait_any_async(&[m], STALL).await,
            None => std::future::pending().await,
        }
    };
    let r = tokio::select! {
        r = send => r.ok()?,
        Some(_) = stopped => return None,
    };
    let s = r.status();
    if s != reqwest::StatusCode::ACCEPTED {
        panic!("create {uid}: {s} {}", r.text().await.unwrap_or_default());
    }
    let v: Value = r.json().await.ok()?;
    Some(v["position"].as_str().expect("position").to_owned())
}

/// Polls `check` until it gives a value; panics with the node's log after
/// [`STALL`].
async fn until<T>(w: &World, what: &str, check: impl AsyncFnMut() -> Option<T>) -> T {
    tokio::time::timeout(STALL, common::poll(check))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{what}: nothing within {STALL:?}\n{}",
                w.node.as_ref().map_or(String::new(), |n| n.tail(40))
            )
        })
}

/// The id of the tenant's collection of events, once discovered.
async fn collection(w: &World) -> String {
    until(w, "the collection of events", async || {
        let (_, v) = w
            .api
            .call("GET", "/v1/collections", Some(&w.read), None)
            .await
            .ok()?;
        v["collections"]
            .as_array()?
            .iter()
            .find(|c| c["remote"]["kind"] == "event")
            .map(|c| c["id"].as_str().expect("id").to_owned())
    })
    .await
}

/// Creates the event `uid` in `col` and waits until it is `synced`: its position.
async fn synced(w: &World, col: &str, uid: &str) -> String {
    let r = (w.api.http)
        .post(format!(
            "{}/v1/mutations?wait=all&timeout_ms=30000",
            w.api.base
        ))
        .bearer_auth(&w.admin)
        .header("Idempotency-Key", uid)
        .timeout(STALL)
        .json(&create(col, uid))
        .send()
        .await
        .expect("create");
    let v: Value = r.json().await.expect("json");
    assert_eq!(v["state"], "synced", "{v}\n{}", w.node().tail(30));
    v["position"].as_str().expect("position").to_owned()
}

/// Waits until the one delivery of an acknowledged create left `pending` and
/// `sent`; it must be `synced`. Google refuses nothing here, and `locate`
/// of an event always decides, so `uncertain` fails too.
async fn settled(w: &World, uid: &str, pos: &str) {
    until(w, &format!("mutation {pos} settled"), async || {
        let path = format!("/v1/mutations/{pos}");
        let (s, v) = w.api.call("GET", &path, Some(&w.read), None).await.ok()?;
        assert_eq!(s, 200, "acknowledged mutation {pos} is gone: {v}");
        let state = v["state"].as_str().expect("state");
        if ["pending", "sent"].contains(&state) {
            return None;
        }
        assert_eq!(v["deliveries"].as_array().map(Vec::len), Some(1), "{v}");
        assert_eq!(
            state,
            "synced",
            "acknowledged mutation {pos} ({uid}): {v}\nat Google: {:#?}\n{}",
            w.fake
                .snapshot(&w.fake.primary())
                .values()
                .filter(|e| e["summary"] == uid)
                .collect::<Vec<_>>(),
            w.node().tail(30)
        );
        Some(())
    })
    .await
}

/// Live events of `uid` at Google.
fn on_google(w: &World, uid: &str) -> usize {
    let want = json!(format!("{uid}@musubi.test"));
    w.fake
        .snapshot(&w.fake.primary())
        .values()
        .filter(|e| {
            e["extendedProperties"]["private"]["musubi.uid"] == want && e["status"] != "cancelled"
        })
        .count()
}

/// Event inserts the fake received so far.
fn inserts(w: &World) -> usize {
    w.fake
        .requests()
        .iter()
        .filter(|r| r.starts_with("POST /calendar/v3/calendars/") && !r.contains("/watch"))
        .count()
}

/// The journal after `since`, read to its end through `/v1/changes`.
async fn changes(w: &World, mut since: u64) -> Vec<Change> {
    let mut out = Vec::new();
    loop {
        let (s, v) = w.api.changes(&w.read, since, 1000).await.expect("changes");
        assert_eq!(s, 200, "changes since {since}: {v}");
        let page: ChangesPage = serde_json::from_value(v).expect("changes page");
        since = page.next.0;
        out.extend(page.changes);
        if !page.more {
            return out;
        }
    }
}

async fn entity(w: &World, id: EntityId) -> (u16, Value) {
    let path = format!("/v1/entities/{id}");
    w.api
        .call("GET", &path, Some(&w.read), None)
        .await
        .expect("entity")
}

/// `meta.projected` (main.db) is not above `meta.applied` (outbox.db).
fn check_meta(w: &World, what: &str) -> (u64, u64) {
    let t = w.data().join("tenants").join(&w.tenant);
    // Projected first: `applied` only grows, read after it it bounds it.
    let projected: i64 = open(&t.join("main.db"))
        .query_row("SELECT v FROM meta WHERE k = 'projected'", [], |r| r.get(0))
        .expect("meta.projected");
    let applied = Outbox::read_meta(&t.join("outbox.db"))
        .expect("outbox meta")
        .applied;
    let projected = projected as u64;
    assert!(
        projected <= applied,
        "{what}: meta.projected {projected} above meta.applied {applied}"
    );
    (projected, applied)
}

#[derive(Debug, Clone, Copy)]
enum Mode {
    Held,
    Lost,
    Done,
    /// Creates until a crash point `name:k`, or until this many acks.
    Acks(Option<(&'static str, u64)>, u64),
    Seen,
}

/// What the rounds saw.
#[derive(Default)]
struct Report {
    modes: BTreeMap<&'static str, u64>,
    points: BTreeMap<&'static str, u64>,
    unreached: u64,
    /// `lost` rounds whose create was sent again after the restart.
    resent: u64,
    /// `done` rounds whose outcome was not in the outbox at the power loss.
    unwritten: u64,
    /// Acknowledged creates: uid → position.
    acked: BTreeMap<String, String>,
    /// Creates without an answer before the power loss, acknowledged on
    /// their repeat after the restart.
    unacked: Vec<String>,
}

async fn round(w: &mut World, lazy: &mut Lazy, col: &str, r: u64, mode: Mode, rep: &mut Report) {
    let what = format!("round {r} {mode:?}");
    let uid = format!("pl{r}");
    let mark = inserts(w);
    match mode {
        Mode::Held => {
            w.fake.hold_answers();
            let pos = post(w, col, &uid, None).await.expect("acknowledged");
            until(w, "the held create done at Google", async || {
                (on_google(w, &uid) == 1).then_some(())
            })
            .await;
            let mark = inserts(w);
            power_off(w, lazy);
            w.fake.release_answers();
            start(w, None);
            check_meta(w, &format!("{what} start"));
            settled(w, &uid, &pos).await;
            assert_eq!(
                inserts(w),
                mark,
                "{what}: a Sent without Outcome was sent again"
            );
            assert_eq!(on_google(w, &uid), 1, "{what}");
            rep.acked.insert(uid, pos);
        }
        Mode::Lost => {
            w.fake.hold();
            let pos = post(w, col, &uid, None).await.expect("acknowledged");
            until(w, "the create at Google", async || {
                (inserts(w) > mark).then_some(())
            })
            .await;
            power_off(w, lazy);
            w.fake.drop_held().await;
            assert_eq!(on_google(w, &uid), 0, "{what}: the dropped create was done");
            let mark = inserts(w);
            start(w, None);
            check_meta(w, &format!("{what} start"));
            settled(w, &uid, &pos).await;
            let (n, again) = (on_google(w, &uid), inserts(w) - mark);
            assert_eq!(again, 1, "{what}: sent {again} times after the restart");
            assert_eq!(n, 1, "{what}: synced with {n} events");
            rep.resent += again as u64;
            rep.acked.insert(uid, pos);
        }
        Mode::Done => {
            let pos = synced(w, col, &uid).await;
            w.kill();
            let state: String = open(&w.data().join("tenants").join(&w.tenant).join("outbox.db"))
                .query_row(
                    "SELECT d.state FROM deliveries d JOIN mutations m ON m.pos = d.mutation
                     WHERE m.idem_key = ?1",
                    [&uid],
                    |r| r.get(0),
                )
                .expect("delivery");
            rep.unwritten += u64::from(state == "sent");
            power_off(w, lazy);
            let before = w.fake.requests().len();
            start(w, None);
            check_meta(w, &format!("{what} start"));
            settled(w, &uid, &pos).await;
            assert_eq!(on_google(w, &uid), 1, "{what}");
            let asked: Vec<String> = (w.fake.requests().into_iter().skip(before))
                .filter(|r| r.contains("/events/") && !r.contains("/watch"))
                .collect();
            assert!(state != "sent" || asked.is_empty(), "{what}: {asked:?}");
            rep.acked.insert(uid, pos);
        }
        Mode::Acks(at, n) => {
            let spec = at.map(|(p, k)| format!("{p}:{k}"));
            let node_mark = at.map(|(p, _)| format!("{CRASH_MARK}{p}"));
            let hit = |w: &World| {
                node_mark
                    .as_ref()
                    .is_some_and(|m| w.node().wait_line(m, Duration::ZERO).is_some())
            };
            let mut stopped = start(w, spec.as_deref());
            let mut got = 0;
            for i in 0..MAX_CREATES {
                if stopped || (at.is_none() && got >= n) {
                    break;
                }
                let uid = format!("pl{r}-{i}");
                if let Some(pos) = post(w, col, &uid, node_mark.as_deref()).await {
                    got += 1;
                    rep.acked.insert(uid, pos);
                } else {
                    assert!(hit(w), "{what}: no answer\n{}", w.node().tail(40));
                    rep.unacked.push(uid);
                }
                stopped = hit(w);
            }
            match at {
                Some((p, _)) if stopped => *rep.points.entry(p).or_default() += 1,
                Some(_) => rep.unreached += 1,
                None => {}
            }
            power_off(w, lazy);
            start(w, None);
            check_meta(w, &format!("{what} start"));
            // A client repeats what got no answer, with the same key: the
            // node either has it (its position) or takes it now. Either way
            // it settles in this round, not amid the next one's counting.
            let retry: Vec<String> = rep
                .unacked
                .iter()
                .filter(|u| u.starts_with(&format!("pl{r}-")))
                .cloned()
                .collect();
            for uid in retry {
                let pos = post(w, col, &uid, None)
                    .await
                    .expect("the repeat acknowledged");
                rep.acked.insert(uid, pos);
            }
            for (uid, pos) in rep
                .acked
                .iter()
                .filter(|(u, _)| u.starts_with(&format!("pl{r}-")))
            {
                settled(w, uid, pos).await;
                let n = on_google(w, uid);
                assert_eq!(n, 1, "{what}: {uid} synced with {n} events");
            }
        }
        Mode::Seen => {
            let cal = w.fake.primary();
            let head = changes(w, 0).await.last().map_or(0, |c| c.seq.0);
            let at = google::Config::default().epoch + SignedDuration::from_hours(5 + r as i64);
            let event = w.fake.put_event(
                &cal,
                json!({
                    "summary": uid,
                    "start": {"dateTime": at.to_string(), "timeZone": "UTC"},
                    "end": {"dateTime": (at + SignedDuration::from_mins(30)).to_string(), "timeZone": "UTC"},
                }),
            );
            // The client follows the journal until the ingest shows up.
            let (id, cursor) = until(w, "the ingest of the event", async || {
                let seen = changes(w, head).await;
                for c in &seen {
                    if let (&ChangeTarget::Entity(id), ChangeOp::Created) = (&c.target, &c.op) {
                        let (s, e) = entity(w, id).await;
                        if s == 200 && e["canonical"]["title"] == uid {
                            return Some((id, seen.last().expect("seen").seq.0));
                        }
                    }
                }
                None
            })
            .await;
            let (s, e) = entity(w, id).await;
            assert_eq!(s, 200, "{what}: {e}");
            let edited = format!("{uid} edited");
            let r = w
                .api
                .http
                .post(format!("{}/v1/mutations", w.api.base))
                .bearer_auth(&w.admin)
                .header("Idempotency-Key", &uid)
                .timeout(STALL)
                .json(&json!({
                    "op": "update", "kind": "event", "entity": id.to_string(),
                    "base_rev": e["rev"], "patch": {"title": edited},
                }))
                .send()
                .await
                .expect("update");
            assert_eq!(r.status(), reqwest::StatusCode::ACCEPTED, "{what}: update");
            let v: Value = r.json().await.expect("update answer");
            let pos = v["position"].as_str().expect("position").to_owned();
            let read: Vec<Change> = changes(w, 0)
                .await
                .into_iter()
                .filter(|c| c.seq.0 <= cursor)
                .collect();
            power_off(w, lazy);
            start(w, None);
            check_meta(w, &format!("{what} start"));
            let (s, e) = entity(w, id).await;
            assert_eq!(
                s, 200,
                "{what}: entity {id}, read before the power loss: {e}"
            );
            settled(w, &uid, &pos).await;
            let at_google = w.fake.snapshot(&cal).remove(&event).expect("the event");
            assert_eq!(at_google["summary"], edited.as_str(), "{what}: {at_google}");
            let journal: Vec<Change> = changes(w, 0)
                .await
                .into_iter()
                .filter(|c| c.seq.0 <= cursor)
                .collect();
            assert_eq!(
                journal, read,
                "{what}: the journal up to cursor {cursor} changed"
            );
            // Ingest caught up with Google: a lost item would be back by now.
            w.converge(STALL, |_| true).await;
            let held: Vec<[u8; 16]> = w
                .main_db()
                .prepare("SELECT entity FROM items WHERE key = ?1 AND tombstone = 0")
                .expect("prepare")
                .query_map([&event], |r| r.get(0))
                .expect("items")
                .collect::<Result<_, _>>()
                .expect("items");
            assert_eq!(held, [id.to_bytes()], "{what}: the event's entities");
            rep.acked.insert(uid, pos);
        }
    }
    check_meta(w, &format!("{what} settled"));
    // No event twice, of any round.
    for uid in rep.acked.keys() {
        assert!(on_google(w, uid) <= 1, "{what}: {uid} twice at Google");
    }
    let name = match mode {
        Mode::Held => "held",
        Mode::Lost => "lost",
        Mode::Done => "done",
        Mode::Acks(..) => "acks",
        Mode::Seen => "seen",
    };
    *rep.modes.entry(name).or_default() += 1;
    println!(
        "round {r} {mode:?}: ok, {} acknowledged so far",
        rep.acked.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs LazyFS: scripts/powerloss/run.sh"]
async fn powerloss() {
    let bin = PathBuf::from(env("MUSUBI_LAZYFS"));
    let work = PathBuf::from(env("MUSUBI_PL_WORK"));
    let rounds: u64 = env("MUSUBI_PL_ROUNDS").parse().expect("rounds");
    assert!(rounds > 0);
    assert!(
        std::fs::read_dir(&work).expect("work").next().is_none(),
        "{} is not empty",
        work.display()
    );
    let seed = std::env::var("MUSUBI_PL_SEED")
        .map(|s| s.parse().expect("seed"))
        .unwrap_or(jiff::Timestamp::now().as_nanosecond() as u64);
    println!("powerloss-syncd: seed {seed}");
    let mut rng = Rng::new(seed);

    let mut lazy = Lazy::new(bin, work);
    std::fs::create_dir(lazy.root().join("node")).expect("node dir");
    tokio::task::block_in_place(|| lazy.mount(""));
    let dir = tempfile::tempdir().expect("tempdir");
    std::os::unix::fs::symlink(lazy.mnt().join("node"), dir.path().join("data")).expect("link");
    let fake = google::Config {
        seed: Seed {
            seed,
            calendars: 0,
            events: 0,
        },
        ..google::Config::default()
    };
    let mut w = World::start_in(dir, fake, &[]).await;
    let col = collection(&w).await;

    let mut rep = Report::default();
    for r in 0..rounds {
        // Round 0 is `seen`: no run passes without checking what a client saw.
        let mode = match rng.below(14) {
            _ if r == 0 => Mode::Seen,
            0..3 => Mode::Held,
            3..6 => Mode::Lost,
            6 => Mode::Acks(None, 1 + rng.below(12)),
            7..10 => {
                let (p, k) = POINTS[rng.below(POINTS.len() as u64) as usize];
                Mode::Acks(Some((p, 1 + rng.below(k))), 0)
            }
            10..12 => Mode::Done,
            _ => Mode::Seen,
        };
        round(&mut w, &mut lazy, &col, r, mode, &mut rep).await;
    }
    w.kill();
    drop(w);
    drop(lazy);
    println!("powerloss-syncd: modes {:?}", rep.modes);
    println!(
        "powerloss-syncd: points {:?}, unreached {}",
        rep.points, rep.unreached
    );
    assert!(
        rep.points.values().sum::<u64>() > 0,
        "powerloss-syncd: no round reached its crash point"
    );
    assert_eq!(
        rep.unwritten > 0,
        rep.modes.contains_key("done"),
        "powerloss-syncd: every outcome of a `done` round was in the outbox"
    );
    println!(
        "powerloss-syncd: ok rounds={rounds} acked={} unacked={} lost-resent={} unwritten={}",
        rep.acked.len(),
        rep.unacked.len(),
        rep.resent,
        rep.unwritten
    );
}
