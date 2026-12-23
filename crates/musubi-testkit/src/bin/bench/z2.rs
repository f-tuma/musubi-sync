//! Z2 of docs/plan/phase3.md 12.2: the node's own overhead on a write
//! confirmed by the provider. Each write's time from `POST` to `synced`
//! minus the time its own requests spent in the fake provider, which the
//! fake measures itself ([`Served`]), and the number of those requests. The
//! fakes answer with K11's live latencies (live-k11.md 10.6), ± 20 %.

use musubi_testkit::google::{Endpoint, Quirk};
use musubi_testkit::served::Served;

use super::writes::{Writer, collection, create, next, synced};
use super::*;

/// Google Calendar, and every Google request not named below.
const CALENDAR: Duration = Duration::from_millis(350);
/// Google Tasks.
const TASKS: Duration = Duration::from_millis(250);
/// Google People `createContact` and `updateContact`.
const PEOPLE_WRITE: Duration = Duration::from_millis(1600);
/// DAV `PUT`, and `DELETE` (K11 10.6: iCloud's raw delete 418–452 ms).
const DAV_WRITE: Duration = Duration::from_millis(450);
/// DAV `GET`, and every other DAV request.
const DAV_READ: Duration = Duration::from_millis(220);

/// `latency ± 20 %`.
fn k11(latency: Duration) -> (Duration, Duration) {
    (latency, latency / 5)
}

/// The overhead budgets: p95 and median.
const P95: Duration = Duration::from_millis(150);
const P50: Duration = Duration::from_millis(50);

/// Polling off for the run (an hour between reads), so background reads
/// do not compete with the writes; [`own`] leaves out any that happen.
/// Push is off too ([`Quirk::RefuseWatch`] in [`z2`]).
fn quiet_sync() -> Value {
    let hour = json!({ "min": 3600, "max": 3600 });
    json!({ "active": hour, "normal": hour })
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Create,
    Update,
    Delete,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Create => "create",
            Op::Update => "update",
            Op::Delete => "delete",
        }
    }
}

/// The fake a target writes to.
#[derive(Clone, Copy)]
enum Fake<'a> {
    Google(&'a FakeGoogle),
    Dav(&'a FakeDav),
}

impl Fake<'_> {
    /// Waits until the fake is idle, then takes its log.
    async fn served(self) -> Vec<Served> {
        match self {
            Fake::Google(g) => g.served().await,
            Fake::Dav(d) => d.served().await,
        }
    }
}

/// Where a target's objects live, to tell a write's own requests from an
/// echo or a background read.
struct Objects {
    /// Where a `POST` creates an object (Google); `None` where a create
    /// `PUT`s the object's own path (DAV).
    insert: Option<String>,
    /// The collection: an object's path is this, `/` and one segment, with
    /// Google People's `:verb` after it.
    dir: String,
}

impl Objects {
    /// The path of the object `path` names, if it is one of this collection's.
    fn object<'p>(&self, path: &'p str) -> Option<&'p str> {
        let rest = path.strip_prefix(self.dir.as_str())?.strip_prefix('/')?;
        let name = rest.split(':').next().unwrap_or(rest);
        (!name.is_empty() && !name.contains('/'))
            .then(|| &path[..path.len() - rest.len() + name.len()])
    }

    /// `r` is a write: a `POST` at the insert path, or a `PUT`, `PATCH` or
    /// `DELETE` of an object.
    fn write(&self, r: &Served) -> bool {
        match r.method.as_str() {
            "POST" => self.insert.as_deref() == Some(r.path.as_str()),
            "PUT" | "PATCH" | "DELETE" => self.object(&r.path).is_some(),
            _ => false,
        }
    }
}

/// The requests of `window` that belong to the write: the writes and the
/// reads of an object they wrote (its `GET`, or a multiget naming it).
fn own(o: &Objects, window: Vec<Served>) -> Vec<Served> {
    let written: Vec<String> = window
        .iter()
        .filter(|r| o.write(r))
        .filter_map(|r| o.object(&r.path).map(str::to_owned))
        .collect();
    window
        .into_iter()
        .filter(|r| {
            o.write(r)
                || match r.method.as_str() {
                    "GET" => o
                        .object(&r.path)
                        .is_some_and(|p| written.iter().any(|w| w == p)),
                    "REPORT" => r.names.iter().any(|n| written.contains(n)),
                    _ => false,
                }
        })
        .collect()
}

/// One provider and kind written to.
struct Target<'a> {
    name: &'static str,
    kind: &'static str,
    w: Writer,
    fake: Fake<'a>,
    objects: Objects,
    /// Most requests a delete may take: People reads the contact's etag
    /// first, Calendar, Tasks and DAV (the generic profile) send one
    /// conditional `DELETE`.
    delete_limit: usize,
}

