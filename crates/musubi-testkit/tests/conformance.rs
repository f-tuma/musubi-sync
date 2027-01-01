//! The conformance runner (plan, chapter 8.1) and the Radicale harness
//! (chapter 8.3).
//!
//! Every scenario in `conformance/*.json` runs against every target through a
//! `musubi-syncd` process: the fake Google, the fake DAV server in profiles
//! `generic` and `icloud`, and Radicale. Targets run in parallel, scenarios
//! one after another; each scenario gets a fresh target and node. The run
//! prints the scenario × target matrix and fails when a scenario fails or
//! when the matrix differs from [`TABLE`] (the plan's table): a skip that
//! appears or disappears is a failure, not a line in the log.
//!
//! The binary comes from `MUSUBI_SYNCD`, else from next to this test's `deps`
//! directory (`cargo build -p musubi-syncd` puts it there). Radicale needs
//! `MUSUBI_RADICALE` (see `musubi_testkit::radicale`).
//! `MUSUBI_CONFORMANCE_ONLY=<text>` runs only the `scenario@target` pairs
//! containing the text (and skips the table check). The CI job `conformance`
//! runs this file:
//!
//! ```text
//! cargo build -p musubi-syncd --locked
//! MUSUBI_RADICALE=/tmp/radicale-venv cargo test -p musubi-testkit --test conformance --locked
//! ```

#[path = "conformance/dav_target.rs"]
mod dav_target;
#[path = "conformance/fidelity.rs"]
mod fidelity;
#[path = "conformance/google_target.rs"]
mod google_target;
#[path = "conformance/radicale_target.rs"]
mod radicale_target;
#[path = "conformance/remote.rs"]
mod remote;
#[path = "conformance/render.rs"]
mod render;
#[path = "conformance/scenarios.rs"]
mod scenarios;
#[path = "conformance/write.rs"]
mod write;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use musubi_testkit::conformance::{Expect, Kind, Object, Scenario, Skip, Step, Target};
use musubi_testkit::dav;
use musubi_testkit::harness::{Api, Daemon, free_addr};
use musubi_testkit::radicale::{self, Radicale};
use serde_json::{Value, json};

use self::dav_target::DavTarget;
use self::google_target::GoogleTarget;
use self::radicale_target::RadicaleTarget;
use self::scenarios::{restrict, scenarios};

/// Target names, in report order.
const TARGETS: &[&str] = &["google", "dav-generic", "dav-icloud", "radicale"];

/// The plan's table (chapter 8.1): per scenario one cell per target, in
/// [`TARGETS`] order. `y` runs and passes, `s` is skipped (the reason is
/// printed), `-` does not apply (the scenario's `only`).
const TABLE: &[(&str, &str)] = &[
    ("contact_group", "-yyy"),
    ("discovery", "yyyy"),
    ("expired_cursor", "yyyy"),
    ("fidelity", "yyyy"),
    ("increment", "yyyy"),
    ("initial_read", "yyyy"),
    ("kill_mid_page", "yyy-"),
    ("mixed_calendar", "-yyy"),
    // Plan 5.5. CalDAV knows neither the own address (S9) nor RFC 6638
    // scheduling: `scenarios::RSVP_SKIPS`.
    ("organizer_cancel", "yyyy"),
    ("organizer_invite", "ysss"),
    ("organizer_invite_unscheduled", "-yyy"),
    ("organizer_move", "yyyy"),
    ("organizer_uninvite", "yyyy"),
    ("pagination", "yyyy"),
    ("rate_limited", "yyys"),
    ("reauth", "yyyy"),
    ("rsvp_foreign_reply", "yyyy"),
    ("rsvp_own_reply", "ysss"),
    ("unauthorized_kind", "y---"),
    ("unchanged", "yyyy"),
    ("unknown_fields", "yyyy"),
    // The write suite (plan, chapter 8). `s` is a "—" cell of the plan's
    // table, the reason in the scenario's `skip`.
    ("write_cancel_occurrence", "yyyy"),
    ("write_coalesce", "yyyy"),
    ("write_collision", "ysss"),
    ("write_conflict_disjoint", "yyyy"),
    ("write_conflict_same_field", "yyyy"),
    ("write_create_contact", "yyyy"),
    ("write_create_event", "yyyy"),
    ("write_create_task", "yyyy"),
    ("write_delete", "yyyy"),
    ("write_icloud_stars", "ssys"),
    ("write_idempotency", "yyyy"),
    ("write_missing_scope", "ysss"),
    ("write_rejected", "yyyy"),
    ("write_uncertain_create", "yyys"),
    ("write_uncertain_tasks_ambiguous", "ysss"),
    ("write_uncertain_tasks_known_twin", "ysss"),
    ("write_uncertain_update", "yyys"),
    ("write_update_occurrence", "yyyy"),
    ("write_update_series", "yyyy"),
];

