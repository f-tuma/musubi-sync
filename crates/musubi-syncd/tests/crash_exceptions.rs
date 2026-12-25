//! docs/plan/s3b.md, test 3: an update of a Google series changes two of its
//! occurrences and its title, three writes at Google. The node is killed
//! after each of them and after each of its own commits around them. Every
//! time the same end: each occurrence once, each write made once.
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --release --test crash_exceptions`.

mod common;

use std::time::Duration;

use common::within;
use common::writes::{Request, Target, Writes};
use musubi_testkit::google::{Endpoint, Fault};
use musubi_testkit::harness::CRASH_MARK;
use serde_json::{Value, json};

/// Longest wait for the crash point and for a write at Google.
const POINT: Duration = Duration::from_secs(30);

/// Where the node is killed.
#[derive(Clone, Copy)]
enum Kill {
    /// At the n-th pass of this crash point.
    Point(&'static str, u32),
    /// Once Google made the n-th write, before it answers.
    Write(usize),
}

/// The events of the primary calendar with a title of [`killed`].
fn titled(ws: &Writes) -> Vec<(String, Value)> {
    let held = ws.w.fake.snapshot(&ws.w.fake.primary());
    let ours = ["Standup", "Daily", "Demo", "Review"];
    held.into_iter()
        .filter(|(_, e)| ours.iter().any(|t| e["summary"] == *t))
        .collect()
}

/// Kills the node once Google made the `n`-th write of `u`.
async fn kill_after_write(ws: &mut Writes, u: &Request, n: usize) {
    ws.w.fake.hold_next(Endpoint::EventsPatch, 1);
    let (s, v) = ws.post(u, "").await.expect("update");
    assert_eq!(s, 202, "{v}");
    for made in 1..n {
        within(POINT, "a held write", ws.w.fake.holding(1)).await;
        // Lets this one go on and holds the next.
        ws.w.fake.hold_next(Endpoint::EventsPatch, 1);
        within(POINT, "the write", async {
            while titled(ws).len() != 1 + made {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
    within(POINT, "a held write", ws.w.fake.holding(1)).await;
    ws.w.fake.hold_answers();
    ws.w.fake.release_next();
    within(POINT, "the write", ws.w.fake.answering(1)).await;
    ws.w.kill();
    ws.w.fake.release_answers();
}

async fn killed(at: Kill) {
    let mut ws = Writes::start(&[]).await;
    let mut c = ws.create(Target::Google, "create", "Standup");
    c.body["patch"]["recurrenceRules"] = json!(["FREQ=DAILY;COUNT=5"]);
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let series = v["entity"].as_str().expect("entity").to_owned();
    let rev = ws.rev(&series).await.expect("rev").expect("entity");
    let mut u = ws.update(Target::Google, "update", &series, rev, "Daily");
    u.body["patch"]["recurrenceOverrides"] = json!({
        "2026-12-02T10:00:00": { "title": "Demo" },
        "2026-12-04T10:00:00": { "title": "Review" },
    });

    match at {
        Kill::Write(n) => {
            ws.w.serve(&[]);
            kill_after_write(&mut ws, &u, n).await;
        }
        Kill::Point(name, n) => {
            // No sync takes an occurrence over before the delivery does.
            let down = Fault::backend_error();
            ws.w.fake.fail(Endpoint::EventsList, down, u32::MAX);
            ws.w.serve(&[("MUSUBI_CRASH_AT", format!("{name}:{n}"))]);
            let (s, v) = ws.post(&u, "").await.expect("update");
            assert_eq!(s, 202, "{v}");
            let mark = format!("{CRASH_MARK}{name}");
            let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
            assert!(seen.is_some(), "no {name}:\n{}", ws.w.node().tail(40));
            ws.w.kill();
            ws.w.fake.clear_faults();
        }
    }

    ws.w.serve(&[]);
    let v = ws.settle(&u).await;
    assert_eq!(v["state"], "synced", "{v}");
    // Everything Google lists of it is in.
    ws.fence(&[Target::Google]).await;

    let path = "/v1/entities?kind=event&from=2026-12-01T00:00:00Z&to=2026-12-06T00:00:00Z";
    let v = ws.get(path).await;
    let all = v["occurrences"].as_array().expect("occurrences").iter();
    let starts: Vec<&str> = (all.map(|o| o["start"].as_str().expect("start"))).collect();
    // The second one of 2 December is the event of the fence.
    let days = [1, 2, 2, 3, 4, 5].map(|d| format!("2026-12-0{d}T10:00:00Z"));
    assert_eq!(starts, days, "{v}");
    for title in ["Demo", "Review"] {
        let n = v.to_string().matches(&format!("\"{title}\"")).count();
        assert_eq!(n, 1, "{title}: {v}");
    }
    let e = ws.get(&format!("/v1/entities/{series}")).await;
    assert_eq!(e["canonical"]["title"], "Daily", "{e}");
    assert!(e["canonical"].get("recurrenceOverrides").is_none(), "{e}");
    let held = titled(&ws);
    let mut titles: Vec<&str> = (held.iter())
        .map(|(_, e)| e["summary"].as_str().expect("summary"))
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Daily", "Demo", "Review"], "{held:#?}");
    for (id, e) in held.iter().filter(|(_, e)| e["summary"] != "Daily") {
        let asked = ws.w.fake.requests().into_iter().filter(|r| {
            let path = r.split('?').next().expect("path");
            path.starts_with("PATCH") && path.ends_with(id.as_str())
        });
        assert_eq!(asked.count(), 1, "{e}");
    }
    let db = ws.w.main_db();
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).expect("count") };
    assert_eq!(count("SELECT count(*) FROM conflicts"), 0, "conflicts");
    let waiting = count("SELECT count(*) FROM pending_exceptions WHERE state = 'written'");
    assert_eq!(waiting, 0, "an occurrence waits for a page");
}

/// Google refuses the write for good. Between the refusal and its outcome in
/// the accept log the node is killed: from its start on the mutation is
/// `failed` and the series without its edit, and the outcome is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_between_a_refusal_and_its_outcome() {
    let mut ws = Writes::start(&[]).await;
    let mut c = ws.create(Target::Google, "create", "Standup");
    c.body["patch"]["recurrenceRules"] = json!(["FREQ=DAILY;COUNT=5"]);
    let v = ws.settle(&c).await;
    assert_eq!(v["state"], "synced", "{v}");
    let series = v["entity"].as_str().expect("entity").to_owned();
    let rev = ws.rev(&series).await.expect("rev").expect("entity");
    let mut u = ws.update(Target::Google, "update", &series, rev, "Daily");
    u.body["patch"]["recurrenceOverrides"] = json!({ "2026-12-02T10:00:00": { "title": "Demo" } });

    let refused = Fault {
        status: 400,
        reason: "invalid",
        message: "Invalid value",
        ..Fault::forbidden()
    };
    ws.w.fake.fail(Endpoint::EventsPatch, refused, u32::MAX);
    ws.w.serve(&[("MUSUBI_CRASH_AT", "refused".into())]);
    let (s, v) = ws.post(&u, "").await.expect("update");
    assert_eq!(s, 202, "{v}");
    let mutation = format!("/v1/mutations/{}", v["mutation"].as_str().expect("id"));
    let mark = format!("{CRASH_MARK}refused");
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(&mark, POINT));
    assert!(seen.is_some(), "no refusal:\n{}", ws.w.node().tail(40));

    let refused = async |ws: &Writes| {
        let v = ws.get(&mutation).await;
        assert_eq!(v["state"], "failed", "{v}");
        assert!(v.to_string().contains("occurrence 2026-12-02"), "{v}");
        let e = ws.get(&format!("/v1/entities/{series}")).await;
        assert_eq!(e["canonical"]["title"], "Standup", "{e}");
        assert!(e["canonical"].get("recurrenceOverrides").is_none(), "{e}");
    };
    let failed = |ws: &Writes| -> i64 {
        let sql = "SELECT count(*) FROM deliveries WHERE state = 'failed'";
        let db = ws.outbox_db();
        db.query_row(sql, [], |r| r.get(0)).expect("count")
    };
    // `main.db` has the refusal, the outbox not its outcome yet.
    assert_eq!(failed(&ws), 0);
    let sql = "SELECT count(*) FROM refused_deliveries";
    let marks = ws.w.main_db().query_row(sql, [], |r| r.get::<_, i64>(0));
    assert_eq!(marks.expect("count"), 1);
    ws.w.kill();
    ws.w.fake.clear_faults();

    ws.w.serve(&[]);
    refused(&ws).await;
    ws.fence(&[Target::Google]).await;
    refused(&ws).await;
    within(POINT, "the outcome in the outbox", async {
        while failed(&ws) != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let held = titled(&ws);
    assert_eq!(held.len(), 1, "{held:#?}");
    assert_eq!(held[0].1["summary"], "Standup", "{held:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_before_the_first_write() {
    killed(Kill::Point("exceptions-written", 1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_first_occurrence() {
    killed(Kill::Write(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_second_occurrence() {
    killed(Kill::Write(2)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_series() {
    killed(Kill::Write(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_writes_are_recorded() {
    killed(Kill::Point("exceptions-written", 2)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_hand_over() {
    killed(Kill::Point("exceptions-handed", 1)).await;
}
