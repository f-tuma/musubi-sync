//! The whole binary with a Google account and a DAV account side by side in
//! one tenant: mutations through the API, edits at the fakes, and the
//! provider check "every acknowledged mutation has exactly one object at its
//! provider, no object without a placement". Used by the write crash tests
//! (docs/plan/phase3.md K10) and by the scenarios of `two_providers.rs`,
//! whose module docs say how to write one.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use musubi_model::journal::ChangeTarget;
use musubi_model::{Change, EntityId};
use musubi_testkit::dav::{self, Config as DavConfig, FakeDav, Kind};
use musubi_testkit::google;
use musubi_testkit::harness::Sse;
use serde_json::{Value, json};

use super::whole::{World, open};
use super::within;

/// Where a mutation goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Google,
    Dav,
}

impl Target {
    pub const BOTH: [Self; 2] = [Self::Google, Self::Dav];

    pub fn other(self) -> Self {
        match self {
            Self::Google => Self::Dav,
            Self::Dav => Self::Google,
        }
    }
}

/// An event the test created in `target` through the API.
#[derive(Debug, Clone)]
pub struct Made {
    pub target: Target,
    pub id: EntityId,
    /// Its remote key: Google event id, DAV object name.
    pub key: String,
    pub uid: String,
}

/// Everything a provider holds and every write it was sent, fences left out:
/// equal before and after means the provider was not touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    /// Every event and contact with its validator, as served.
    pub objects: BTreeMap<String, String>,
    /// Requests that are not reads, in order.
    pub writes: Vec<String>,
}

/// Name prefix of the events [`Writes::fence`] puts at the providers.
const FENCE: &str = "fence";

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
    /// The DAV address book's path.
    pub book: String,
    /// API ids of the event collections.
    pub google_col: String,
    pub dav_col: String,
    /// API ids of the contact collections.
    books: BTreeMap<Target, String>,
    /// Objects per provider the test did not create through the API.
    base: BTreeMap<Target, usize>,
    fences: usize,
}

impl Writes {
    /// The node with both accounts connected and their event collections
    /// discovered; `env` for every (re)start until [`World::serve`] is
    /// called again.
    pub async fn start(env: &[(&str, String)]) -> Self {
        Self::start_with(env, |_| {}).await
    }