/// The node's `sync` settings in every run: fast polling and rediscovery so
/// a scenario takes seconds, and pages of 20 so 60 objects span pages.
fn sync_settings() -> Value {
    let fast = json!({ "min": 0.5, "max": 2 });
    json!({ "active": fast, "normal": fast, "sleeping": fast, "rediscover_every": 2, "page_size": 20 })
}

async fn target(name: &str) -> Box<dyn Target> {
    match name {
        "google" => Box::new(GoogleTarget::start().await),
        "dav-generic" => Box::new(DavTarget::start(dav::Profile::Generic).await),
        "dav-icloud" => Box::new(DavTarget::start(dav::Profile::Icloud).await),
        "radicale" => Box::new(RadicaleTarget::start().await),
        other => panic!("unknown target {other}"),
    }
}

fn syncd() -> PathBuf {
    let bin = std::env::var_os("MUSUBI_SYNCD").map_or_else(
        || {
            // target/debug/deps/conformance-… → target/debug/musubi-syncd
            let exe = std::env::current_exe().expect("exe");
            exe.parent()
                .and_then(Path::parent)
                .expect("target dir")
                .join("musubi-syncd")
        },
        PathBuf::from,
    );
    assert!(
        bin.is_file(),
        "{} is missing: run `cargo build -p musubi-syncd` first or set MUSUBI_SYNCD",
        bin.display()
    );
    bin
}

enum Outcome {
    Pass,
    Skip(String),
    Fail(String),
    /// Not in the scenario's `only`.
    NotApplicable,
    /// Left out by `MUSUBI_CONFORMANCE_ONLY`.
    Filtered,
}

impl Outcome {
    fn cell(&self) -> char {
        match self {
            Outcome::Pass => 'y',
            Outcome::Skip(_) => 's',
            Outcome::Fail(_) => 'F',
            Outcome::NotApplicable => '-',
            Outcome::Filtered => '.',
        }
    }
}

#[test]
fn scenarios_pass_on_every_target_as_the_plan_table_says() {
    let bin = syncd();
    let all = scenarios();
    let only = std::env::var("MUSUBI_CONFORMANCE_ONLY").ok();
    let columns: Vec<Vec<Outcome>> = std::thread::scope(|sc| {
        let threads: Vec<_> = TARGETS
            .iter()
            .map(|&t| {
                let (bin, all, only) = (&bin, &all, only.as_deref());
                sc.spawn(move || all.iter().map(|s| run_one(bin, s, t, only)).collect())
            })
            .collect();
        threads
            .into_iter()
            .map(|h| h.join().expect("target thread"))
            .collect()
    });

    let mut matrix = format!("| scenario | {} |\n|---|", TARGETS.join(" | "));
    matrix += &"---|".repeat(TARGETS.len());
    let mut cells = BTreeMap::new();
    let mut failed = Vec::new();
    for (i, s) in all.iter().enumerate() {
        let row: String = columns.iter().map(|c| c[i].cell()).collect();
        let shown: Vec<&str> = row
            .chars()
            .map(|c| match c {
                'y' => "pass",
                's' => "skipped",
                '-' => "—",
                '.' => "filtered",
                _ => "FAILED",
            })
            .collect();
        matrix += &format!("\n| {} | {} |", s.name, shown.join(" | "));
        for (t, c) in TARGETS.iter().zip(&columns) {
            match &c[i] {
                Outcome::Skip(r) => eprintln!("skipped {} @ {t}: {r}", s.name),
                Outcome::Fail(r) => failed.push(format!("{} @ {t}: {r}", s.name)),
                _ => {}
            }
        }
        cells.insert(s.name.clone(), row);
    }
    eprintln!("\n{matrix}\n");
    for f in &failed {
        eprintln!("FAILED {f}\n");
    }
    assert!(failed.is_empty(), "{} scenario run(s) failed", failed.len());
    if only.is_none() {
        let want: BTreeMap<String, String> = TABLE
            .iter()
            .map(|(n, r)| ((*n).to_owned(), (*r).to_owned()))
            .collect();
        assert_eq!(
            cells, want,
            "the runs differ from TABLE (plan 8.1): a scenario or a skip was added or lost"
        );
    }
}

