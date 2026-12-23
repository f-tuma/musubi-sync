//! Power loss on LazyFS (docs/plan/phase3.md chapter 9, K2).
//!
//! A child runs the accept workload on a LazyFS mount: 16 tenants, `Accept`,
//! the applier, projection steps 1 and 2, `Sent` and `Outcome` of the
//! delivery, with rotation. Each round stops the child at a protocol point
//! and then:
//!
//! - `clear`: `kill -9` at a crash point, then `lazyfs::clear-cache` (every
//!   byte without `fsync` is gone: the power loss);
//! - `acks`: the same after a random number of acknowledgements;
//! - `kill`: `kill -9` only (the page cache survives), so the next round's
//!   recovery runs over a tail that was never synced;
//! - `torn`: LazyFS splits the k-th write to the child's first segment,
//!   persists only some parts and dies (`torn-op`): a torn write under power
//!   loss.
//!
//! Then the node starts on the remains, which must never stop, and every
//! acknowledged `Accept`, `Sent` and `Outcome` is in the outboxes, once, and
//! projects. The report counts the rows of the recovery table (plan 3.2) the
//! starts found. A hung round (LazyFS stopped answering) checks only the
//! restart; more than [`MAX_HUNG_PERCENT`] of them, or no crash point reached,
//! fails the run.
//!
//! Run by `scripts/powerloss/run.sh`, which builds LazyFS. `powerloss` is
//! ignored and fails without its environment: a run that did not happen
//! never passes.

#![cfg(feature = "crash-points")]

#[path = "powerloss/prune.rs"]
mod prune;
#[path = "powerloss/verify.rs"]
mod verify;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::store::{
    AcceptBody, Cmd, CmdKind, DeliveryState, DeliveryWrite, MutationOp, OutcomeBody, Pos,
    ProjectionWrite, SentBody,
};
use musubi_model::{
    ControlStore, EntityId, EntityKind, PlacementId, Storage, TenantId, TenantStore,
};
use musubi_store_sqlite::acceptlog::{
    AcceptLogError, Accepted, Acceptor, AcceptorOptions, Event, log_head,
};
use musubi_store_sqlite::backup;
use musubi_store_sqlite::datadir::{self, StartRefused};
use musubi_store_sqlite::{SqliteControl, SqliteStorage, SqliteTenant};

use musubi_testkit::lazyfs::Lazy;
use prune::{check_folded_wal, check_pruned_key, check_repeated_barrier};
use verify::{check_markers, verify};

const TENANTS: u128 = 16;
const THREADS: u128 = 4;
/// Accepts per child thread; a child that gets this far was never stopped.
const PER_THREAD: u64 = 5000;
/// Every mutation's placement in its `Accept`, and the only delivery.
const PL1: PlacementId = PlacementId::from_u128(1);
/// LazyFS hung about once in 600 rounds; far more means the rounds no longer
/// reach their crash points and the run proves nothing.
const MAX_HUNG_PERCENT: u64 = 10;
const SEGMENT: u64 = 32 << 10;
const NOW: &str = "2026-11-29T12:00:00Z";

/// The crash points of the clear and kill rounds, with the largest pass.
const POINTS: &[(&str, u64)] = &[
    ("acceptlog-before-write", 80),
    ("acceptlog-after-write", 80),
    ("acceptlog-after-sync", 80),
    ("acceptlog-rotate-sealed", 2),
    ("acceptlog-apply-committed", 40),
    ("acceptlog-before-unlink", 2),
    ("acceptlog-after-unlink", 2),
    ("acceptlog-segment-created", 1),
    ("outbox-apply", 40),
    ("insert-deliveries", 40),
    ("project", 40),
    ("project-committed", 40),
];

fn tenant(i: u128) -> TenantId {
    TenantId::from_u128(0x100 + i)
}

fn options(dir: &Path) -> AcceptorOptions {
    let mut o = AcceptorOptions::new(dir.join("accept-log"), dir.join("tenants"));
    o.log.segment_bytes = SEGMENT;
    // Idle flushes happen between bursts: standalone `C` records on disk.
    o.log.commit_idle = Duration::from_millis(1);
    o.clock = Arc::new(|| NOW.parse().unwrap());
    // Every other round fewer than the tenants: outboxes are closed and opened
    // all the time, with a WAL that outlives its connection. In the rest every
    // outbox stays open. Only the barrier makes commits durable in both.
    let odd = std::env::var("MUSUBI_PL_ROUND").is_ok_and(|r| r.parse::<u64>().unwrap() % 2 == 1);
    o.open_outboxes = if odd { TENANTS as usize } else { 4 };
    o
}

