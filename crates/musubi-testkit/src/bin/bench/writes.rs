//! Write benchmarks Z1, Z3, Z4, Z7 and Z8 of docs/plan/phase3.md 12.2 (Z2
//! is `z2.rs`) over the
//! release `musubi-syncd` binary, measured from the client side (HTTP over
//! loopback included). Z1, Z4 and Z5 over the accept log without HTTP are the
//! crate bench `musubi-store-sqlite/benches/acceptlog.rs`; Z6's replay of a
//! tenant is the ignored case `z6_replay_of_a_full_overlay` of `musubi-engine`
//! (the replay needs the engine without a provider delivering in between).

use std::io::Write as _;

use super::*;

/// A tenant with a connected account and the id of its first collection
/// of events.
pub(super) struct Writer {
    pub(super) t: Tenant,
    pub(super) col: String,
}

/// Unique uids and idempotency keys across the whole run.
static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) fn next() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A one-hour event create in `col`.
pub(super) fn create(col: &str, uid: &str) -> Value {
    json!({
        "op": "create", "kind": "event", "collection": col,
        "patch": {
            "uid": format!("{uid}@musubi.test"), "title": uid,
            "start": "2026-12-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
        },
    })
}

/// `POST /v1/mutations{query}` under a fresh idempotency key: the status,
/// the body and the time to the answer.
async fn post(n: &Node, w: &Writer, query: &str, body: &Value) -> (u16, Value, Duration) {
    let t0 = Instant::now();
    let r = n
        .api
        .http
        .post(format!("{}/v1/mutations{query}", n.api.base))
        .bearer_auth(&w.t.admin)
        .header("Idempotency-Key", format!("z-{}", next()))
        .json(body)
        .send()
        .await
        .expect("post");
    let s = r.status().as_u16();
    let v = r.json().await.unwrap_or(Value::Null);
    (s, v, t0.elapsed())
}

/// A new event create, acknowledged (`202`): its position and the time to
/// the acknowledgement.
async fn accept(n: &Node, w: &Writer) -> (String, Duration) {
    let (s, v, d) = post(n, w, "", &create(&w.col, &format!("z{}", next()))).await;
    assert_eq!(s, 202, "accept: {v}");
    (v["position"].as_str().expect("position").to_owned(), d)
}

/// A new event create through to the provider (`?wait=primary`): the time
/// from the request to `synced`, and the answer.
pub(super) async fn synced(n: &Node, w: &Writer, body: &Value) -> (Duration, Value) {
    let (s, v, d) = post(n, w, "?wait=primary&timeout_ms=30000", body).await;
    assert_eq!((s, &v["state"]), (200, &json!("synced")), "write: {v}");
    (d, v)
}

