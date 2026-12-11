//! Z2 of docs/plan/phase3.md 12.2: the node's own overhead on a write
//! confirmed by the provider. Each write's time from `POST` to `synced`
//! minus the time its requests spent in the fake provider, which the fake
//! measures itself ([`Served`]), and the number of those requests. The
//! fakes answer with K11's live latencies (live-k11.md 10.6), ± 20 %.

use musubi_testkit::google::Endpoint;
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

/// Between two writes: past the coalesced delta of the previous write's
/// echo (`COALESCE`, then a Calendar read of up to 420 ms), so the next
/// write's window holds only its own requests.
const GAP: Duration = Duration::from_secs(1);

/// The overhead budgets: p95 and median.
const P95: Duration = Duration::from_millis(150);
const P50: Duration = Duration::from_millis(50);

/// Polling off for the run (an hour between reads): a background read in a
/// write's window would count as one of its requests.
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

/// One provider and kind written to.
struct Target<'a> {
    name: &'static str,
    kind: &'static str,
    w: Writer,
    /// The fake's log of answered requests.
    served: &'a dyn Fn() -> Vec<Served>,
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

/// One write: its time, the provider's share and the requests it made.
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

/// Sends `body` with `wait=primary` and measures it against every request
/// the fake answered within the write's window.
async fn measure(n: &Node, t: &Target<'_>, body: &Value) -> (Sample, Value) {
    let t0 = Instant::now();
    let (_, v) = synced(n, &t.w, body).await;
    let total = t0.elapsed();
    let t1 = t0 + total;
    let mut own: Vec<Served> = (t.served)()
        .into_iter()
        .filter(|r| r.start >= t0 && r.end() <= t1)
        .collect();
    // A confirmed write reached the provider: an empty window measured nothing.
    assert!(!own.is_empty(), "{}: no request served for {body}", t.name);
    let provider = covered(&mut own);
    let sample = Sample {
        total,
        overhead: total.saturating_sub(provider),
        requests: own.into_iter().map(|r| r.line).collect(),
    };
    (sample, v)
}

/// The entity's current revision.
async fn rev(n: &Node, t: &Target<'_>, entity: &str) -> Value {
    n.get(&format!("/v1/entities/{entity}"), &t.w.t.read).await["rev"].clone()
}

/// `cycles` rounds of create, update and delete, `GAP` apart.
async fn run(n: &Node, t: &Target<'_>, cycles: usize) -> Vec<(Op, Sample)> {
    let mut out = Vec::new();
    for _ in 0..cycles {
        let uid = format!("z{}", next());
        tokio::time::sleep(GAP).await;
        let body = match t.kind {
            "event" => create(&t.w.col, &uid),
            kind => json!({ "op": "create", "kind": kind, "collection": t.w.col,
                            "patch": t.new_object(&uid) }),
        };
        let (s, v) = measure(n, t, &body).await;
        out.push((Op::Create, s));
        let entity = v["entity"].as_str().expect("entity").to_owned();

        tokio::time::sleep(GAP).await;
        let body = json!({ "op": "update", "kind": t.kind, "entity": entity,
                           "base_rev": rev(n, t, &entity).await, "patch": t.change(&uid) });
        out.push((Op::Update, measure(n, t, &body).await.0));

        tokio::time::sleep(GAP).await;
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
        let shape: Vec<&str> = worst
            .iter()
            .map(|l| l.split(' ').next().unwrap_or(l))
            .collect();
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
            ok: worst.len() <= limit,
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
    n.fake.put_task_list("Z2");
    let t = n.tenant().await;
    n.api.connect(&t.admin).await;
    let mut cols = Vec::new();
    for kind in ["event", "task", "contact"] {
        cols.push(collection(&n, &t, kind).await);
    }
    n.full(&t, Duration::from_secs(120)).await;
    let served = || n.fake.served();
    let mut out = Vec::new();
    for ((name, kind, delete_limit), col) in [
        ("Google Calendar", "event", 1),
        ("Google Tasks", "task", 1),
        ("Google People", "contact", 2),
    ]
    .into_iter()
    .zip(cols)
    {
        let target = Target {
            name,
            kind,
            w: Writer { t: t.clone(), col },
            served: &served,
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
    dav.add_collection(Kind::Calendar(&["VEVENT"]), "work", "Work");
    dav.add_collection(Kind::AddressBook, "contacts", "Contacts");
    let (n, t) = dav_node(o, quiet_sync()).await;
    connect_dav(&n, &t, &dav).await;
    let mut cols = Vec::new();
    for kind in ["event", "contact"] {
        cols.push(collection(&n, &t, kind).await);
    }
    n.full(&t, Duration::from_secs(120)).await;
    let served = || dav.served();
    for ((name, kind), col) in [("CalDAV", "event"), ("CardDAV", "contact")]
        .into_iter()
        .zip(cols)
    {
        let target = Target {
            name,
            kind,
            w: Writer { t: t.clone(), col },
            served: &served,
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

    #[test]
    fn covered_counts_overlaps_once() {
        let t = Instant::now();
        let r = |from: u64, to: u64| Served {
            line: String::new(),
            start: t + Duration::from_millis(from),
            took: Duration::from_millis(to - from),
        };
        let mut v = vec![r(50, 60), r(0, 10), r(5, 20), r(30, 40)];
        assert_eq!(covered(&mut v), Duration::from_millis(40));
        assert_eq!(covered(&mut []), Duration::ZERO);
    }
}