/// Starts the node as `musubi-syncd` does: [`datadir::check_start`] first.
fn open(dir: &Path) -> Result<Acceptor, AcceptLogError> {
    datadir::check_start(dir, &dir.join("accept-log"))
        .unwrap_or_else(|e| panic!("the start refused: {e}"));
    let control = SqliteControl::open(&dir.join("control.db"))?;
    Acceptor::open(Arc::new(control), options(dir))
}

fn body(key: &str) -> Vec<u8> {
    AcceptBody {
        entity: EntityId::from_u128(1),
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(1),
        patch: serde_json::value::to_raw_value(&serde_json::json!({ "title": key })).unwrap(),
        edits: None,
        placements: vec![PL1],
        at: NOW.parse().unwrap(),
    }
    .encode()
    .unwrap()
}

/// A new mutation (`true`) or the original answer to a repeated one.
fn put(a: &Acceptor, t: TenantId, key: &str) -> Result<(Pos, bool), AcceptLogError> {
    match a.accept(t, key.into(), [7; 32], || {
        Ok::<_, AcceptLogError>(body(key))
    })? {
        Accepted::New(ticket) => Ok((ticket.wait()?, true)),
        Accepted::Duplicate(pos) => {
            a.log()?.wait_acked(pos)?;
            Ok((pos, false))
        }
    }
}

/// Submits a `Sent` or `Outcome` and waits until it is durable.
fn submit(a: &Acceptor, tenant: TenantId, kind: CmdKind, body: Vec<u8>) {
    let t = a.record(Cmd { tenant, kind, body }).unwrap();
    t.wait().unwrap();
}

/// Projects everything above the watermark, as the tenant writer does: step 1
/// through the applier (to `PL1`), then step 2. Returns the positions
/// projected.
fn project_all(tn: &mut SqliteTenant) -> Vec<Pos> {
    let from = tn.projection().unwrap().projected;
    let ms = tn.unprojected(from, 1000).unwrap();
    let pos: Vec<Pos> = ms.iter().map(|m| m.pos).collect();
    let Some(&last) = pos.last() else {
        return pos;
    };
    let d: Vec<DeliveryWrite> = pos
        .iter()
        .map(|&mutation| DeliveryWrite {
            mutation,
            placement: PL1,
            remote_key: None,
        })
        .collect();
    tn.insert_deliveries(&pos, &d, &[]).unwrap();
    tn.project(&ProjectionWrite {
        through: Some(last),
        entities: Vec::new(),
        conflicts: Vec::new(),
        placements: Vec::new(),
    })
    .unwrap();
    pos
}

/// A new node at `node` with the 16 tenants.
fn setup(node: &Path) {
    std::fs::create_dir(node).unwrap();
    let control = SqliteControl::open(&node.join("control.db")).unwrap();
    let s = SqliteStorage::new(node, 1).unwrap();
    for i in 0..TENANTS {
        control.insert_tenant(tenant(i)).unwrap();
        std::fs::create_dir_all(node.join("tenants").join(tenant(i).to_string())).unwrap();
        s.create_tenant(tenant(i)).unwrap();
    }
}

/// The node's mutations by tenant and key, read from the outboxes; a position
/// or a key twice fails.
fn mutations(node: &Path, what: &str) -> HashMap<TenantId, HashMap<String, u64>> {
    let mut keys: HashMap<TenantId, HashMap<String, u64>> = HashMap::new();
    let mut seen = HashSet::new();
    for i in 0..TENANTS {
        let t = tenant(i);
        let c = outbox(node, t);
        let rows: Vec<(String, i64)> = c
            .prepare("SELECT idem_key, pos FROM mutations")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let k = keys.entry(t).or_default();
        for (key, pos) in rows {
            assert!(seen.insert(pos), "{what}: position {pos} twice");
            assert!(
                k.insert(key.clone(), pos as u64).is_none(),
                "{what}: {t} {key} twice"
            );
        }
    }
    keys
}

fn outbox(node: &Path, t: TenantId) -> rusqlite::Connection {
    rusqlite::Connection::open(node.join("tenants").join(t.to_string()).join("outbox.db")).unwrap()
}