impl Target<'_> {
    /// The most requests `op` may take.
    fn limit(&self, op: Op) -> usize {
        match op {
            Op::Create | Op::Update => 2,
            Op::Delete => self.delete_limit,
        }
    }

    /// The patch of a new object named `uid`.
    fn new_object(&self, uid: &str) -> Value {
        match self.kind {
            "contact" => json!({
                "uid": format!("{uid}@musubi.test"),
                "name": { "full": format!("Ada {uid}"),
                          "components": [{ "kind": "given", "value": "Ada" },
                                         { "kind": "surname", "value": uid }] },
            }),
            _ => json!({ "uid": format!("{uid}@musubi.test"), "title": uid }),
        }
    }

    /// The patch of an update.
    fn change(&self, uid: &str) -> Value {
        match self.kind {
            "contact" => json!({ "nicknames": [format!("{uid} renamed")] }),
            _ => json!({ "title": format!("{uid} renamed") }),
        }
    }
}

/// One write: its time, the provider's share and its own requests.
struct Sample {
    total: Duration,
    overhead: Duration,
    requests: Vec<String>,
}

/// The time covered by `served`, overlaps counted once.
fn covered(served: &mut [Served]) -> Duration {
    served.sort_by_key(|r| r.start);
    let mut total = Duration::ZERO;
    let mut open: Option<(Instant, Instant)> = None;
    for r in served.iter() {
        open = match open {
            Some((a, b)) if r.start <= b => Some((a, b.max(r.end()))),
            Some((a, b)) => {
                total += b - a;
                Some((r.start, r.end()))
            }
            None => Some((r.start, r.end())),
        };
    }
    total + open.map_or(Duration::ZERO, |(a, b)| b - a)
}

/// Sends `body` with `wait=primary` and measures it against its own
/// requests ([`own`]) that started between `POST` and `synced`. Provider
/// time counts only those that also ended by `synced`.
async fn measure(n: &Node, t: &Target<'_>, body: &Value) -> (Sample, Value) {
    // Nothing in flight from before the write, and its log dropped.
    t.fake.served().await;
    let t0 = Instant::now();
    let (_, v) = synced(n, &t.w, body).await;
    let total = t0.elapsed();
    let t1 = t0 + total;
    let window = t.fake.served().await;
    let mine = own(
        &t.objects,
        window
            .into_iter()
            .filter(|r| (t0..=t1).contains(&r.start))
            .collect(),
    );
    // A confirmed write reached the provider: no write measured nothing.
    assert!(
        mine.iter().any(|r| t.objects.write(r)),
        "{}: no write served for {body}",
        t.name
    );
    let mut inside: Vec<Served> = mine.iter().filter(|r| r.end() <= t1).cloned().collect();
    let provider = covered(&mut inside);
    let sample = Sample {
        total,
        overhead: total.saturating_sub(provider),
        requests: mine.into_iter().map(|r| r.method).collect(),
    };
    (sample, v)
}