/// One scenario on one target, isolated: its own runtime, node and target;
/// a panic fails this run only.
fn run_one(bin: &Path, s: &Scenario, name: &str, only: Option<&str>) -> Outcome {
    if s.only
        .as_ref()
        .is_some_and(|o| !o.iter().any(|t| t == name))
    {
        return Outcome::NotApplicable;
    }
    if only.is_some_and(|f| !format!("{}@{name}", s.name).contains(f)) {
        return Outcome::Filtered;
    }
    if let Some(why) = s.skip.get(name) {
        eprintln!("conformance: {} @ {name}: s (scenario skip)", s.name);
        return Outcome::Skip(why.clone());
    }
    let started = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let mut t = target(name).await;
            let Some(s) = restrict(s, t.kinds()) else {
                return Err(Stop::Skip(format!("{name} serves none of {:?}", s.kinds)));
            };
            run(bin, &s, t.as_mut()).await
        })
    }));
    let outcome = match result {
        Ok(Ok(())) => Outcome::Pass,
        Ok(Err(Stop::Skip(r))) => Outcome::Skip(r),
        Ok(Err(Stop::Fail(r))) => Outcome::Fail(r),
        Err(p) => {
            let msg = p
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| p.downcast_ref::<&str>().copied())
                .unwrap_or("?");
            Outcome::Fail(format!("panicked: {msg}"))
        }
    };
    eprintln!(
        "conformance: {} @ {name}: {} in {:.1?}",
        s.name,
        outcome.cell(),
        started.elapsed()
    );
    outcome
}

enum Stop {
    Skip(String),
    Fail(String),
}

impl From<Skip> for Stop {
    fn from(s: Skip) -> Self {
        Stop::Skip(s.0)
    }
}

/// One node over one target.
struct Run<'a> {
    target: &'a mut dyn Target,
    bin: PathBuf,
    config: PathBuf,
    daemon: Daemon,
    api: Api,
    admin: String,
    read: String,
    account: Option<String>,
    /// Ref → target handle.
    handles: BTreeMap<String, String>,
    /// Ref → object, for refs not deleted.
    live: BTreeMap<String, Object>,
    /// Ref → label of its last content (also after deletion).
    labels: BTreeMap<String, String>,
    /// Ref → the named collection it was put in.
    placed: BTreeMap<String, String>,
    /// Collection name → handle.
    collections: BTreeMap<String, String>,
    /// Journal head and request counts at the previous `expect`.
    mark: u64,
    marked: BTreeMap<String, usize>,
    /// Written refs: ref → entity id, ref → its last mutation id.
    entities: BTreeMap<String, String>,
    mutations: BTreeMap<String, String>,
    /// `Idempotency-Key` → the mutation it gave.
    keys: BTreeMap<String, String>,
    /// Ref → kind, for every ref the scenario binds.
    kinds: BTreeMap<String, Kind>,
    /// `WRITE` requests at [`Step::Hold`].
    hold_mark: usize,
    /// The scenario's kinds this target serves.
    served: Vec<Kind>,
}