/// The id of the tenant's first collection of `kind`, once discovered.
pub(super) async fn collection(n: &Node, t: &Tenant, kind: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let v = n.get("/v1/collections", &t.read).await;
        let found = v["collections"].as_array().and_then(|c| {
            c.iter()
                .find(|c| c["remote"]["kind"] == kind)
                .map(|c| c["id"].as_str().expect("id").to_owned())
        });
        if let Some(c) = found {
            return c;
        }
        assert!(Instant::now() < deadline, "no {kind} collection: {v}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A new tenant signed in to the node's fake Google.
async fn google_writer(n: &Node) -> Writer {
    let t = n.tenant().await;
    n.api.connect(&t.admin).await;
    let col = collection(n, &t, "event").await;
    Writer { t, col }
}

/// A node over a fake Google with `events` seeded events in the primary
/// calendar and `latency ± jitter` per request.
async fn google_node(o: &Opts, events: u32, latency: Duration, jitter: Duration) -> Node {
    let fake = google::Config {
        seed: Seed {
            seed: 12,
            calendars: 0,
            events,
        },
        latency,
        jitter,
        ..google::Config::default()
    };
    Node::start(&o.syncd, fake).await
}

/// [`google_node`] with 5 events, an instant fake and the account's request
/// pacing off: the pacing is provider time (plan 12.2), and a write queued
/// behind background reads waits 100 ms per read (Z7, Z8).
async fn unpaced_node(o: &Opts) -> Node {
    let fake = google::Config {
        seed: Seed {
            seed: 12,
            calendars: 0,
            events: 5,
        },
        ..google::Config::default()
    };
    Node::start_with(&o.syncd, fake, |c| {
        c["google"]["requests_per_minute"] = json!(0)
    })
    .await
}

/// p50, p99 and p99.9 of `v`.
fn spread(v: &[Duration]) -> String {
    format!(
        "p50 {}, p95 {}, p99 {}, p99.9 {}",
        ms(pct(v, 0.5)),
        ms(pct(v, 0.95)),
        ms(pct(v, 0.99)),
        ms(pct(v, 0.999))
    )
}

fn report(id: &'static str, what: String, v: &[Duration], budget: &str) -> Row {
    Row {
        id,
        what: format!("{what}: {} of {}", spread(v), v.len()),
        value: ms(pct(v, 0.99)),
        budget: budget.into(),
        verdict: Verdict::Ok,
    }
}

/// Acknowledgements while the node imports `w`'s tenant: accepts back to
/// back until the import is done or `max` were sent.
async fn during_import(n: &Arc<Node>, w: &Arc<Writer>, max: usize) -> Vec<Duration> {
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (n, w, done) = (n.clone(), w.clone(), done.clone());
        tokio::spawn(async move {
            n.full(&w.t, Duration::from_secs(1800)).await;
            done.store(true, Ordering::Relaxed);
        })
    };
    let mut lat = Vec::new();
    while !done.load(Ordering::Relaxed) && lat.len() < max {
        lat.push(accept(n, w).await.1);
    }
    watcher.await.expect("import");
    lat
}

/// Z1: the time to `202` of event creates, one client per tenant back to
/// back, with the deliveries' `Sent` and `Outcome` in the same log (the fake
/// answers at once); 1 and 16 tenants, then during the import of the same
/// tenant. Reports only (plan 12.2: the 1.0 criterion needs a PLP disk).
pub(super) async fn z1(o: &Opts) -> Vec<Row> {
    let per = if o.smoke { 200 } else { 2000 };
    let budget = "report (1.0 with PLP: p99 < 10 ms; spike 16 tenants p99 10.6–13.4 ms)";
    let n = Arc::new(google_node(o, 5, Duration::ZERO, Duration::ZERO).await);
    let mut rows = Vec::new();
    for tenants in [1, 16] {
        let mut ws = Vec::new();
        for _ in 0..tenants {
            ws.push(Arc::new(google_writer(&n).await));
        }
        let mut set = tokio::task::JoinSet::new();
        for w in ws {
            let n = n.clone();
            set.spawn(async move {
                let mut v = Vec::new();
                for _ in 0..per / tenants {
                    v.push(accept(&n, &w).await.1);
                }
                v
            });
        }
        let mut lat = Vec::new();
        while let Some(v) = set.join_next().await {
            lat.extend(v.expect("client"));
        }
        let what = format!("accept → 202 over HTTP, {tenants} tenant(s) with Sent/Outcome");
        rows.push(report("Z1", what, &lat, budget));
    }
    let big = Arc::new(
        google_node(
            o,
            if o.smoke { 2000 } else { 20_000 },
            Duration::ZERO,
            Duration::ZERO,
        )
        .await,
    );
    let w = Arc::new(google_writer(&big).await);
    let lat = during_import(&big, &w, per).await;
    let what = "accept → 202 during the import of the same tenant".to_owned();
    rows.push(report("Z1", what, &lat, budget));
    rows
}

/// Between two writes of Z7: past the coalesced delta of the previous
/// write's echo (`COALESCE`, 150 ms), so a write does not queue behind it
/// and the sample is one user's write, not a burst.
const QUIET: Duration = Duration::from_millis(250);

/// The syncs a delivered write waits for one after another: the accept, its
/// projection, `Sent`, the provider's answer and the outcome.
const SYNCS: usize = 5;

/// The time from `POST` to `synced` of `samples` event creates, one at a
/// time, `QUIET` apart; and of the disk's own part right before each:
/// [`SYNCS`] appends of a page, each synced, to a file beside the node's data.
async fn to_synced(n: &Node, w: &Writer, samples: usize) -> (Vec<Duration>, Vec<Duration>) {
    let path = n.dir.path().join("probe");
    let mut probe = std::fs::File::create_new(path).expect("probe");
    let (mut node, mut disk) = (Vec::new(), Vec::new());
    for _ in 0..samples {
        tokio::time::sleep(QUIET).await;
        let t0 = Instant::now();
        tokio::task::block_in_place(|| {
            for _ in 0..SYNCS {
                probe.write_all(&[7; 4096]).expect("probe write");
                probe.sync_data().expect("probe sync");
            }
        });
        disk.push(t0.elapsed());
        let body = create(&w.col, &format!("z{}", next()));
        node.push(synced(n, w, &body).await.0);
    }
    (node, disk)
}

/// Positions made visible, from `202` to the answer of a listing that waits
/// for the projection of the position (`?position=`).
async fn visible(n: &Node, w: &Writer) -> Duration {
    let (pos, _) = accept(n, w).await;
    let t0 = Instant::now();
    let path = format!("/v1/changes?since=0&limit=1&position={pos}");
    let (s, v) = n
        .api
        .call("GET", &path, Some(&w.t.read), None)
        .await
        .expect("changes");
    assert_eq!(s, 200, "projection of {pos}: {v}");
    t0.elapsed()
}

/// Z3: visibility, from `202` to the projection (`meta.projected` ≥ the
/// position), at rest and during the import of the same tenant.
pub(super) async fn z3(o: &Opts) -> Vec<Row> {
    let samples = if o.smoke { 20 } else { 300 };
    let n = google_node(o, 5, Duration::ZERO, Duration::ZERO).await;
    let w = google_writer(&n).await;
    n.full(&w.t, Duration::from_secs(120)).await;
    let mut rest = Vec::new();
    for _ in 0..samples {
        rest.push(visible(&n, &w).await);
    }
    let big = Arc::new(
        google_node(
            o,
            if o.smoke { 2000 } else { 20_000 },
            Duration::ZERO,
            Duration::ZERO,
        )
        .await,
    );
    let w = Arc::new(google_writer(&big).await);
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (n, w, done) = (big.clone(), w.clone(), done.clone());
        tokio::spawn(async move {
            n.full(&w.t, Duration::from_secs(1800)).await;
            done.store(true, Ordering::Relaxed);
        })
    };
    let mut import = Vec::new();
    while !done.load(Ordering::Relaxed) && import.len() < samples {
        import.push(visible(&big, &w).await);
    }
    watcher.await.expect("import");
    vec![
        report(
            "Z3",
            "202 → projected, at rest".into(),
            &rest,
            "report (5.1: typically at once)",
        ),
        report(
            "Z3",
            "202 → projected, during an import".into(),
            &import,
            "report (unmeasured before)",
        ),
    ]
}

