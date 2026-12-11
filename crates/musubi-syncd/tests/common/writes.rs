//! The whole binary with a Google account and a DAV account side by side,
//! for the write crash tests (docs/plan/phase3.md K10): mutations through
//! the API, edits at the fakes, and the provider check "every acknowledged
//! mutation has exactly one object at its provider, no object without a
//! placement".

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use musubi_model::EntityId;
use musubi_testkit::dav::{Config as DavConfig, FakeDav, Kind};
use musubi_testkit::google;
use serde_json::{Value, json};

use super::whole::{World, open};

/// Where a mutation goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Google,
    Dav,
}

/// An object at a provider: its UID and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub uid: String,
    pub title: String,
    /// Google `location`, DAV `LOCATION`.
    pub location: Option<String>,
}

/// A live placement in `main.db`.
#[derive(Debug, Clone)]
pub struct Placed {
    pub entity: EntityId,
    pub provisional: bool,
}

/// A mutation request, retried with the same key and body until it has an
/// answer.
#[derive(Debug, Clone)]
pub struct Request {
    pub key: String,
    pub body: Value,
    pub target: Target,
    /// The UID a create gives its event.
    pub uid: Option<String>,
}

pub struct Writes {
    pub w: World,
    pub dav: FakeDav,
    /// The DAV calendar's path.
    pub cal: String,
    /// API ids of the event collections.
    pub google_col: String,
    pub dav_col: String,
    /// Objects per provider before any create of the test.
    base: BTreeMap<Target, usize>,
}

impl Writes {
    /// The node with both accounts connected and their event collections
    /// discovered; `env` for every (re)start until [`World::serve`] is
    /// called again.
    pub async fn start(env: &[(&str, String)]) -> Self {
        let dav = FakeDav::start(DavConfig::default())
            .await
            .expect("fake dav");
        let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
        let mut w = World::start(google::Config::default(), env).await;
        let mut c: Value =
            serde_json::from_slice(&std::fs::read(&w.config).expect("config")).expect("json");
        c["dav"] = json!({ "allow_private": true });
        // DAV has no push: the polls bring the echoes in.
        let fast = json!({ "min": 0.3, "max": 1 });
        c["sync"] = json!({ "active": fast, "normal": fast, "sleeping": fast });
        std::fs::write(&w.config, c.to_string()).expect("config");
        w.serve(env);
        let connect = json!({
            "profile": "generic", "server_url": dav.server_url(),
            "username": "alice", "password": "secret",
        });
        let (s, v) = w
            .api
            .call("POST", "/v1/accounts/dav", Some(&w.admin), Some(connect))
            .await
            .expect("connect dav");
        assert_eq!(s, 200, "{v}");
        let (google_col, dav_col) = collections(&w, &cal).await;
        let mut ws = Self {
            w,
            dav,
            cal,
            google_col,
            dav_col,
            base: BTreeMap::new(),
        };
        ws.base = ws.per_target();
        ws
    }

    pub fn collection(&self, t: Target) -> &str {
        match t {
            Target::Google => &self.google_col,
            Target::Dav => &self.dav_col,
        }
    }

    /// A create of an event titled and identified by `name` in `t`.
    pub fn create(&self, t: Target, key: &str, name: &str) -> Request {
        let uid = format!("{name}@musubi.test");
        Request {
            key: key.to_owned(),
            body: json!({
                "op": "create", "kind": "event", "collection": self.collection(t),
                "patch": {
                    "uid": uid, "title": name,
                    "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
                },
            }),
            target: t,
            uid: Some(uid),
        }
    }

    /// `POST /v1/mutations{query}` of `r`; `Err` when the node does not answer.
    pub async fn post(&self, r: &Request, query: &str) -> reqwest::Result<(u16, Value)> {
        let resp = self
            .w
            .api
            .http
            .post(format!("{}/v1/mutations{query}", self.w.api.base))
            .bearer_auth(&self.w.admin)
            .header("Idempotency-Key", &r.key)
            .json(&r.body)
            .send()
            .await?;
        let s = resp.status().as_u16();
        Ok((s, resp.json().await.unwrap_or(Value::Null)))
    }

    /// Retries `r` until its deliveries ended: the final answer (`200`), or
    /// a refusal (`4xx`). A `202` (deliveries still running after the
    /// server's wait) and a `503` (replay running) are asked again.
    pub async fn answer(&self, r: &Request) -> (u16, Value) {
        for _ in 0..10 {
            let (s, v) = self
                .post(r, "?wait=all&timeout_ms=30000")
                .await
                .expect("retry");
            if s != 202 && s != 503 {
                return (s, v);
            }
        }
        panic!("{} did not settle in 10 waits", r.key);
    }

    /// [`Writes::answer`] that must be `200`.
    pub async fn settle(&self, r: &Request) -> Value {
        let (s, v) = self.answer(r).await;
        assert_eq!(s, 200, "{} did not settle: {v}", r.key);
        v
    }