async fn run(bin: &Path, s: &Scenario, target: &mut dyn Target) -> Result<(), Stop> {
    let counted: BTreeSet<String> = s
        .steps
        .iter()
        .filter_map(|st| match st {
            Step::Expect(e) => Some(
                e.no_requests
                    .iter()
                    .chain(e.max_requests.keys())
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
            Step::Hold => Some(vec!["WRITE".to_owned()]),
            _ => None,
        })
        .flatten()
        .collect();
    // A target that cannot count a label skips now, not after an expect's timeout.
    for l in &counted {
        target.requests(l)?;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let listen = free_addr();
    let data = dir.path().join("data");
    let config = dir.path().join("config.json");
    let mut c = target.config(listen, &data);
    c["sync"] = sync_settings();
    std::fs::write(&config, c.to_string()).expect("config");
    let daemon = Daemon::serve(bin, &config, &[]);
    let api = Api::new(listen);
    let tenant = api.tenant().await;
    let admin = api.key(&tenant, "admin").await;
    let read = api.key(&tenant, "read").await;
    let mut r = Run {
        target,
        bin: bin.to_owned(),
        config,
        daemon,
        api,
        admin,
        read,
        account: None,
        handles: BTreeMap::new(),
        live: BTreeMap::new(),
        labels: BTreeMap::new(),
        placed: BTreeMap::new(),
        collections: BTreeMap::new(),
        mark: 0,
        marked: BTreeMap::new(),
        entities: BTreeMap::new(),
        mutations: BTreeMap::new(),
        keys: BTreeMap::new(),
        kinds: write::ref_kinds(&s.steps),
        hold_mark: 0,
        served: s.kinds.clone(),
    };
    for (i, step) in s.steps.iter().enumerate() {
        r.step(step, &counted).await.map_err(|e| match e {
            Stop::Fail(m) => Stop::Fail(format!("step {i} ({step:?}): {m}\n{}", r.daemon.tail(30))),
            skip => skip,
        })?;
    }
    Ok(())
}

impl Run<'_> {
    async fn step(&mut self, step: &Step, counted: &BTreeSet<String>) -> Result<(), Stop> {
        match step {
            Step::Put {
                reference,
                collection,
                object,
                ..
            } => {
                let col = self.collection(collection.as_deref())?;
                let handle = self
                    .target
                    .put(
                        self.handles.get(reference).map(String::as_str),
                        col.as_deref(),
                        object,
                        &self.handles,
                    )
                    .await?;
                self.handles.insert(reference.clone(), handle);
                if let Some(c) = collection {
                    self.placed.entry(reference.clone()).or_insert(c.clone());
                }
                self.labels
                    .insert(reference.clone(), object.label().to_owned());
                self.live.insert(reference.clone(), object.clone());
            }
            Step::Delete { reference } => {
                let h = self
                    .handles
                    .get(reference)
                    .ok_or_else(|| Stop::Fail(format!("no ref {reference}")))?;
                self.target.delete(h).await?;
                self.live.remove(reference);
            }
            Step::Connect => {
                self.account = Some(self.target.connect(&self.api, &self.admin).await?);
                self.remark(counted).await;
            }
            Step::Reconnect => self.target.reconnect(&self.api, &self.admin).await?,
            Step::ExpireCursor { collection } => {
                let col = self.collection(collection.as_deref())?;
                self.target.expire_cursor(col.as_deref()).await?;
            }
            Step::Inject { fault, times } => self.target.inject(fault, *times).await?,
            Step::AddCollection { name, kinds } => {
                let h = self.target.add_collection(name, kinds).await?;
                self.collections.insert(name.clone(), h);
            }
            Step::RemoveCollection { name } => {
                let h = self
                    .collections
                    .remove(name)
                    .ok_or_else(|| Stop::Fail(format!("no collection {name}")))?;
                self.target.remove_collection(&h).await?;
                let placed = &self.placed;
                self.live.retain(|r, _| placed.get(r) != Some(name));
            }
            Step::Kill => {
                self.daemon.kill();
                self.daemon = Daemon::serve(&self.bin, &self.config, &[]);
            }
            Step::Wait { ms } => tokio::time::sleep(Duration::from_millis(*ms)).await,
            Step::Write(w) => self.write(w).await?,
            Step::Hold => {
                self.hold_mark = self.target.requests("WRITE")?;
                self.target.hold().await?;
            }
            Step::Release => self.target.release().await?,
            Step::Fidelity => self.fidelity(&self.served.clone()).await?,
            Step::Expect(e) => {
                for (r, label) in &e.labels {
                    self.relabel(r, label);
                }
                let refs = e
                    .window_first
                    .iter()
                    .chain(e.raw_contains.as_ref().map(|r| &r.reference));
                if let Some(r) = refs.into_iter().find(|r| !self.labels.contains_key(*r)) {
                    return Err(Stop::Fail(format!("no ref {r}")));
                }
                self.expect(e).await.map_err(Stop::Fail)?;
                self.remark(counted).await;
            }
        }
        Ok(())
    }
    /// The handle of a named collection; `None` stays `None`, an unknown name fails.
    fn collection(&self, name: Option<&str>) -> Result<Option<String>, Stop> {
        name.map(|c| {
            self.collections
                .get(c)
                .cloned()
                .ok_or_else(|| Stop::Fail(format!("no collection {c}")))
        })
        .transpose()
    }

    async fn remark(&mut self, counted: &BTreeSet<String>) {
        self.mark = self.journal().await.map(|j| j.head).unwrap_or(self.mark);
        self.marked = counted
            .iter()
            .filter_map(|l| Some((l.clone(), self.target.requests(l).ok()?)))
            .collect();
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        let (s, v) = self
            .api
            .call("GET", path, Some(&self.read), None)
            .await
            .map_err(|e| format!("GET {path}: {e}"))?;
        if s == 200 {
            Ok(v)
        } else {
            Err(format!("GET {path}: {s} {v}"))
        }
    }

    /// The whole journal: entity ids by first seq, and the head.
    async fn journal(&self) -> Result<Journal, String> {
        let mut j = Journal::default();
        loop {
            let v = self
                .get(&format!("/v1/changes?since={}&limit=1000", j.head))
                .await?;
            for c in v["changes"].as_array().ok_or("changes")? {
                let seq = c["seq"].as_u64().ok_or("seq")?;
                if c["target"]["type"] == "entity" {
                    let id = c["target"]["id"].as_str().ok_or("id")?.to_owned();
                    j.first.entry(id).or_insert(seq);
                    j.last_entity = j.last_entity.max(seq);
                }
            }
            j.head = v["next"].as_u64().ok_or("next")?;
            if v["more"] != true {
                return Ok(j);
            }
        }
    }

    /// Live entities: id → (kind, label).
    async fn entities(&self, j: &Journal) -> Result<BTreeMap<String, (String, String)>, String> {
        let mut out = BTreeMap::new();
        for id in j.first.keys() {
            let e = self.get(&format!("/v1/entities/{id}")).await?;
            if e["tombstone"] == true {
                continue;
            }
            let c = &e["canonical"];
            let label = [&c["title"], &c["name"]["full"], &c["name"]]
                .into_iter()
                .find_map(Value::as_str)
                .unwrap_or_default();
            let kind = e["kind"].as_str().unwrap_or_default();
            out.insert(id.clone(), (kind.to_owned(), label.to_owned()));
        }
        Ok(out)
    }

    /// When each collection the node still has was last synced.
    async fn synced(&self) -> Result<BTreeMap<String, Value>, String> {
        let v = self.get("/v1/collections").await?;
        let cols = v["collections"].as_array().ok_or("collections")?;
        let live = cols.iter().filter(|c| c["gone"] != true);
        Ok(live
            .map(|c| (c["id"].to_string(), c["synced_at"].clone()))
            .collect())
    }

    /// Waits until every collection has ended another sync.
    async fn synced_again(&self, timeout: Duration) -> Result<(), String> {
        let before = self.synced().await?;
        let deadline = Instant::now() + timeout;
        loop {
            let now = self.synced().await?;
            let same = |(id, at): &(&String, &Value)| now.get(*id) == Some(*at);
            let Some((id, at)) = before.iter().find(same) else {
                return Ok(());
            };
            if Instant::now() > deadline {
                return Err(format!(
                    "collection {id} not synced again within {timeout:?}, last at {at}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn expect(&mut self, e: &Expect) -> Result<(), String> {
        let timeout = Duration::from_millis(e.timeout_ms.unwrap_or(20_000));
        if e.unchanged || !e.no_requests.is_empty() {
            // One sync may have begun before the previous step ended.
            self.synced_again(timeout).await?;
            self.synced_again(timeout).await?;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let why = match self.check(e).await {
                Ok(()) => return Ok(()),
                Err(why) => why,
            };
            if Instant::now() > deadline {
                return Err(format!("not met after {timeout:?}: {why}"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn check(&mut self, e: &Expect) -> Result<(), String> {
        let j = self.journal().await?;
        if e.converged || !e.window_first.is_empty() || e.raw_contains.is_some() {
            let ents = self.entities(&j).await?;
            if e.converged {
                let mut got: Vec<_> = ents.values().cloned().collect();
                let mut want: Vec<_> = self
                    .live
                    .values()
                    .map(|o| (o.kind().api().to_owned(), o.label().to_owned()))
                    .collect();
                got.sort();
                want.sort();
                if got != want {
                    return Err(format!("entities {got:?}, want {want:?}"));
                }
                let cols = self.get("/v1/collections").await?;
                let cols = cols["collections"].as_array().ok_or("collections")?;
                // An empty provider matches a node that has read nothing.
                if cols.is_empty() {
                    return Err("no collection discovered yet".into());
                }
                for c in cols {
                    // The node keeps the marker on a kind it may not read (plan 7.4).
                    let unreadable = !e.missing.is_empty()
                        && c["error"]["message"]
                            .as_str()
                            .is_some_and(|m| m.contains("missing_scope"));
                    if c["gone"] != true
                        && !unreadable
                        && (c["coverage"]["type"] != "full" || !c["error"].is_null())
                    {
                        return Err(format!("collection not fully read: {c}"));
                    }
                }
            }
            if !e.window_first.is_empty() {
                let seq_of = |label: &str| {
                    j.first
                        .iter()
                        .find(|(id, _)| ents.get(*id).is_some_and(|(_, l)| l == label))
                        .map(|(_, s)| *s)
                };
                let mut window = Vec::new();
                let mut rest = Vec::new();
                for (r, label) in &self.labels {
                    let seq = seq_of(label).ok_or_else(|| format!("{r} not in the journal"))?;
                    if e.window_first.contains(r) {
                        window.push(seq);
                    } else {
                        rest.push(seq);
                    }
                }
                if window.iter().max() >= rest.iter().min() && !rest.is_empty() {
                    return Err(format!(
                        "window seqs {window:?} not before the rest {rest:?}"
                    ));
                }
            }
            if let Some(rc) = &e.raw_contains {
                let label = self.labels.get(&rc.reference).ok_or("unknown ref")?;
                let id = ents
                    .iter()
                    .find(|(_, (_, l))| l == label)
                    .map(|(id, _)| id)
                    .ok_or_else(|| format!("{} not synced", rc.reference))?;
                let ent = self
                    .get(&format!("/v1/entities/{id}?include=placements"))
                    .await?;
                let item = ent["placements"][0]["item"]
                    .as_str()
                    .ok_or("no placement")?;
                let raw = self.get(&format!("/v1/items/{item}?include=raw")).await?;
                let body = match &raw["raw"]["body"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !body.contains(&rc.text) {
                    return Err(format!("raw body lacks {:?}: {body}", rc.text));
                }
            }
        }
        if let Some(want) = &e.account_state {
            let a = self.account.as_ref().ok_or("not connected")?;
            let v = self.get(&format!("/v1/accounts/{a}")).await?;
            if v["state"] != want.as_str() {
                return Err(format!("account {v}, want state {want}"));
            }
        }
        if !e.missing.is_empty() {
            let a = self.account.as_ref().ok_or("not connected")?;
            let v = self.get(&format!("/v1/accounts/{a}")).await?;
            let mut got: Vec<&str> = v["missing"]
                .as_array()
                .map(|m| m.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut want: Vec<&str> = e.missing.iter().map(|k| k.api()).collect();
            got.sort_unstable();
            want.sort_unstable();
            if got != want {
                return Err(format!("account missing {got:?}, want {want:?}"));
            }
        }
        if e.unchanged && j.last_entity > self.mark {
            return Err(format!(
                "journal moved past {}: last entity entry {}",
                self.mark, j.last_entity
            ));
        }
        for l in &e.no_requests {
            let now = self.target.requests(l).map_err(|s| s.0)?;
            let then = self.marked.get(l).copied().unwrap_or(0);
            if now != then {
                return Err(format!(
                    "{} {l} request(s) since the previous expect",
                    now - then
                ));
            }
        }
        self.check_writes(e).await
    }
}

#[derive(Default)]
struct Journal {
    head: u64,
    last_entity: u64,
    first: BTreeMap<String, u64>,
}

/// Chapter 8.3: Radicale starts with the user, a calendar and an address
/// book, takes objects, answers `401` after a password change and leaves no
/// process, port or directory behind.
#[tokio::test(flavor = "multi_thread")]
async fn radicale_harness_creates_its_collections_and_leaves_nothing() {
    let r = Radicale::start().await;
    let (s, body) = r.request("PROPFIND", &r.calendar(), Some("0"), "").await;
    assert_eq!(s, 207, "{body}");
    assert!(
        body.contains("calendar") && body.contains("urn:ietf:params:xml:ns:caldav"),
        "{body}"
    );
    let (s, body) = r.request("PROPFIND", &r.addressbook(), Some("0"), "").await;
    assert_eq!(s, 207, "{body}");
    assert!(
        body.contains("addressbook") && body.contains("urn:ietf:params:xml:ns:carddav"),
        "{body}"
    );

    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//test//EN\r\nBEGIN:VEVENT\r\n\
               UID:a@musubi.test\r\nDTSTAMP:20261101T000000Z\r\nDTSTART:20261201T100000Z\r\n\
               DTEND:20261201T110000Z\r\nSUMMARY:hello\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let path = r.put(&r.calendar(), "a.ics", ics).await;
    let (s, body) = r.request("GET", &path, None, "").await;
    assert!(s == 200 && body.contains("SUMMARY:hello"), "{s} {body}");

    // The old password stops working at once.
    let http = reqwest::Client::new();
    let old = |http: &reqwest::Client| {
        http.request(
            reqwest::Method::from_bytes(b"PROPFIND").expect("m"),
            format!("{}{}", r.url().trim_end_matches('/'), r.calendar()),
        )
        .basic_auth(radicale::USER, Some(radicale::PASSWORD))
        .header("depth", "0")
        .send()
    };
    assert_eq!(old(&http).await.expect("send").status(), 207);
    r.set_password("changed");
    assert_eq!(old(&http).await.expect("send").status(), 401);
    assert_eq!(
        r.request("PROPFIND", &r.calendar(), Some("0"), "").await.0,
        207
    );
    r.delete(&path).await;
    assert_eq!(r.request("GET", &path, None, "").await.0, 404);

    let dir = r.dir().to_owned();
    let pid = r.pid();
    let addr: SocketAddr = r.url()["http://".len()..]
        .trim_end_matches('/')
        .parse()
        .expect("addr");
    assert!(dir.exists());
    drop(r);
    assert!(!dir.exists(), "{} left behind", dir.display());
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "process {pid} left behind"
    );
    assert!(
        std::net::TcpStream::connect(addr).is_err(),
        "{addr} still listening"
    );
}