/// Z4 over HTTP: sparse traffic, one client arriving every 1–20 ms, where an
/// accept may wait for the `fdatasync` of an idle flush.
pub(super) async fn z4(o: &Opts) -> Vec<Row> {
    let samples = if o.smoke { 30 } else { 300 };
    let n = google_node(o, 5, Duration::ZERO, Duration::ZERO).await;
    let w = google_writer(&n).await;
    n.full(&w.t, Duration::from_secs(120)).await;
    let mut rng = Rng::new(4);
    let mut lat = Vec::new();
    for _ in 0..samples {
        tokio::time::sleep(Duration::from_millis(1 + rng.below(20))).await;
        lat.push(accept(&n, &w).await.1);
    }
    vec![report(
        "Z4",
        "accept → 202, sparse 1–20 ms arrivals".into(),
        &lat,
        "report",
    )]
}

/// Z7: the node's own cost of a delivery, from `POST` to `synced` against a
/// fake Google that answers at once. The median is always judged. The p99 is
/// mostly the tail of the disk, so it is judged only when the disk alone needs
/// less than half the limit for the same syncs. A p99 is not decided by one or
/// two stalls: 20 writes are slower, in smoke 5.
pub(super) async fn z7(o: &Opts) -> Vec<Row> {
    let samples = if o.smoke { 500 } else { 2000 };
    let n = unpaced_node(o).await;
    let w = google_writer(&n).await;
    n.full(&w.t, Duration::from_secs(120)).await;
    let (node, disk) = to_synced(&n, &w, samples).await;
    let what = |p: &str| format!("POST → synced, instant fake, {p} of {samples}");
    let (budget, alone) = (Duration::from_millis(20), pct(&disk, 0.99));
    let mut tail = timed(o, "Z7", what("p99"), pct(&node, 0.99), budget);
    let limit = budget * if o.smoke { smoke_factor("Z7") } else { 1 };
    if alone * 2 >= limit {
        tail.verdict = Verdict::NotValid;
    }
    let over = |p| ms(pct(&node, p).saturating_sub(pct(&disk, p)));
    vec![
        timed(
            o,
            "Z7 p50",
            what("p50"),
            pct(&node, 0.5),
            Duration::from_millis(15),
        ),
        tail,
        Row {
            id: "Z7",
            what: format!(
                "the disk alone, {SYNCS} synced appends in a row: p50 {}, p99 {}; the node adds",
                ms(pct(&disk, 0.5)),
                ms(alone)
            ),
            value: format!("p50 {}, p99 {}", over(0.5), over(0.99)),
            budget: format!("report (Z7 is judged with a disk p99 < {})", ms(limit / 2)),
            verdict: Verdict::Ok,
        },
    ]
}