/// Waits until every collection's full read was followed by the delta the
/// node schedules right after it (`jobs.rs`, `COALESCE`), so that read does
/// not compete with the first write.
async fn caught_up(n: &Node, t: &Tenant) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let at = |c: &Value, k: &str| {
        c[k].as_str()
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
    };
    loop {
        let v = n.get("/v1/collections", &t.read).await;
        let cols = v["collections"].as_array().cloned().unwrap_or_default();
        if cols
            .iter()
            .all(|c| at(c, "synced_at") > at(c, "full_read_at"))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no delta after the full read: {v}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The entity's current revision.
async fn rev(n: &Node, t: &Target<'_>, entity: &str) -> Value {
    n.get(&format!("/v1/entities/{entity}"), &t.w.t.read).await["rev"].clone()
}

/// `cycles` rounds of create, update and delete of one object. Nothing is
/// inserted between a Google task's create and its update or delete, so the
/// task has not moved: a moved task's `412` → `GET` → write (three requests,
/// the owner's decision in docs/plan/phase3.md 12.2) is not measured here.
async fn run(n: &Node, t: &Target<'_>, cycles: usize) -> Vec<(Op, Sample)> {
    let mut out = Vec::new();
    for _ in 0..cycles {
        let uid = format!("z{}", next());
        let body = match t.kind {
            "event" => create(&t.w.col, &uid),
            kind => json!({ "op": "create", "kind": kind, "collection": t.w.col,
                            "patch": t.new_object(&uid) }),
        };
        let (s, v) = measure(n, t, &body).await;
        out.push((Op::Create, s));
        let entity = v["entity"].as_str().expect("entity").to_owned();

        let body = json!({ "op": "update", "kind": t.kind, "entity": entity,
                           "base_rev": rev(n, t, &entity).await, "patch": t.change(&uid) });
        out.push((Op::Update, measure(n, t, &body).await.0));

        let body = json!({ "op": "delete", "kind": t.kind, "entity": entity,
                           "base_rev": rev(n, t, &entity).await });
        out.push((Op::Delete, measure(n, t, &body).await.0));
    }
    out
}

/// The overhead rows of a target and a request-count row per operation.
fn rows(o: &Opts, t: &Target<'_>, samples: &[(Op, Sample)]) -> Vec<Row> {
    let overhead: Vec<Duration> = samples.iter().map(|(_, s)| s.overhead).collect();
    let total: Vec<Duration> = samples.iter().map(|(_, s)| s.total).collect();
    let what = format!(
        "{}: core overhead, POST → synced minus provider time (total p50 {}, p95 {})",
        t.name,
        ms(pct(&total, 0.5)),
        ms(pct(&total, 0.95))
    );
    let mut rows = vec![
        timed(
            o,
            "Z2",
            format!("{what}, p95 of {}", overhead.len()),
            pct(&overhead, 0.95),
            P95,
        ),
        timed(
            o,
            "Z2",
            format!("{what}, median of {}", overhead.len()),
            pct(&overhead, 0.5),
            P50,
        ),
    ];
    for op in [Op::Create, Op::Update, Op::Delete] {
        let worst = samples
            .iter()
            .filter(|(o, _)| *o == op)
            .map(|(_, s)| &s.requests)
            .max_by_key(|r| r.len())
            .expect("a sample of every operation");
        let shape: Vec<&str> = worst.iter().map(String::as_str).collect();
        let limit = t.limit(op);
        rows.push(Row {
            id: "Z2",
            what: format!(
                "{} {}: requests per write, most of {} ({})",
                t.name,
                op.name(),
                samples.len() / 3,
                shape.join(" + ")
            ),
            value: worst.len().to_string(),
            budget: format!("≤ {limit}"),
            verdict: Verdict::of(worst.len() <= limit),
        });
    }
    rows
}

pub(super) async fn z2(o: &Opts) -> Vec<Row> {
    let cycles = if o.smoke { 5 } else { 30 };
    let (latency, jitter) = k11(CALENDAR);
    let fake = google::Config {
        seed: Seed {
            seed: 12,
            calendars: 0,
            events: 5,
        },
        latency,
        jitter,
        ..google::Config::default()
    };
    let n = Node::start_with(&o.syncd, fake, |c| c["sync"] = quiet_sync()).await;
    let (l, j) = k11(TASKS);
    for e in [
        Endpoint::TaskLists,
        Endpoint::TasksList,
        Endpoint::TasksGet,
        Endpoint::TasksInsert,
        Endpoint::TasksPatch,
        Endpoint::TasksDelete,
    ] {
        n.fake.set_endpoint_latency(e, l, j);
    }
    let (l, j) = k11(PEOPLE_WRITE);
    for e in [Endpoint::PeopleCreate, Endpoint::PeopleUpdate] {
        n.fake.set_endpoint_latency(e, l, j);
    }
    let list = n.fake.put_task_list("Z2");
    // No push channel: the echo read a webhook starts after each Calendar
    // write would compete with the next write in the node.
    n.fake.quirk(&n.fake.primary(), Quirk::RefuseWatch);
    let t = n.tenant().await;
    n.api.connect(&t.admin).await;
    let mut cols = Vec::new();
    for kind in ["event", "task", "contact"] {
        cols.push(collection(&n, &t, kind).await);
    }
    n.full(&t, Duration::from_secs(120)).await;
    caught_up(&n, &t).await;
    let events = format!("/calendar/v3/calendars/{}/events", n.fake.primary());
    let tasks = format!("/tasks/v1/lists/{list}/tasks");
    let people = (
        "/people/v1/people:createContact".to_owned(),
        "/people/v1/people".to_owned(),
    );
    let mut out = Vec::new();
    for ((name, kind, delete_limit, (insert, dir)), col) in [
        ("Google Calendar", "event", 1, (events.clone(), events)),
        ("Google Tasks", "task", 1, (tasks.clone(), tasks)),
        ("Google People", "contact", 2, people),
    ]
    .into_iter()
    .zip(cols)
    {
        let target = Target {
            name,
            kind,
            w: Writer { t: t.clone(), col },
            fake: Fake::Google(&n.fake),
            objects: Objects {
                insert: Some(insert),
                dir,
            },
            delete_limit,
        };
        let samples = run(&n, &target, cycles).await;
        out.extend(rows(o, &target, &samples));
    }
    drop(n);

    let (latency, jitter) = k11(DAV_READ);
    let dav = FakeDav::start(DavConfig {
        latency,
        jitter,
        ..DavConfig::default()
    })
    .await
    .expect("fake dav");
    let (l, j) = k11(DAV_WRITE);
    for m in ["PUT", "DELETE"] {
        dav.set_latency_for(dav::Req::Method(m), l, j);
    }
    let dirs = [
        dav.add_collection(Kind::Calendar(&["VEVENT"]), "work", "Work"),
        dav.add_collection(Kind::AddressBook, "contacts", "Contacts"),
    ];
    let (n, t) = dav_node(o, quiet_sync()).await;
    connect_dav(&n, &t, &dav).await;
    let mut cols = Vec::new();
    for kind in ["event", "contact"] {
        cols.push(collection(&n, &t, kind).await);
    }
    n.full(&t, Duration::from_secs(120)).await;
    caught_up(&n, &t).await;
    for (((name, kind), col), dir) in [("CalDAV", "event"), ("CardDAV", "contact")]
        .into_iter()
        .zip(cols)
        .zip(dirs)
    {
        let target = Target {
            name,
            kind,
            w: Writer { t: t.clone(), col },
            fake: Fake::Dav(&dav),
            objects: Objects {
                insert: None,
                dir: dir.trim_end_matches('/').to_owned(),
            },
            delete_limit: 1,
        };
        let samples = run(&n, &target, cycles).await;
        out.extend(rows(o, &target, &samples));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, names: &[&str]) -> Served {
        Served {
            method: method.to_owned(),
            path: path.to_owned(),
            names: names.iter().map(|&n| n.to_owned()).collect(),
            start: Instant::now(),
            took: Duration::ZERO,
        }
    }

    fn kept(o: &Objects, window: &[Served]) -> Vec<String> {
        own(o, window.to_vec())
            .into_iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }

    #[test]
    fn own_keeps_the_write_and_reads_of_what_it_wrote() {
        let events = "/calendar/v3/calendars/me@x/events".to_owned();
        let google = Objects {
            insert: Some(events.clone()),
            dir: events.clone(),
        };
        // A create, its echo (a delta read) and channel and token traffic.
        let w = [
            req("POST", &events, &[]),
            req("GET", &events, &[]),
            req("POST", &format!("{events}/watch"), &[]),
            req("POST", "/token", &[]),
            req("GET", &format!("{events}/e1"), &[]),
        ];
        assert_eq!(kept(&google, &w), [format!("POST {events}")]);
        // A retried update reads its own object back, not another one.
        let w = [
            req("PATCH", &format!("{events}/e1"), &[]),
            req("GET", &format!("{events}/e1"), &[]),
            req("GET", &format!("{events}/e2"), &[]),
            req("PATCH", &format!("{events}/e1"), &[]),
        ];
        assert_eq!(kept(&google, &w).len(), 3);
        assert!(
            kept(&google, &w[2..3]).is_empty(),
            "a read alone is not a write's"
        );

        let people = Objects {
            insert: Some("/people/v1/people:createContact".to_owned()),
            dir: "/people/v1/people".to_owned(),
        };
        let w = [
            req("GET", "/people/v1/people/me/connections", &[]),
            req("GET", "/people/v1/people/c1", &[]),
            req("DELETE", "/people/v1/people/c1:deleteContact", &[]),
        ];
        assert_eq!(
            kept(&people, &w),
            [
                "GET /people/v1/people/c1",
                "DELETE /people/v1/people/c1:deleteContact"
            ]
        );

        let dav = Objects {
            insert: None,
            dir: "/cal/work".to_owned(),
        };
        // A create's multiget read-back, a background multiget and a sync.
        let w = [
            req("PUT", "/cal/work/z1.ics", &[]),
            req("REPORT", "/cal/work/", &["/cal/work/z1.ics"]),
            req("REPORT", "/cal/work/", &["/cal/work/z0.ics"]),
            req("REPORT", "/cal/work/", &[]),
            req("PUT", "/cal/other/z1.ics", &[]),
            req("PUT", "/cal/work/", &[]),
        ];
        assert_eq!(
            kept(&dav, &w),
            ["PUT /cal/work/z1.ics", "REPORT /cal/work/"]
        );
    }

    #[test]
    fn covered_counts_overlaps_once() {
        let t = Instant::now();
        let r = |from: u64, to: u64| Served {
            method: String::new(),
            path: String::new(),
            names: Vec::new(),
            start: t + Duration::from_millis(from),
            took: Duration::from_millis(to - from),
        };
        let mut v = vec![r(50, 60), r(0, 10), r(5, 20), r(30, 40)];
        assert_eq!(covered(&mut v), Duration::from_millis(40));
        assert_eq!(covered(&mut []), Duration::ZERO);
    }
}