/// The steps of `scripts/powerloss/dm-log-writes.sh`, each a no-op without
/// its variable: `MUSUBI_PL_SETUP=<node>` creates the node;
/// `MUSUBI_PL_CHECK=<node>` starts it (which must not stop) and checks it
/// against `MUSUBI_PL_FOUND=<file>`, the mutations an earlier flush point
/// had: a mutation found once is found at every later point (the file is
/// then rewritten with this point's). With `MUSUBI_PL_ACKED=<file>` (the
/// child's output, at the last point) every acknowledged accept must be in.
#[test]
#[ignore = "a step of scripts/powerloss/dm-log-writes.sh"]
fn powerloss_step() {
    if let Ok(node) = std::env::var("MUSUBI_PL_SETUP") {
        setup(Path::new(&node));
    }
    let Ok(node) = std::env::var("MUSUBI_PL_CHECK") else {
        return;
    };
    let node = Path::new(&node);
    let a = open(node).unwrap_or_else(|e| panic!("the start stopped: {e}"));
    let ev = a.log().unwrap().events();
    a.close().unwrap();
    let found = mutations(node, "check");
    let tail = ev.iter().find_map(|e| match e {
        Event::Tail(t) => Some(*t),
        _ => None,
    });
    println!("powerloss-step: tail {tail:?}");
    let file = PathBuf::from(std::env::var("MUSUBI_PL_FOUND").unwrap());
    let before = std::fs::read_to_string(&file).unwrap_or_default();
    for l in before.lines() {
        let v: Vec<&str> = l.split(' ').collect();
        let t: TenantId = v[0].parse().unwrap();
        let pos: u64 = v[2].parse().unwrap();
        assert_eq!(
            found.get(&t).and_then(|k| k.get(v[1])),
            Some(&pos),
            "lost: {l}"
        );
    }
    let mut now = String::new();
    for (t, keys) in &found {
        for (k, p) in keys {
            now.push_str(&format!("{t} {k} {p}\n"));
        }
    }
    std::fs::write(&file, now).unwrap();
    if let Ok(acked) = std::env::var("MUSUBI_PL_ACKED") {
        for l in std::fs::read_to_string(acked).unwrap().lines() {
            let v: Vec<&str> = l.rsplit(" ... ").next().unwrap().split(' ').collect();
            let ["acked", t, k, p] = v[..] else {
                continue;
            };
            let t: TenantId = t.parse().unwrap();
            let p: u64 = p.parse().unwrap();
            assert_eq!(
                found.get(&t).and_then(|m| m.get(k)),
                Some(&p),
                "acknowledged {l}"
            );
        }
    }
}

/// H1 of `scripts/powerloss/dm-log-writes.sh`, a no-op unless
/// `MUSUBI_PL_REPEAT=<file>` is set: the client after the kill. The file is
/// the killed [`powerloss_child`]'s output; every key it tried without an
/// answer is repeated with the same key on the node at `MUSUBI_PL_DIR`, as
/// `powerloss` does after a `kill` round, and each answer is printed as
/// `acked`, with a line `repeat <tenant> <key> new|duplicate` (`duplicate`:
/// the start found it in the tail). Then `musubi-pl: repeated N` on stderr, and the child waits for
/// its `kill -9` (the power loss), so nothing after the answers syncs.
#[test]
#[ignore = "a step of scripts/powerloss/dm-log-writes.sh"]
fn powerloss_repeat_child() {
    let Ok(file) = std::env::var("MUSUBI_PL_REPEAT") else {
        return;
    };
    let mut tried: Vec<(TenantId, String)> = vec![];
    let mut got: HashSet<(TenantId, String)> = HashSet::new();
    for l in std::fs::read_to_string(file).unwrap().lines() {
        let v: Vec<&str> = l.rsplit(" ... ").next().unwrap().split(' ').collect();
        match v[..] {
            ["try", t, k] => tried.push((t.parse().unwrap(), k.into())),
            ["acked", t, k, _] => {
                got.insert((t.parse().unwrap(), k.into()));
            }
            _ => {}
        }
    }
    tried.retain(|tk| !got.contains(tk));
    // A kill after `write` leaves at least the written batch unanswered.
    assert!(!tried.is_empty(), "nothing to repeat");
    let a = open(Path::new(&env("MUSUBI_PL_DIR"))).unwrap();
    for (t, key) in &tried {
        let (pos, new) = put(&a, *t, key).unwrap();
        println!("acked {t} {key} {}", pos.0);
        println!("repeat {t} {key} {}", if new { "new" } else { "duplicate" });
    }
    eprintln!("musubi-pl: repeated {}", tried.len());
    loop {
        std::thread::park();
    }
}

