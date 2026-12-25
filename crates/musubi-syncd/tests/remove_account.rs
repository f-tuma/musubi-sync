//! `DELETE /v1/accounts/{id}` on the whole binary, with a Google and a DAV
//! account in one tenant (`common::writes`). One of them is removed while a
//! write to it fails at its provider, and the node is killed at each step
//! of the removal: once the account is `removing`, before and after the
//! purge of each collection, before its tokens are cleared and between
//! that and the checkpoint that takes them out of the WAL. The restarted
//! node finishes the removal at once; then the write ended `failed` with
//! reason `account_removed` and never reaches the provider, nothing of the
//! account is left in `control.db` (push channels are the engine's
//! `removal_*` cases) and its sealed tokens are in neither `control.db`
//! nor its WAL, the other account and its items are as they were, and connecting the
//! same account again reads it anew with one entity per object.
//!
//! Run: `cargo test -p musubi-syncd --features crash-points --test remove_account`.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use common::writes::{Target, WAIT, Writes, collections};
use musubi_model::{AccountId, EntityId};
use musubi_testkit::dav::{Fault as DavFault, Req};
use musubi_testkit::google::{Endpoint, Fault};
use musubi_testkit::harness::CRASH_MARK;
use serde_json::{Value, json};

/// Where the node is killed during a removal; `None` lets it run through.
const KILLS: [Option<&str>; 7] = [
    None,
    Some("removing-committed:1"),
    Some("purge:1"),
    Some("purge-committed:1"),
    Some("purge:2"),
    Some("account-delete:1"),
    // Tokens cleared, the WAL not yet checkpointed.
    Some("account-tokens-cleared:1"),
];

/// How soon a restarted node finishes a removal: well before the job left
/// by the killed one would be due again (`lease_for`, 60 s).
const RESUMED: Duration = Duration::from_secs(20);

/// The line the node logs once an account is gone.
const REMOVED: &str = "account removed";

/// The line the node logs when a removal stops before its end.
const STOPPED: &str = "account removal stopped";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_the_google_account_survives_a_kill_at_each_step() {
    rounds(Target::Google).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_the_dav_account_survives_a_kill_at_each_step() {
    rounds(Target::Dav).await;
}

/// A reader of `control.db` in the way of the checkpoint stops the removal
/// with the sealed tokens still in the WAL: the account stays `removing`
/// until a later run checkpoints, and only then is it gone, with its tokens
/// in neither file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_in_the_way_keeps_the_account_until_its_tokens_are_gone() {
    let mut ws = Writes::start(&[]).await;
    let account = account_of(&ws, Target::Google).await;
    let sealed = sealed(&ws, &account);
    ws.w.serve(&[]);
    let reader = ws.w.control_db();
    reader.execute_batch("BEGIN").expect("begin");
    let n: i64 = reader
        .query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))
        .expect("read");
    assert!(n > 0);
    let path = format!("/v1/accounts/{account}");
    let (s, v) = (ws.w.api.call("DELETE", &path, Some(&ws.w.admin), None))
        .await
        .expect("delete");
    assert_eq!((s, &v["state"]), (202, &json!("removing")), "{v}");
    let stopped = ws.w.node().wait_any_async(&[STOPPED], WAIT).await;
    assert!(stopped.is_some(), "no {STOPPED}:\n{}", ws.w.node().tail(40));
    let v = ws.get(&path).await;
    assert_eq!(v["state"], "removing", "{v}");
    assert!(
        !ws.w.node().tail(200).contains(REMOVED),
        "removed with the reader in the way"
    );
    reader.execute_batch("COMMIT").expect("commit");
    drop(reader);
    // The account's job runs the removal again when its lease ends (60 s).
    removed(&ws, Duration::from_secs(90)).await;
    let (s, v) = (ws.w.api.call("GET", &path, Some(&ws.w.read), None))
        .await
        .expect("account");
    assert_eq!(s, 404, "{v}");
    no_sealed(&ws, &sealed);
    let left = control_rows(&ws, &account);
    assert!(
        left.values().all(|n| *n == 0),
        "left in control.db: {left:?}"
    );
    connect(&mut ws, Target::Google).await;
}

