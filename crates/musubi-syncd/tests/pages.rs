//! The pages of `main.db` that each kind of commit rewrites, by the table or
//! index they belong to. Every one of them goes to the disk twice, into the WAL
//! and at a checkpoint, however little of it changed.
//!
//! The tenant is so small that a table or an index is one page.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::until;
use common::whole::{World, open};
use jiff::Timestamp;
use musubi_model::CollectionId;
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Kind};
use musubi_testkit::google;
use rusqlite::Connection;
use serde_json::{Value, json};

/// The page numbers of each commit in the WAL file `wal`.
fn commits(wal: &Path) -> Vec<Vec<u32>> {
    const HEADER: usize = 32;
    const FRAME: usize = 24;
    let b = std::fs::read(wal).expect("wal");
    if b.is_empty() {
        return Vec::new();
    }
    let at = |i: usize| u32::from_be_bytes(b[i..i + 4].try_into().expect("four bytes"));
    let page = at(8) as usize;
    let mut all = Vec::new();
    let mut commit = Vec::new();
    let mut i = HEADER;
    // A frame with other salts is left from before the WAL last started.
    while i + FRAME + page <= b.len() && b[i + 8..i + 16] == b[16..24] {
        commit.push(at(i));
        // The size of the database, set on the last frame of a commit.
        if at(i + 4) != 0 {
            all.push(std::mem::take(&mut commit));
        }
        i += FRAME + page;
    }
    all
}

struct Node {
    w: World,
    _dav: FakeDav,
    db: PathBuf,
    writes: usize,
    /// The entity of the last write.
    last: String,
    /// The Google calendar, which tells the node of its writes too.
    google: String,
}

impl Node {
    /// A node with a Google calendar and a DAV one that it does not poll.
    /// Returns the latter too.
    async fn start() -> (Self, String) {
        let dav = FakeDav::start(DavConfig::default()).await.expect("dav");
        let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
        let mut w = World::start(google::Config::default(), &[]).await;
        let mut c: Value =
            serde_json::from_slice(&std::fs::read(&w.config).expect("config")).expect("json");
        c["dav"] = json!({ "allow_private": true });
        let never = json!({ "min": 86400, "max": 86400 });
        c["sync"] = json!({ "active": never, "normal": never, "sleeping": never });
        std::fs::write(&w.config, c.to_string()).expect("config");
        w.serve(&[]);
        let connect = json!({
            "profile": "generic", "server_url": dav.server_url(),
            "username": "alice", "password": "secret",
        });
        let (s, v) = (w.api)
            .call("POST", "/v1/accounts/dav", Some(&w.admin), Some(connect))
            .await
            .expect("connect dav");
        assert_eq!(s, 200, "{v}");
        let [google, dav_col] = common::writes::collections(&w, "event", &cal).await;
        let db = w.data().join("tenants").join(&w.tenant).join("main.db");
        let n = Self {
            w,
            _dav: dav,
            db,
            writes: 0,
            last: String::new(),
            google,
        };
        (n, dav_col)
    }

    /// Until no job is due or running.
    async fn rest(&self) {
        until("rest", async || {
            let soon = Timestamp::now().as_microsecond() + 60_000_000;
            let jobs: i64 = (self.w.control_db())
                .query_row(
                    "SELECT count(*) FROM jobs WHERE due < ?1 OR lease_until IS NOT NULL",
                    [soon],
                    |r| r.get(0),
                )
                .expect("jobs");
            (jobs == 0).then_some(())
        })
        .await;
    }

    /// When the last sync of the Google calendar that stored something ended.
    fn synced_at(&self) -> Option<i64> {
        (self.w.main_db())
            .query_row(
                "SELECT synced_at FROM collections WHERE id = ?1",
                [self.google.parse::<CollectionId>().expect("id").to_bytes()],
                |r| r.get(0),
            )
            .expect("collection")
    }

    /// Empties the WAL of `main.db`. While the returned connection reads, no
    /// checkpoint moves a frame, so the WAL keeps every commit that follows.
    async fn empty_wal(&self) -> Connection {
        self.rest().await;
        let c = open(&self.db);
        c.busy_timeout(Duration::from_secs(30)).expect("timeout");
        let busy: i64 = c
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .expect("checkpoint");
        assert_eq!(busy, 0, "a reader kept the WAL");
        c.execute_batch("BEGIN; SELECT count(*) FROM meta;")
            .expect("read");
        c
    }

    /// The tables and indexes of the pages of each commit since `reader` came.
    async fn pages(&self, reader: Connection) -> Vec<Vec<String>> {
        self.rest().await;
        let wal = PathBuf::from(format!("{}-wal", self.db.display()));
        let commits = commits(&wal);
        let owners: HashMap<u32, String> = open(&self.db)
            .prepare("SELECT pageno, name FROM dbstat")
            .expect("dbstat")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("pages")
            .collect::<Result<_, _>>()
            .expect("pages");
        drop(reader);
        let owner = |p: &u32| owners.get(p).cloned().unwrap_or_else(|| "free".into());
        let mut out: Vec<Vec<String>> = Vec::new();
        for c in &commits {
            let mut names: Vec<String> = c.iter().map(owner).collect();
            names.sort();
            out.push(names);
        }
        out
    }