    /// The edit of an existing event in `t`: `title` to `title`.
    pub fn update(&self, t: Target, key: &str, entity: &str, rev: u64, title: &str) -> Request {
        Request {
            key: key.to_owned(),
            body: json!({ "op": "update", "kind": "event", "entity": entity, "base_rev": rev,
                          "patch": { "title": title } }),
            target: t,
            uid: None,
        }
    }

    /// The entity's revision as its writer sees it.
    pub async fn rev(&self, entity: &str) -> reqwest::Result<Option<u64>> {
        let (s, v) = self
            .w
            .api
            .call(
                "GET",
                &format!("/v1/entities/{entity}"),
                Some(&self.w.read),
                None,
            )
            .await?;
        Ok((s == 200).then(|| v["rev"].as_u64()).flatten())
    }

    /// The live events at the providers, by remote key (Google event id, DAV
    /// object name).
    pub fn objects(&self) -> BTreeMap<(Target, String), Object> {
        let mut out = BTreeMap::new();
        for (id, e) in self.w.fake.snapshot(&self.w.fake.primary()) {
            if e["status"] == "cancelled" {
                continue;
            }
            let s = |k: &str| e[k].as_str().map(str::to_owned);
            let o = Object {
                // A create keeps its `uid` beside Google's `iCalUID` (K11 8.1).
                uid: (e["extendedProperties"]["private"]["musubi.uid"].as_str())
                    .or(e["iCalUID"].as_str())
                    .expect("musubi.uid or iCalUID")
                    .to_owned(),
                title: s("summary").unwrap_or_default(),
                location: s("location"),
            };
            out.insert((Target::Google, id), o);
        }
        for (name, body) in self.dav.bodies(&self.cal) {
            let prop = |p: &str| {
                body.lines()
                    .find_map(|l| l.strip_prefix(p)?.strip_prefix(':'))
                    .map(str::to_owned)
            };
            let o = Object {
                uid: prop("UID").expect("UID"),
                title: prop("SUMMARY").unwrap_or_default(),
                location: prop("LOCATION"),
            };
            out.insert((Target::Dav, name), o);
        }
        out
    }