async fn rounds(t: Target) {
    let mut ws = Writes::start(&[]).await;
    for (i, kill) in KILLS.into_iter().enumerate() {
        println!("remove_account: {t:?} round {i}, kill at {kill:?}");
        round(&mut ws, t, i, kill).await;
    }
}

/// Removes the account at `t` with a write to it outstanding, killing the
/// node at `kill`, checks what is left, and connects the account again.
async fn round(ws: &mut Writes, t: Target, i: usize, kill: Option<&str>) {
    let other = t.other();
    let twins = ws.twins(&format!("kept{i}")).await;
    let gone = twins.iter().find(|m| m.target == t).expect("twin").id;
    let kept: BTreeMap<_, _> = (ws.placements().into_iter())
        .filter(|((at, _), _)| *at == other)
        .map(|(at, p)| (at, p.entity))
        .collect();
    let account = account_of(ws, t).await;
    let rows = control_rows(ws, &account);
    assert_eq!(rows["accounts"], 1, "{rows:?}");
    let sealed = sealed(ws, &account);

    // A write the provider refuses for now: its delivery waits for a retry.
    refuse_writes(ws, t);
    let lost = ws.create(t, &format!("lost{i}"), &format!("lost{i}"));
    let (s, v) = ws.post(&lost, "").await.expect("post");
    assert!(s == 200 || s == 202, "{v}");

    let env: Vec<_> = kill
        .map(|k| ("MUSUBI_CRASH_AT", k.to_owned()))
        .into_iter()
        .collect();
    ws.w.serve(&env);
    let path = format!("/v1/accounts/{account}");
    let delete = ws.w.api.call("DELETE", &path, Some(&ws.w.admin), None);
    match kill {
        None => {
            let (s, v) = delete.await.expect("delete");
            assert_eq!((s, &v["state"]), (202, &json!("removing")), "{v}");
            removed(ws, WAIT).await;
        }
        Some(point) => {
            let name = point.split(':').next().expect("name");
            let mark = [format!("{CRASH_MARK}{name}")];
            let marks = [mark[0].as_str()];
            let parked = ws.w.node().wait_any_async(&marks, WAIT);
            let answer = async {
                let r = delete.await;
                // Answered before the point, or cut off by it.
                if let Ok((s, v)) = &r {
                    assert_eq!((*s, &v["state"]), (202, &json!("removing")), "{v}");
                }
                std::future::pending::<()>().await
            };
            tokio::select! {
                hit = parked => assert!(hit.is_some(), "no kill at {point}:\n{}", ws.w.node().tail(40)),
                () = answer => unreachable!(),
            }
            ws.w.kill();
            ws.w.serve(&[]);
            removed(ws, RESUMED).await;
        }
    }
    ws.w.fake.clear_faults();
    ws.dav.clear_faults();

    // The account and everything stored for it are gone.
    let (s, v) = (ws.w.api)
        .call(
            "GET",
            &format!("/v1/accounts/{account}"),
            Some(&ws.w.read),
            None,
        )
        .await
        .expect("account");
    assert_eq!(s, 404, "{v}");
    no_sealed(ws, &sealed);
    let left = control_rows(ws, &account);
    assert!(
        left.values().all(|n| *n == 0),
        "left in control.db: {left:?}"
    );
    let v = ws.settle(&lost).await;
    assert_eq!(
        (&v["state"], &v["deliveries"][0]["reason"]),
        (&json!("failed"), &json!("account_removed")),
        "{v}"
    );
    let e = ws.entity(gone).await;
    assert_eq!(
        e["tombstone"], true,
        "an entity of the removed account is left: {e}"
    );

    // The other account is untouched.
    let now: BTreeMap<_, _> = (ws.placements().into_iter())
        .filter(|((at, _), _)| *at == other)
        .map(|(at, p)| (at, p.entity))
        .collect();
    assert_eq!(now, kept, "the other account's items changed");
    let id = account_of(ws, other).await;
    let v = ws.get(&format!("/v1/accounts/{id}")).await;
    assert_eq!(v["state"], "active", "{v}");

    // Connected again, the account reads its provider anew: one entity per
    // object, none of before, and the write that failed never went out.
    connect(ws, t).await;
    ws.fence(&[t]).await;
    let objects: BTreeSet<_> = ws
        .objects()
        .into_keys()
        .filter(|(at, _)| *at == t)
        .collect();
    let placed = ws.placements();
    let mine: BTreeMap<_, _> = placed.iter().filter(|((at, _), _)| *at == t).collect();
    assert_eq!(
        mine.keys().copied().cloned().collect::<BTreeSet<_>>(),
        objects,
        "placements of the connected account"
    );
    assert!(
        mine.values().all(|p| p.entity != gone),
        "an entity of before came back"
    );
    let entities: BTreeSet<EntityId> = mine.values().map(|p| p.entity).collect();
    assert_eq!(entities.len(), mine.len(), "two objects on one entity");
    let uid = lost.uid.as_deref().expect("uid");
    assert!(
        ws.objects().values().all(|o| o.uid != uid),
        "the failed write reached the provider"
    );
}