    /// Sends a mutation of an entity in `col`, waits for `synced`, at Google
    /// also for its echo, and returns the pages all of it took.
    async fn write(&mut self, col: &str, body: Value) -> Vec<Vec<String>> {
        let reader = self.empty_wal().await;
        let before = self.synced_at();
        self.writes += 1;
        let url = format!(
            "{}/v1/mutations?wait=primary&timeout_ms=30000",
            self.w.api.base
        );
        let r = (self.w.api.http.post(url))
            .bearer_auth(&self.w.admin)
            .header("Idempotency-Key", format!("w{}", self.writes))
            .json(&body)
            .send()
            .await
            .expect("post");
        let v: Value = r.json().await.expect("json");
        assert_eq!(v["state"], "synced", "{v}");
        self.last = v["entity"].as_str().expect("entity").to_owned();
        if col == self.google {
            until("the echo", async || {
                (self.synced_at() != before).then_some(())
            })
            .await;
        }
        self.pages(reader).await
    }

    async fn create(&mut self, col: &str, uid: &str) -> Vec<Vec<String>> {
        let body = json!({
            "op": "create", "kind": "event", "collection": col,
            "patch": {
                "uid": uid, "title": "first",
                "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
            },
        });
        self.write(col, body).await
    }

    /// `op` on the entity of the last write, which is in `col`.
    async fn change(&mut self, col: &str, op: &str, patch: Option<Value>) -> Vec<Vec<String>> {
        let path = format!("/v1/entities/{}", self.last);
        let (s, v) = (self.w.api.call("GET", &path, Some(&self.w.read), None))
            .await
            .expect("get");
        assert_eq!(s, 200, "{v}");
        let mut body =
            json!({ "op": op, "kind": "event", "entity": self.last, "base_rev": v["rev"] });
        if let Some(p) = patch {
            body["patch"] = p;
        }
        self.write(col, body).await
    }

    /// Puts an event into the Google calendar beside the node.
    async fn theirs(&mut self, title: &str, hour: u32) -> Vec<Vec<String>> {
        let reader = self.empty_wal().await;
        let cal = self.w.fake.primary();
        self.w.fake.put_event(
            &cal,
            json!({
                "id": "theirs", "summary": title,
                "start": { "dateTime": format!("2026-12-01T{hour}:00:00Z") },
                "end": { "dateTime": format!("2026-12-01T{hour}:30:00Z") },
            }),
        );
        let want = self.w.expected();
        until("the change", async || {
            let have = self.w.items();
            (want.iter().all(|(k, v)| have.get(k) == Some(v))).then_some(())
        })
        .await;
        self.pages(reader).await
    }
}

/// Compares the pages of the commits `got` with the names in `want`.
fn check(what: &str, got: &[Vec<String>], want: &[&str]) {
    let got: Vec<String> = got.iter().map(|c| c.join(" ")).collect();
    println!("{what}: {got:#?}");
    let mut want: Vec<Vec<&str>> = want.iter().map(|c| c.split(' ').collect()).collect();
    want.iter_mut().for_each(|c| c.sort_unstable());
    let want: Vec<String> = want.iter().map(|c| c.join(" ")).collect();
    assert_eq!(got, want, "{what}");
}

/// The journal, with the row that holds its head.
const JOURNAL: &str = "changes sqlite_sequence";
/// The table of the occurrences and its indexes.
const OCCURRENCES: &str = "occurrences occurrences_entity occurrences_kind_time occurrences_time";
/// A new body from the provider and the reference to it.
const BODY: &str = "raw sqlite_autoindex_raw_1 items items_raw";

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_rewrites_only_pages_of_what_changed() {
    let (mut n, dav) = Node::start().await;
    let google = n.google.clone();
    // The first rows of every table and of each collection.
    n.create(&dav, "seed-dav@musubi.test").await;
    n.create(&google, "seed-google@musubi.test").await;
    n.theirs("theirs", 10).await;

    // A mutation is two commits: its projection, with the position in the
    // accept log in `meta`, and the provider's answer with its mark.
    let answer = format!("{JOURNAL} {BODY} items_check placements settled_deliveries");
    let title = || Some(json!({ "title": "renamed" }));
    let p = n.create(&dav, "dav@musubi.test").await;
    let created = format!(
        "{JOURNAL} {OCCURRENCES} {BODY} meta entities entities_kind items_entity items_uid \
         placements placements_entity sqlite_autoindex_entities_1 sqlite_autoindex_items_1 \
         sqlite_autoindex_items_2 sqlite_autoindex_placements_1 sqlite_autoindex_placements_2"
    );
    check("create", &p, &[&created, &answer]);
    let p = n.change(&dav, "update", title()).await;
    let renamed = format!("{JOURNAL} meta entities items placements");
    check("title", &p, &[&renamed, &answer]);
    let start = Some(json!({ "start": "2026-12-02T12:00:00" }));
    let p = n.change(&dav, "update", start).await;
    let moved = format!("{renamed} {OCCURRENCES}");
    check("time", &p, &[&moved, &answer]);
    let p = n.change(&dav, "delete", None).await;
    let deleted = format!("{JOURNAL} {OCCURRENCES} meta entities entities_kind placements");
    let gone = format!("{JOURNAL} items items_check placements settled_deliveries");
    check("delete", &p, &[&deleted, &gone]);

    // The echo of our own write brings only a cursor and what is known of the
    // item's versions.
    n.create(&google, "google@musubi.test").await;
    let p = n.change(&google, "update", title()).await;
    let echo = "collections items items_check";
    check("title and its echo", &p, &[&renamed, &answer, echo]);

    // A change at the provider is one commit, the state of the sync included.
    let p = n.theirs("renamed", 10).await;
    let renamed = format!("{JOURNAL} {BODY} collections entities");
    check("title at the provider", &p, &[&renamed]);
    let p = n.theirs("renamed", 12).await;
    let moved = format!("{renamed} {OCCURRENCES}");
    check("time at the provider", &p, &[&moved]);
}