/// Z8: a conflict. The event is changed at Google (another field) right
/// before the update, whose `PATCH` then gets `412`; the node reads the
/// event, merges and sends again. Measured from `POST` to `synced`, with
/// the requests to the event counted. The fake's push of the change races
/// the update: a delta that lands first merges without a `412`. Such a
/// sample is counted, not measured; a run where most samples miss the `412`
/// measured nothing and fails.
pub(super) async fn z8(o: &Opts) -> Vec<Row> {
    let samples = if o.smoke { 5 } else { 50 };
    let n = unpaced_node(o).await;
    let w = google_writer(&n).await;
    n.full(&w.t, Duration::from_secs(120)).await;
    let primary = n.fake.primary();
    let mut requests = 0;
    let mut lat = Vec::new();
    let mut missed = 0;
    for _ in 0..samples {
        let uid = format!("z{}", next());
        let (_, v) = synced(&n, &w, &create(&w.col, &uid)).await;
        let entity = v["entity"].as_str().expect("entity").to_owned();
        let e = n.get(&format!("/v1/entities/{entity}"), &w.t.read).await;
        let (gid, mut ev) = n
            .fake
            .snapshot(&primary)
            .into_iter()
            .find(|(_, e)| e["summary"] == json!(uid))
            .expect("the created event");
        ev["location"] = json!("elsewhere");
        n.fake.put_event(&primary, ev);
        let mark = n.fake.requests().len();
        let update = json!({ "op": "update", "kind": "event", "entity": entity,
                             "base_rev": e["rev"], "patch": { "title": format!("{uid} renamed") } });
        let (d, _) = synced(&n, &w, &update).await;
        let to_event: Vec<String> = n.fake.requests()[mark..]
            .iter()
            .filter(|r| r.contains(&gid))
            .cloned()
            .collect();
        if to_event.iter().filter(|r| r.starts_with("PATCH")).count() < 2 {
            missed += 1;
            continue;
        }
        lat.push(d);
        requests += to_event.len();
    }
    assert!(!lat.is_empty(), "Z8: no sample got a 412");
    vec![Row {
        id: "Z8",
        what: format!(
            "412 → read → merge → resend, POST → synced: {}; {:.1} requests to the event per conflict",
            spread(&lat),
            requests as f64 / lat.len().max(1) as f64
        ),
        value: ms(pct(&lat, 0.99)),
        budget: format!(
            "report; {missed} of {samples} merged by the delta first, no 412 (at most half)"
        ),
        verdict: Verdict::of(missed * 2 <= samples),
    }]
}