/// The workload; a no-op unless `MUSUBI_PL_DIR` is set (`powerloss` runs it).
/// Prints a line for every acknowledged command.
#[test]
#[ignore = "the child of powerloss"]
fn powerloss_child() {
    let Ok(dir) = std::env::var("MUSUBI_PL_DIR") else {
        return;
    };
    let round = std::env::var("MUSUBI_PL_ROUND").unwrap();
    let dir = PathBuf::from(dir);
    let a = open(&dir).unwrap();
    let s = SqliteStorage::new(&dir, TENANTS as usize).unwrap();
    s.set_outbox_writer(a.outbox_writer());
    let at: Timestamp = NOW.parse().unwrap();
    std::thread::scope(|sc| {
        for th in 0..THREADS {
            let (a, s, round) = (&a, &s, &round);
            sc.spawn(move || {
                let ts: Vec<TenantId> = (0..TENANTS / THREADS)
                    .map(|j| tenant(th + j * THREADS))
                    .collect();
                let mut tns: Vec<SqliteTenant> = ts.iter().map(|&t| s.open(t).unwrap()).collect();
                for seq in 0..PER_THREAD {
                    let i = seq as usize % ts.len();
                    let t = ts[i];
                    let key = format!("{round}-{th}-{seq}");
                    println!("try {t} {key}");
                    let (pos, new) = put(a, t, &key).unwrap();
                    assert!(new);
                    println!("acked {t} {key} {}", pos.0);
                    for p in project_all(&mut tns[i]) {
                        let sent = SentBody {
                            mutation: p,
                            placement: PL1,
                            at,
                            write: None,
                        };
                        submit(a, t, CmdKind::Sent, sent.encode().unwrap());
                        println!("sent {t} {}", p.0);
                        if p.0 % 2 == 0 {
                            let o = OutcomeBody {
                                mutation: p,
                                placement: PL1,
                                state: DeliveryState::Synced,
                                outcome: None,
                            };
                            submit(a, t, CmdKind::Outcome, o.encode().unwrap());
                            println!("synced {t} {}", p.0);
                        }
                    }
                }
            });
        }
    });
}

/// `musubi-syncd backup` and `restore` (plan 3.5), a no-op unless
/// `MUSUBI_PL_RESTORE` is set. The first run backs the node up to `backup`
/// and moves it aside to `old`, keeping its log in the node. Then
/// [`datadir::restore`], the restore of `musubi-syncd`, fills the node from
/// the backup; a run after an interrupted one is the operator's rerun. The
/// power loss in between leaves of the backup only what it synced.
/// Prints `restored R` once it returns.
#[test]
#[ignore = "the child of powerloss"]
fn powerloss_restore_child() {
    let Ok(node) = std::env::var("MUSUBI_PL_RESTORE") else {
        return;
    };
    let node = Path::new(&node);
    let backup = node.with_file_name("backup");
    let log = node.join("accept-log");
    let sync = |d: &Path| std::fs::File::open(d).unwrap().sync_all().unwrap();
    let old = node.with_file_name("old");
    if !backup.exists() {
        let partial = node.with_file_name("backup.partial");
        if partial.exists() {
            std::fs::remove_dir_all(&partial).unwrap();
        }
        let storage = SqliteStorage::new(node, TENANTS as usize).unwrap();
        let copied = backup::copy(node, &storage, &backup).unwrap();
        let (_, head) = log_head(&log).unwrap().expect("the node's log");
        assert_eq!(copied.finish(head.0).unwrap(), TENANTS as usize);
    }
    if !old.exists() {
        std::fs::rename(node, &old).unwrap();
        sync(node.parent().unwrap());
    }
    if !node.exists() {
        std::fs::create_dir(node).unwrap();
        sync(node.parent().unwrap());
    }
    if old.join("accept-log").exists() {
        std::fs::rename(old.join("accept-log"), &log).unwrap();
        sync(&old);
        sync(node);
    }
    let done = datadir::restore(
        node,
        &node.join("musubi.lock"),
        &backup,
        &log,
        false,
        NOW.parse().unwrap(),
    )
    .unwrap();
    // Every round ends with everything applied: the restore loses no key.
    assert!(done.marker.lost.is_empty());
    println!("restored {}", done.marker.r.0);
}