/// The provider at `t` answers every write `503` until its faults are cleared.
fn refuse_writes(ws: &Writes, t: Target) {
    match t {
        Target::Google => {
            (ws.w.fake).fail(Endpoint::AnyWrite, Fault::backend_error(), u32::MAX);
        }
        Target::Dav => {
            let fault = DavFault::Status {
                status: 503,
                retry_after: None,
            };
            ws.dav.fail(Req::Method("PUT"), fault, u32::MAX);
        }
    }
}

/// The sealed tokens of `account` as `control.db` holds them.
fn sealed(ws: &Writes, account: &str) -> Vec<u8> {
    ws.w.control_db()
        .query_row(
            "SELECT tokens FROM accounts WHERE id = ?1",
            [account.parse::<AccountId>().expect("id").to_bytes()],
            |r| r.get(0),
        )
        .expect("sealed tokens")
}

/// `sealed` is in neither `control.db` nor its WAL, as the node leaves them:
/// no checkpoint of the test's.
fn no_sealed(ws: &Writes, sealed: &[u8]) {
    for f in ["control.db", "control.db-wal"] {
        let bytes = std::fs::read(ws.w.data().join(f)).unwrap_or_default();
        let copies = bytes.windows(sealed.len()).filter(|w| *w == sealed).count();
        assert_eq!(copies, 0, "sealed tokens left in {f}");
    }
}

/// Waits at most `limit` until the running node has removed the account.
async fn removed(ws: &Writes, limit: Duration) {
    let seen = ws.w.node().wait_any_async(&[REMOVED], limit).await;
    assert!(seen.is_some(), "no {REMOVED}:\n{}", ws.w.node().tail(40));
}

/// The id of the account behind the event collection at `t`.
async fn account_of(ws: &Writes, t: Target) -> String {
    let v = ws.get("/v1/collections").await;
    let cols = v["collections"].as_array().expect("collections");
    let c = cols.iter().find(|c| c["id"] == ws.collection(t));
    let c = c.unwrap_or_else(|| panic!("no collection at {t:?}: {v}"));
    c["account"].as_str().expect("account").to_owned()
}

/// Rows of `control.db` that belong to the account, by table.
fn control_rows(ws: &Writes, account: &str) -> BTreeMap<&'static str, i64> {
    let id: AccountId = account.parse().expect("account id");
    let db = ws.w.control_db();
    let mut out = BTreeMap::new();
    for (table, col) in [
        ("accounts", "id"),
        ("jobs", "account"),
        ("channels", "account"),
        ("oauth_states", "account"),
    ] {
        let sql = format!("SELECT count(*) FROM {table} WHERE {col} = ?1");
        let n: i64 = db
            .query_row(&sql, [id.to_bytes()], |r| r.get(0))
            .expect("count");
        out.insert(table, n);
    }
    out
}

/// Connects the account at `t` again and waits for its collections.
async fn connect(ws: &mut Writes, t: Target) {
    match t {
        Target::Google => {
            ws.w.api.connect(&ws.w.admin).await;
        }
        Target::Dav => {
            let body = json!({
                "profile": "generic", "server_url": ws.dav.server_url(),
                "username": "alice", "password": "secret",
            });
            let (s, v): (u16, Value) = (ws.w.api)
                .call("POST", "/v1/accounts/dav", Some(&ws.w.admin), Some(body))
                .await
                .expect("connect dav");
            assert_eq!(s, 200, "{v}");
        }
    }
    let [google, dav] = collections(&ws.w, "event", &ws.cal).await;
    ws.google_col = google;
    ws.dav_col = dav;
}