    /// The live placements of the event collections in `main.db`, by the
    /// remote key of their item.
    pub fn placements(&self) -> BTreeMap<(Target, String), Placed> {
        let db = self.w.main_db();
        let mut q = db
            .prepare(
                "SELECT c.remote, i.key, i.provisional, p.entity FROM placements p
                 JOIN items i ON i.id = p.item JOIN collections c ON c.id = p.collection
                 WHERE p.tombstone = 0 AND i.tombstone = 0",
            )
            .expect("prepare");
        let rows = q
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, [u8; 16]>(3)?,
                ))
            })
            .expect("placements");
        let primary = self.w.fake.primary();
        let mut out = BTreeMap::new();
        for row in rows {
            let (remote, key, provisional, entity) = row.expect("placement");
            let at = if remote == primary {
                (Target::Google, key)
            } else if remote.ends_with(&self.cal) {
                let name = key.rsplit('/').next().expect("name").to_owned();
                (Target::Dav, name)
            } else {
                continue;
            };
            let p = Placed {
                entity: EntityId::from_bytes(entity),
                provisional: provisional != 0,
            };
            assert!(
                out.insert(at.clone(), p).is_none(),
                "two placements on {at:?}"
            );
        }
        out
    }

    fn per_target(&self) -> BTreeMap<Target, usize> {
        let mut n = BTreeMap::from([(Target::Google, 0), (Target::Dav, 0)]);
        for (t, _) in self.objects().keys() {
            *n.get_mut(t).expect("target") += 1;
        }
        n
    }

    /// The provider check once every delivery ended: no UID twice at a
    /// provider, every object behind a live placement and every live
    /// placement on an object, every entity of `entities` (every create of
    /// the test) on exactly one object (with `uid` for a create). By the
    /// fakes' records, nothing was ever created beyond those: each provider
    /// has as many objects as creates went to it, never deleted one (the
    /// test deletes nothing), and DAV got `PUT`s for those objects only.
    pub fn check(&self, entities: &[(EntityId, Target, Option<String>)]) {
        let objects = self.objects();
        let mut want = self.base.clone();
        for (_, t, _) in entities {
            *want.get_mut(t).expect("target") += 1;
        }
        assert_eq!(self.per_target(), want, "objects per provider");
        let google = self.w.fake.snapshot(&self.w.fake.primary());
        assert_eq!(
            google.len(),
            want[&Target::Google],
            "a Google event was deleted"
        );
        let deletes = self.w.fake.requests();
        let deletes: Vec<_> = deletes.iter().filter(|r| r.starts_with("DELETE")).collect();
        assert!(deletes.is_empty(), "Google deletes {deletes:?}");
        assert_eq!(self.dav.count("DELETE"), 0, "DAV deletes");
        for r in self.dav.requests().iter().filter(|r| r.method == "PUT") {
            let name = r.path.rsplit('/').next().expect("name");
            assert!(
                objects.contains_key(&(Target::Dav, name.to_owned())),
                "DAV PUT {} has no object",
                r.path
            );
        }
        let placements = self.placements();
        let mut uids = BTreeMap::new();
        for ((t, key), o) in &objects {
            if let Some(other) = uids.insert((*t, o.uid.clone()), key) {
                panic!("{t:?}: UID {} on {other} and {key}", o.uid);
            }
            assert!(
                placements.contains_key(&(*t, key.clone())),
                "{t:?} object {key} ({o:?}) has no placement"
            );
        }
        for (at, p) in &placements {
            assert!(
                objects.contains_key(at),
                "placement of {} on {at:?} (provisional {}) has no object",
                p.entity,
                p.provisional
            );
        }
        for (entity, t, uid) in entities {
            let on: Vec<_> = placements
                .iter()
                .filter(|(_, p)| p.entity == *entity)
                .map(|(at, _)| at)
                .collect();
            assert_eq!(on.len(), 1, "{entity} on {on:?}");
            assert_eq!(on[0].0, *t, "{entity} on {on:?}");
            if let Some(uid) = uid {
                assert_eq!(&objects[on[0]].uid, uid, "{entity} on {on:?}");
            }
        }
    }

    /// Each `(entity, title)` is what the provider has: the content of an
    /// acknowledged create or update that ended `synced` landed, unless a
    /// merge kept the provider's title and recorded ours in `conflicts`.
    pub fn landed(&self, titles: &[(EntityId, String)]) {
        let objects = self.objects();
        let placements = self.placements();
        let db = self.w.main_db();
        let lost =
            "SELECT count(*) FROM conflicts WHERE entity = ?1 AND field = 'title' AND ours = ?2";
        for (entity, title) in titles {
            let ours = json!(title).to_string();
            let n: i64 = db
                .query_row(lost, rusqlite::params![entity.to_bytes(), ours], |r| {
                    r.get(0)
                })
                .expect("conflicts");
            if n > 0 {
                continue;
            }
            let at = placements
                .iter()
                .find(|(_, p)| p.entity == *entity)
                .map(|(at, _)| at)
                .unwrap_or_else(|| panic!("{entity} has no placement"));
            assert_eq!(&objects[at].title, title, "{entity} on {at:?}");
        }
    }

    /// Someone else edits the event at `key` in `t` at the provider: its
    /// title (`same_field`) or its location becomes `value`.
    pub fn edit_remote(&self, t: Target, key: &str, same_field: bool, value: &str) {
        match t {
            Target::Google => {
                let cal = self.w.fake.primary();
                let mut e = self.w.fake.snapshot(&cal).remove(key).expect("event");
                e[if same_field { "summary" } else { "location" }] = json!(value);
                self.w.fake.put_event(&cal, e);
            }
            Target::Dav => {
                let body = self.dav.bodies(&self.cal).remove(key).expect("object");
                let mut lines: Vec<String> = body
                    .lines()
                    .filter(|l| !(same_field && l.starts_with("SUMMARY")))
                    .filter(|l| !(!same_field && l.starts_with("LOCATION")))
                    .map(str::to_owned)
                    .collect();
                let end = lines
                    .iter()
                    .position(|l| l == "END:VEVENT")
                    .expect("END:VEVENT");
                let prop = if same_field { "SUMMARY" } else { "LOCATION" };
                lines.insert(end, format!("{prop}:{value}"));
                self.dav.put(&self.cal, key, &(lines.join("\r\n") + "\r\n"));
            }
        }
    }

    /// `meta.projected` of `main.db`.
    pub fn projected(&self) -> u64 {
        meta(&self.w.main_db(), "projected")
    }

    /// The tenant's `outbox.db`.
    pub fn outbox_db(&self) -> rusqlite::Connection {
        open(
            &self
                .w
                .data()
                .join("tenants")
                .join(&self.w.tenant)
                .join("outbox.db"),
        )
    }
}

pub fn meta(db: &rusqlite::Connection, k: &str) -> u64 {
    db.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap_or_else(|e| panic!("meta {k}: {e}")) as u64
}

/// The API ids of the Google primary calendar and the DAV calendar, once
/// discovered.
async fn collections(w: &World, cal: &str) -> (String, String) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, v) = w
            .api
            .call("GET", "/v1/collections", Some(&w.read), None)
            .await
            .expect("collections");
        let find = |dav: bool| {
            v["collections"].as_array()?.iter().find_map(|c| {
                let is_dav = c["remote"]["remote"].to_string().contains(cal);
                (c["remote"]["kind"] == "event" && is_dav == dav)
                    .then(|| c["id"].as_str().expect("id").to_owned())
            })
        };
        if let (Some(g), Some(d)) = (find(false), find(true)) {
            return (g, d);
        }
        assert!(Instant::now() < deadline, "collections not discovered: {v}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