/// Runs [`powerloss_restore_child`] to its end; returns `R`.
fn rerun_restore(exe: &Path, node: &Path) -> u64 {
    let out = Command::new(exe)
        .args([
            "powerloss_restore_child",
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_PL_RESTORE", node)
        .env_remove("MUSUBI_CRASH_AT")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the restore failed: {out:?}");
    stdout
        .lines()
        .find_map(|l| l.rsplit(" ... ").next()?.strip_prefix("restored "))
        .unwrap_or_else(|| panic!("no `restored` in {stdout}"))
        .parse()
        .unwrap()
}

/// A line of the child: an acknowledged command, its crash point, or the end.
enum Line {
    Try(TenantId, String),
    Acked(TenantId, String, u64),
    Restored(u64),
    Sent(TenantId, u64),
    Synced(TenantId, u64),
    Point,
    Eof,
}

/// Everything acknowledged so far.
#[derive(Default)]
struct Acked {
    accepts: Vec<(TenantId, String, u64)>,
    sent: HashSet<(TenantId, u64)>,
    synced: HashSet<(TenantId, u64)>,
}

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set: run scripts/powerloss/run.sh"))
}

#[derive(Debug, Clone, Copy)]
enum Mode {
    Clear(&'static str, u64),
    Acks(u64),
    Kill(&'static str, u64),
    Torn {
        occurrence: u64,
        persist: &'static str,
    },
    /// The restore, killed at a crash point of [`datadir::restore`] or (`None`)
    /// after it returned, then the power loss.
    Restore(Option<(&'static str, u64)>),
}

#[test]
#[ignore = "needs LazyFS: scripts/powerloss/run.sh"]
fn powerloss() {
    let bin = PathBuf::from(env("MUSUBI_LAZYFS"));
    let work = PathBuf::from(env("MUSUBI_PL_WORK"));
    let rounds: u64 = env("MUSUBI_PL_ROUNDS").parse().unwrap();
    assert!(rounds > 0);
    assert!(
        std::fs::read_dir(&work).unwrap().next().is_none(),
        "{} is not empty",
        work.display()
    );
    let mut rng = std::env::var("MUSUBI_PL_SEED")
        .map(|s| s.parse().unwrap())
        .unwrap_or(Timestamp::now().as_nanosecond() as u64)
        | 1;
    println!("powerloss: seed {rng}");
    let mut rand = |n: u64| {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (rng >> 33) % n
    };

    let mut lazy = Lazy::new(bin, work.clone());
    // The node is set up on the backing directory: durable before any fault.
    setup(&lazy.root().join("node"));
    setup(&lazy.root().join("prune"));
    lazy.mount("");
    let node = lazy.mnt().join("node");

    let exe = std::env::current_exe().unwrap();
    let pruned = lazy.mnt().join("prune");
    check_pruned_key(&exe, &mut lazy, &pruned);
    check_repeated_barrier(&mut lazy, &pruned);
    check_folded_wal(&mut lazy, &pruned);
    let mut acked = Acked::default();
    let mut head = 0u64;
    let mut modes: BTreeMap<&str, u64> = BTreeMap::new();
    let mut points: BTreeMap<&str, u64> = BTreeMap::new();
    let mut tails: BTreeMap<String, u64> = BTreeMap::new();
    // The restore markers: control.db's, then every outbox's.
    let mut markers = vec![0; TENANTS as usize + 1];
    let mut h1 = 0u64;
    let mut hung_rounds = 0u64;
    for round in 0..rounds {
        let (n, k) = POINTS[rand(POINTS.len() as u64) as usize];
        let k = 1 + rand(k);
        let mode = match rand(20) {
            0..7 => Mode::Clear(n, k),
            7..10 => Mode::Acks(1 + rand(200)),
            // Half of them H1: after `write`, before `fdatasync`.
            10..12 => Mode::Kill(n, k),
            12..14 => Mode::Kill("acceptlog-after-write", 1 + rand(80)),
            // Half of the restores finish.
            14 => Mode::Restore(match rand(2) {
                0 => None,
                _ => match rand(TENANTS as u64 + 3) {
                    0 => Some(("restore-flagged", 1)),
                    1 => Some(("restore-marked", 1)),
                    k if k <= TENANTS as u64 + 1 => Some(("restore-tenant", k - 1)),
                    _ => Some(("restore-control", 1)),
                },
            }),
            _ => Mode::Torn {
                occurrence: 1 + rand(24),
                persist: ["[1]", "[2]", "[3]", "[1,2]", "[1,3]", "[2,3]"][rand(6) as usize],
            },
        };
        if let Mode::Torn {
            occurrence,
            persist,
        } = mode
        {
            // The child's first segment: recovery of the last start left an
            // empty segment at `head + 1`, which the child's start replaces.
            let seg = lazy
                .root()
                .join(format!("node/accept-log/seg-{:020}.log", head + 1));
            lazy.unmount(false);
            lazy.mount(&format!(
                "[[injection]]\ntype=\"torn-op\"\nfile=\"{}\"\noccurrence={occurrence}\nparts=3\npersist={persist}\n",
                seg.display()
            ));
        }

        let mut c = Command::new(&exe);
        if let Mode::Restore(_) = mode {
            c.args([
                "powerloss_restore_child",
                "--ignored",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MUSUBI_PL_RESTORE", &node);
        } else {
            c.args([
                "powerloss_child",
                "--ignored",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MUSUBI_PL_DIR", &node)
            .env("MUSUBI_PL_ROUND", round.to_string());
        }
        c.env_remove("MUSUBI_CRASH_AT")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let point = match mode {
            Mode::Clear(n, k) | Mode::Kill(n, k) | Mode::Restore(Some((n, k))) => {
                c.env("MUSUBI_CRASH_AT", format!("{n}:{k}"));
                Some(n)
            }
            _ => None,
        };
        let mut child = c.spawn().unwrap();
        let (tx, rx) = mpsc::channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        let tx_out = tx.clone();
        let r_out = std::thread::spawn(move || {
            for l in out.lines() {
                let l = l.unwrap();
                // libtest's `test <name> ... ` precedes the first line.
                let v: Vec<&str> = l.rsplit(" ... ").next().unwrap().split(' ').collect();
                let m = match v[..] {
                    ["try", t, k] => Line::Try(t.parse().unwrap(), k.into()),
                    ["acked", t, k, p] => {
                        Line::Acked(t.parse().unwrap(), k.into(), p.parse().unwrap())
                    }
                    ["restored", r] => Line::Restored(r.parse().unwrap()),
                    ["sent", t, p] => Line::Sent(t.parse().unwrap(), p.parse().unwrap()),
                    ["synced", t, p] => Line::Synced(t.parse().unwrap(), p.parse().unwrap()),
                    _ => continue,
                };
                let _ = tx_out.send(m);
            }
            let _ = tx_out.send(Line::Eof);
        });
        let err = BufReader::new(child.stderr.take().unwrap());
        let want = point.map(|n| format!("musubi-crashpoint: {n}"));
        let r_err = std::thread::spawn(move || {
            let mut tail = vec![];
            for l in err.lines() {
                let l = l.unwrap();
                if Some(&l) == want.as_ref() {
                    let _ = tx.send(Line::Point);
                }
                tail.push(l);
                if tail.len() > 40 {
                    tail.remove(0);
                }
            }
            tail
        });

        let mut lines = vec![];
        let mut n_acks = 0;
        let mut hung = false;
        loop {
            // The timeout only notices a stall; a stall LazyFS did not cause fails.
            let l = match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(l) => l,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !lazy.hung() {
                        let _ = child.kill();
                        panic!("round {round}: {mode:?}: the child stalled");
                    }
                    // Before the child: its threads wait on the hung mount.
                    lazy.kill();
                    hung = true;
                    break;
                }
                Err(e) => panic!("{e}"),
            };
            let stop = match (&l, mode) {
                (Line::Point, _) => true,
                (Line::Acked(..), Mode::Acks(n)) => {
                    n_acks += 1;
                    n_acks >= n
                }
                (Line::Restored(_), Mode::Restore(_)) => true,
                (Line::Eof, Mode::Torn { .. }) => true,
                (Line::Eof, _) => {
                    let _ = child.wait();
                    let tail = r_err.join().unwrap();
                    panic!(
                        "round {round}: {mode:?}: the child ended before its stop:\n{}",
                        tail.join("\n")
                    );
                }
                _ => false,
            };
            lines.push(l);
            if stop {
                break;
            }
        }
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        r_out.join().unwrap();
        let err_tail = r_err.join().unwrap();
        lines.extend(rx.try_iter());
        let mut new = vec![];
        let mut tried = vec![];
        let mut r = None;
        for l in lines {
            match l {
                Line::Try(t, k) => tried.push((t, k)),
                Line::Acked(t, k, p) => new.push((t, k, p)),
                Line::Restored(p) => r = Some(p),
                Line::Sent(t, p) => {
                    acked.sent.insert((t, p));
                }
                Line::Synced(t, p) => {
                    acked.synced.insert((t, p));
                }
                Line::Point | Line::Eof => {}
            }
        }
        let name = match mode {
            _ if hung => {
                hung_rounds += 1;
                lazy.mount("");
                "hung"
            }
            Mode::Clear(n, _) => {
                lazy.clear_cache();
                *points.entry(n).or_default() += 1;
                "clear"
            }
            Mode::Acks(_) => {
                lazy.clear_cache();
                "acks"
            }
            Mode::Kill(n, _) => {
                *points.entry(n).or_default() += 1;
                "kill"
            }
            Mode::Restore(at) => {
                lazy.clear_cache();
                if at.is_some() {
                    "restore-interrupted"
                } else {
                    "restore"
                }
            }
            Mode::Torn { .. } => {
                assert!(
                    lazy.crashed(),
                    "round {round}: {mode:?}: the torn write never happened:\n{}",
                    err_tail.join("\n")
                );
                lazy.unmount(true);
                lazy.mount("");
                "torn"
            }
        };
        *modes.entry(name).or_default() += 1;
        acked.accepts.extend(new.iter().cloned());

        let what = format!("round {round} {mode:?}");
        if let Mode::Restore(_) = mode {
            let r = match r {
                Some(r) => r,
                None => {
                    // Stopped at a crash point after `restore-in-progress`
                    // was synced (a hung round: anywhere): no start.
                    if !hung {
                        let e = datadir::check_start(&node, &node.join("accept-log")).err();
                        assert!(
                            matches!(e, Some(StartRefused::RestoreInterrupted(_))),
                            "{what}: the start after an interrupted restore: {e:?}"
                        );
                    }
                    let r = rerun_restore(&exe, &node);
                    lazy.clear_cache();
                    r
                }
            };
            markers = check_markers(&node, &what, r);
        }
        // H1: the client repeats what it got no answer for after the kill.
        let retry: Vec<(TenantId, String)> = match mode {
            Mode::Kill(..) => {
                let got: HashSet<(TenantId, &str)> =
                    new.iter().map(|(t, k, _)| (*t, k.as_str())).collect();
                tried
                    .into_iter()
                    .filter(|(t, k)| !got.contains(&(*t, k.as_str())))
                    .collect()
            }
            _ => vec![],
        };
        let (h, tail, repeated) = verify(&node, &what, &new, &retry, &acked);
        if let Mode::Restore(_) = mode {
            // Gone for good before the next restore looks for it.
            for d in ["backup", "old"] {
                std::fs::remove_dir_all(node.with_file_name(d)).unwrap();
            }
            std::fs::File::open(lazy.mnt()).unwrap().sync_all().unwrap();
        }
        head = h;
        *tails.entry(format!("{name}/{tail:?}")).or_default() += 1;
        if let Mode::Kill(..) = mode {
            // Then the power loss: every answer of the repeat survives.
            acked.accepts.extend(repeated.iter().cloned());
            h1 += repeated.len() as u64;
            lazy.clear_cache();
            let (h, tail, _) = verify(&node, &format!("{what} H1"), &[], &[], &acked);
            head = h;
            *tails.entry(format!("h1/{tail:?}")).or_default() += 1;
        }
        println!(
            "round {round} {name}: {} new accepts, head {head}, tail {tail:?}",
            new.len()
        );
    }
    drop(lazy);
    println!("powerloss: modes {modes:?}");
    println!("powerloss: points {points:?}");
    assert!(
        hung_rounds * 100 <= rounds * MAX_HUNG_PERCENT,
        "powerloss: {hung_rounds} of {rounds} rounds hung"
    );
    assert!(
        points.values().sum::<u64>() > 0,
        "powerloss: no round reached its crash point"
    );
    println!(
        "powerloss: ok rounds={rounds} hung={hung_rounds} accepts={} sent={} synced={}",
        acked.accepts.len(),
        acked.sent.len(),
        acked.synced.len()
    );
    println!("powerloss: tails {tails:?}");
    println!("powerloss: h1 repeats={h1} restore markers {markers:?}");
}