    /// As [`Writes::start`], with `edit` applied to the configuration.
    pub async fn start_with(env: &[(&str, String)], edit: impl FnOnce(&mut Value)) -> Self {
        let dav = FakeDav::start(DavConfig::default())
            .await
            .expect("fake dav");
        let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
        let book = dav.add_collection(Kind::AddressBook, "people", "People");
        let mut w = World::start(google::Config::default(), env).await;
        let mut c: Value =
            serde_json::from_slice(&std::fs::read(&w.config).expect("config")).expect("json");
        c["dav"] = json!({ "allow_private": true });
        // DAV has no push: the polls bring the echoes in.
        let fast = json!({ "min": 0.3, "max": 1 });
        c["sync"] = json!({ "active": fast, "normal": fast, "sleeping": fast });
        edit(&mut c);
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
        let [google_col, dav_col] = collections(&w, "event", &cal).await;
        let [google_book, dav_book] = collections(&w, "contact", &book).await;
        let mut ws = Self {
            w,
            dav,
            cal,
            book,
            google_col,
            dav_col,
            books: BTreeMap::from([(Target::Google, google_book), (Target::Dav, dav_book)]),
            base: BTreeMap::new(),
            fences: 0,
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

    /// A create of a contact named and identified by `name` in `t`.
    pub fn create_contact(&self, t: Target, key: &str, name: &str) -> Request {
        let uid = format!("{name}@musubi.test");
        Request {
            key: key.to_owned(),
            body: json!({
                "op": "create", "kind": "contact", "collection": self.books[&t],
                "patch": { "uid": uid, "name": { "full": name } },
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

    /// The delete of an entity of `kind` in `t`.
    pub fn delete(&self, t: Target, kind: &str, key: &str, entity: &str, rev: u64) -> Request {
        Request {
            key: key.to_owned(),
            body: json!({ "op": "delete", "kind": kind, "entity": entity, "base_rev": rev }),
            target: t,
            uid: None,
        }
    }

    /// The same event in both providers, one entity each: same UID, same
    /// content, created through the API and delivered. In [`Target::BOTH`] order.
    pub async fn twins(&self, name: &str) -> [Made; 2] {
        let make = async |t: Target| {
            let c = self.create(t, &format!("{name}-{t:?}"), name);
            let v = self.settle(&c).await;
            assert_eq!(v["state"], "synced", "{v}");
            self.made(t, &v, c.uid.expect("uid"))
        };
        let (g, d) = tokio::join!(make(Target::Google), make(Target::Dav));
        assert_ne!(g.id, d.id, "one entity per provider");
        [g, d]
    }

    /// The event a create of `uid` in `target` that answered `v` made.
    pub fn made(&self, target: Target, v: &Value, uid: String) -> Made {
        let id: EntityId = v["entity"].as_str().expect("entity").parse().expect("id");
        let placed = self.placements();
        let ((_, key), _) = placed
            .iter()
            .find(|(_, p)| p.entity == id)
            .unwrap_or_else(|| panic!("{id} has no placement"));
        Made {
            target,
            id,
            key: key.clone(),
            uid,
        }
    }

    /// `GET path` with the read key, which must answer `200`.
    pub async fn get(&self, path: &str) -> Value {
        let (s, v) = (self.w.api.call("GET", path, Some(&self.w.read), None))
            .await
            .expect("get");
        assert_eq!(s, 200, "{path}: {v}");
        v
    }

    /// The entity as `GET /v1/entities/{id}` shows it.
    pub async fn entity(&self, id: EntityId) -> Value {
        self.get(&format!("/v1/entities/{id}")).await
    }

    /// The open conflicts of the entity.
    pub async fn conflicts(&self, id: EntityId) -> Vec<Value> {
        let v = self.get(&format!("/v1/conflicts?entity={id}")).await;
        v["conflicts"].as_array().expect("conflicts").clone()
    }

    /// Accepts the title edit of `m` and returns without waiting for its
    /// delivery.
    pub async fn retitle(&self, m: &Made, key: &str, title: &str) -> Request {
        let id = m.id.to_string();
        let rev = self.rev(&id).await.expect("rev").expect("entity");
        let u = self.update(m.target, key, &id, rev, title);
        let (s, v) = self.post(&u, "").await.expect("post");
        assert!(s == 200 || s == 202, "{s} {v}");
        u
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

    /// Someone else deletes the event at `key` in `t` at the provider.
    pub fn delete_remote(&self, t: Target, key: &str) {
        match t {
            Target::Google => self.w.fake.delete_event(&self.w.fake.primary(), key),
            Target::Dav => self.dav.delete(&format!("{}{key}", self.cal)),
        }
    }

    /// Stops the writes to `t` before it handles them, until
    /// [`Writes::release`]; reads go on.
    pub fn hold(&self, t: Target) {
        match t {
            Target::Google => self.w.fake.hold(),
            Target::Dav => self.dav.hold(),
        }
    }

    /// Waits until a write to `t` is held.
    pub async fn held(&self, t: Target) {
        within(WAIT, "a held write", async {
            match t {
                Target::Google => self.w.fake.holding(1).await,
                Target::Dav => self.dav.reached(1).await,
            }
        })
        .await
    }

    pub fn release(&self, t: Target) {
        match t {
            Target::Google => self.w.fake.release(),
            Target::Dav => self.dav.release(),
        }
    }

    /// `t` answers `503` to everything until [`Writes::up`].
    pub fn down(&self, t: Target) {
        match t {
            Target::Google => {
                let fault = google::Fault::backend_error();
                self.w.fake.fail(google::Endpoint::Any, fault, u32::MAX)
            }
            Target::Dav => {
                let fault = dav::Fault::Status {
                    status: 503,
                    retry_after: None,
                };
                self.dav.fail(dav::Req::Any, fault, u32::MAX)
            }
        }
    }

    pub fn up(&self, t: Target) {
        match t {
            Target::Google => self.w.fake.clear_faults(),
            Target::Dav => self.dav.clear_faults(),
        }
    }

    /// What `t` holds and what it was asked to write so far.
    pub fn side(&self, t: Target) -> Side {
        let mut objects = BTreeMap::new();
        let writes = match t {
            Target::Google => {
                for cal in self.w.fake.calendars() {
                    for (id, e) in self.w.fake.snapshot(&cal) {
                        objects.insert(format!("{cal} {id}"), e.to_string());
                    }
                }
                for c in self.w.fake.contacts() {
                    let name = c["resourceName"].as_str().expect("resourceName");
                    objects.insert(name.to_owned(), c.to_string());
                }
                // Everything but reads, sign-in and push channels.
                let not_data = ["/token", "/watch", "/channels/stop"];
                (self.w.fake.requests().into_iter())
                    .filter(|r| {
                        let path = r.split('?').next().expect("path");
                        !r.starts_with("GET ") && !not_data.iter().any(|p| path.ends_with(p))
                    })
                    .collect()
            }
            Target::Dav => {
                for path in [&self.cal, &self.book]
                    .map(|c| self.dav.objects(c))
                    .concat()
                {
                    let state = (self.dav.etag(&path), self.dav.body(&path));
                    objects.insert(path, format!("{state:?}"));
                }
                (self.dav.requests().into_iter())
                    .filter(|r| {
                        !["GET", "PROPFIND", "REPORT", "OPTIONS"].contains(&r.method.as_str())
                    })
                    .map(|r| format!("{} {}", r.method, r.path))
                    .collect()
            }
        };
        objects.retain(|k, _| !k.contains(FENCE));
        Side { objects, writes }
    }

    /// Returns once the node took in everything that changed at `targets`
    /// before the call, its own writes included: a new event put at each
    /// provider now comes in with, or after, whatever changed before it.
    /// This is the wait before asserting that something did *not* happen.
    pub async fn fence(&mut self, targets: &[Target]) {
        let mut sse = Sse::open(&self.w.api, &self.w.read).await;
        self.fences += 1;
        let id = format!("{FENCE}{}", self.fences);
        let mut want = Vec::new();
        for t in targets {
            let key = match t {
                Target::Google => {
                    let e = json!({
                        "id": id, "summary": id, "iCalUID": format!("{id}@musubi.test"),
                        "start": { "dateTime": "2026-12-02T10:00:00Z" },
                        "end": { "dateTime": "2026-12-02T11:00:00Z" },
                    });
                    self.w.fake.put_event(&self.w.fake.primary(), e)
                }
                Target::Dav => {
                    let name = format!("{id}.ics");
                    let body = format!(
                        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//test//EN\r\n\
                         BEGIN:VEVENT\r\nUID:{id}@musubi.test\r\nDTSTAMP:20261201T000000Z\r\n\
                         DTSTART:20261202T100000Z\r\nDTEND:20261202T110000Z\r\nSUMMARY:{id}\r\n\
                         END:VEVENT\r\nEND:VCALENDAR\r\n"
                    );
                    self.dav.put(&self.cal, &name, &body);
                    name
                }
            };
            *self.base.get_mut(t).expect("target") += 1;
            want.push((*t, key));
        }
        sse.until("fence in the store", WAIT, async || {
            let placed = self.placements();
            want.iter().all(|at| placed.contains_key(at)).then_some(())
        })
        .await;
    }

    /// The head of the journal.
    pub fn head(&self) -> u64 {
        super::whole::head(&self.w.journal())
    }

    /// Journal entries after `head` of entities and placements, fences left out.
    pub fn changes_since(&self, head: u64) -> Vec<Change> {
        let db = self.w.main_db();
        let mut q = db
            .prepare(
                "SELECT p.entity, p.id FROM placements p JOIN items i ON i.id = p.item
                 WHERE instr(i.key, ?1) > 0",
            )
            .expect("prepare");
        let fences: BTreeSet<[u8; 16]> = q
            .query_map([FENCE], |r| Ok([r.get(0)?, r.get(1)?]))
            .expect("fences")
            .collect::<Result<Vec<_>, _>>()
            .expect("fences")
            .concat()
            .into_iter()
            .collect();
        (self.w.journal().into_iter())
            .filter(|c| c.seq.0 > head)
            .filter(|c| match c.target {
                ChangeTarget::Entity(id) => !fences.contains(&id.to_bytes()),
                ChangeTarget::Placement(id) => !fences.contains(&id.to_bytes()),
                _ => false,
            })
            .collect()
    }

    /// The accepted mutations by `Idempotency-Key`, with the states of their
    /// deliveries: a write nobody asked for would be one more. A `sent` one
    /// whose mark `main.db` has is `synced`, a refused one `failed`, as for the
    /// client. The marks are read first: one is removed only after the outbox has the `Outcome`.
    pub fn accepted(&self) -> BTreeMap<String, Vec<String>> {
        let main = self.w.main_db();
        let refused: BTreeSet<(i64, [u8; 16])> = main
            .prepare("SELECT mutation, placement FROM refused_deliveries")
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("refusals")
            .collect::<Result<_, _>>()
            .expect("refusals");
        let marks: BTreeSet<(i64, [u8; 16], i64)> = main
            .prepare("SELECT mutation, placement, sent_at FROM settled_deliveries")
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("marks")
            .collect::<Result<_, _>>()
            .expect("marks");
        let db = self.outbox_db();
        let mut q = db
            .prepare(
                "SELECT m.idem_key, d.state, d.mutation, d.placement, d.sent_at FROM mutations m
                 LEFT JOIN deliveries d ON d.mutation = m.pos ORDER BY d.id",
            )
            .expect("prepare");
        let mut out = BTreeMap::<_, Vec<String>>::new();
        let rows = q
            .query_map([], |r| {
                let state: Option<String> = r.get(1)?;
                let proven = state.as_deref() == Some("sent")
                    && marks.contains(&(r.get(2)?, r.get(3)?, r.get(4)?));
                let state = match state {
                    Some(_) if refused.contains(&(r.get(2)?, r.get(3)?)) => Some("failed".into()),
                    _ if proven => Some("synced".into()),
                    state => state,
                };
                Ok((r.get::<_, String>(0)?, state))
            })
            .expect("accepted");
        for row in rows {
            let (key, state): (_, Option<String>) = row.expect("accepted");
            out.entry(key).or_default().extend(state);
        }
        out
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

/// Longest wait for a commit or a held write that must come.
pub const WAIT: Duration = Duration::from_secs(60);

/// The API ids of the Google and the DAV collection of `kind`, once
/// discovered; the DAV one is at `path`.
pub async fn collections(w: &World, kind: &str, path: &str) -> [String; 2] {
    let mut sse = Sse::open(&w.api, &w.read).await;
    sse.until("collections of both accounts", WAIT, async || {
        let (_, v) = w
            .api
            .call("GET", "/v1/collections", Some(&w.read), None)
            .await
            .expect("collections");
        let find = |dav: bool| {
            v["collections"].as_array()?.iter().find_map(|c| {
                let is_dav = c["remote"]["remote"].to_string().contains(path);
                (c["remote"]["kind"] == kind && is_dav == dav)
                    .then(|| c["id"].as_str().expect("id").to_owned())
            })
        };
        Some([find(false)?, find(true)?])
    })
    .await
}
