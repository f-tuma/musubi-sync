//! Benchmarks B6 and B7 of plan 6.5: the WAL, the RSS and the threads of
//! the node.

use super::*;

/// B6: the largest WAL while a big tenant imports and two clients read.
pub(super) async fn b6(o: &Opts) -> Vec<Row> {
    let per_cal = if o.smoke { 200 } else { 5000 };
    let fake = google::Config {
        seed: Seed {
            seed: 6,
            calendars: 9,
            events: per_cal,
        },
        ..google::Config::default()
    };
    let n = Arc::new(Node::start(&o.syncd, fake).await);
    let t = Arc::new(n.tenant().await);
    let stop = Arc::new(AtomicBool::new(false));
    let wal_max = Arc::new(AtomicU64::new(0));
    let t0 = Instant::now();
    n.api.connect(&t.admin).await;
    let wal = n
        .dir
        .path()
        .join("data/tenants")
        .join(&t.id)
        .join("main.db-wal");
    let watcher = {
        let (stop, wal_max) = (stop.clone(), wal_max.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(m) = std::fs::metadata(&wal) {
                    wal_max.fetch_max(m.len(), Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let reads = Arc::new(Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    for r in 0..2 {
        let (n, t, stop, reads) = (n.clone(), t.clone(), stop.clone(), reads.clone());
        readers.push(tokio::spawn(async move {
            let week = (
                epoch().to_string(),
                (epoch() + SignedDuration::from_hours(24 * 7)).to_string(),
            );
            while !stop.load(Ordering::Relaxed) {
                let t1 = Instant::now();
                if r == 0 {
                    let path = format!(
                        "/v1/entities?from={}&to={}&limit=1000&ids_only=true",
                        week.0, week.1
                    );
                    n.get(&path, &t.read).await;
                } else {
                    n.api.changes(&t.read, 0, 500).await.expect("changes");
                }
                reads.lock().await.push(t1.elapsed());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }));
    }
    n.full(&t, Duration::from_secs(1800)).await;
    let import = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    watcher.await.expect("watcher");
    for r in readers {
        r.await.expect("reader");
    }
    let reads = reads.lock().await;
    let wal_mb = wal_max.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let events = 10 * per_cal;
    vec![
        Row {
            id: "B6",
            what: format!("largest WAL, import of {events} events with 2 readers"),
            value: format!("{wal_mb:.1} MB"),
            budget: "< 256 MB".into(),
            verdict: Verdict::of(wal_mb < 256.0),
        },
        Row {
            id: "B6",
            what: format!(
                "import time; reader p99 {} / max {} over {} reads",
                ms(pct(&reads, 0.99)),
                ms(pct(&reads, 1.0)),
                reads.len()
            ),
            value: format!("{:.1} s", import.as_secs_f64()),
            budget: "report".into(),
            verdict: Verdict::Ok,
        },
    ]
}

/// Most threads the node may have at any moment of B7 and B7n, whatever the
/// account count: runtime workers, the blocking pool in use (store and control
/// calls of at most `sync_concurrency + background_concurrency` jobs plus the
/// API) and the fixed threads (checkpointer, signals).
const THREAD_CEILING: u64 = 128;

/// B7: RSS per account and the node's threads, one tenant per account.
/// Without `normal` the accounts sleep. A tenant sleeps 7 days after its last
/// interest; the run puts the engine's sleeping bounds (plan 7.2) in place of
/// the normal ones instead of waiting, as D2 does. B7n (`normal`) polls every
/// account at the floor of the normal bounds, every 120 s (smoke 2 s), and
/// each poll writes its tenant's collection state: the worst case for writer
/// threads, which grew with the account count until writers shared the
/// runtime's blocking pool.
pub(super) async fn b7(o: &Opts, normal: bool) -> Vec<Row> {
    let accounts: usize = if o.smoke { 20 } else { 10_000 };
    let id = if normal { "B7n" } else { "B7" };
    let every = if o.smoke { 2.0 } else { 120.0 };
    let bounds = if normal {
        json!({ "min": every, "max": every })
    } else {
        json!({ "min": 3600.0, "max": 21_600.0 })
    };
    let n = Arc::new(
        Node::start_with(&o.syncd, google::Config::default(), |c| {
            c["sync"] = json!({ "normal": bounds });
        })
        .await,
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (base_rss, base_threads) = (n.proc_status("VmRSS:"), n.proc_status("Threads:"));
    // The highest thread count over the whole run, not just at its end.
    let peak = Arc::new(AtomicU64::new(base_threads));
    let sampler = {
        let (n, peak) = (n.clone(), peak.clone());
        tokio::spawn(async move {
            loop {
                peak.fetch_max(n.proc_status("Threads:"), Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    };
    let t0 = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..accounts {
        if set.len() >= 32 {
            set.join_next().await.expect("task").expect("connect");
        }
        let n = n.clone();
        set.spawn(async move {
            let t = n.tenant().await;
            n.api.connect(&t.admin).await;
        });
    }
    while let Some(r) = set.join_next().await {
        r.expect("connect");
    }
    // Every account has synced and holds its channel.
    let deadline = Instant::now() + Duration::from_secs(1800);
    while n.fake.channels().len() < accounts {
        assert!(
            Instant::now() < deadline,
            "{} of {accounts} channels",
            n.fake.channels().len()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let connect = t0.elapsed();
    let polls = |n: &Node| {
        let r = n.fake.requests();
        r.iter().filter(|r| r.contains("/connections")).count()
    };
    let (mark, window) = (polls(&n), Instant::now());
    // Normal: two and a half poll intervals. Asleep: past the engine's writer
    // idle stop (30 s) and tokio's blocking-pool keep-alive (10 s).
    let wait = if normal { every * 2.5 } else { 40.0 };
    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    let rate = (polls(&n) - mark) as f64 / window.elapsed().as_secs_f64();
    let (rss, threads) = (n.proc_status("VmRSS:"), n.proc_status("Threads:"));
    sampler.abort();
    let peak = peak.load(Ordering::Relaxed).max(threads);
    let per = rss.saturating_sub(base_rss) as f64 / accounts as f64;
    let budget = RSS_BUDGET_KIB
        * if o.smoke {
            u64::from(smoke_factor(id))
        } else {
            1
        };
    let mut names = std::collections::BTreeMap::<String, usize>::new();
    let tasks = std::fs::read_dir(format!("/proc/{}/task", n.daemon.pid())).expect("/proc");
    for t in tasks.flatten() {
        let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
        *names.entry(comm.trim().to_owned()).or_default() += 1;
    }
    let level = if normal {
        format!("polled every {every} s ({rate:.1} People polls/s)")
    } else {
        "sleeping".into()
    };
    vec![Row {
        id,
        what: format!(
            "RSS per account, {accounts} accounts {level} ({} → {} MiB, threads {base_threads} → {threads}, peak {peak}, connected in {:.0} s)",
            base_rss / 1024,
            rss / 1024,
            connect.as_secs_f64()
        ),
        value: format!("{per:.1} KiB"),
        budget: format!(
            "under {budget} KiB; threads at most {THREAD_CEILING} at any moment, now {names:?}"
        ),
        verdict: Verdict::of(per < budget as f64 && peak <= THREAD_CEILING),
    }]
}

/// Plan 6.5, B7: RSS per account.
const RSS_BUDGET_KIB: u64 = 512;
