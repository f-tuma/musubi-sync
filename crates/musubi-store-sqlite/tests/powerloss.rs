//! Power loss on LazyFS (docs/plan/phase3.md chapter 9, K2).
//!
//! A child runs the accept workload on a LazyFS mount: 16 tenants, `Accept`,
//! the applier, projection steps 1 and 2, `Sent` and `Outcome` of the
//! delivery, with rotation. With `MUSUBI_PL_DERIVED` set, step 1 also adds a
//! delivery the `Accept` did not have and `Sent`/`Outcome` go to that one:
//! phase 5's derived deliveries (risk R10), which phase 3 never creates. Each
//! round stops the child at a protocol point and then:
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
//! starts found.
//!
//! Run by `scripts/powerloss/run.sh`, which builds LazyFS. `powerloss` is
//! ignored and fails without its environment: a run that did not happen
//! never passes.

#![cfg(feature = "crash-points")]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
    AcceptLogError, Accepted, Acceptor, AcceptorOptions, Event, Restore, TailState, restore_log,
};
use musubi_store_sqlite::outbox::Outbox;
use musubi_store_sqlite::{SqliteControl, SqliteStorage, SqliteTenant};

const TENANTS: u128 = 16;
const THREADS: u128 = 4;
/// Accepts per child thread; a child that gets this far was never stopped.
const PER_THREAD: u64 = 5000;
/// Every mutation's placement in its `Accept`.
const PL1: PlacementId = PlacementId::from_u128(1);
/// A placement only projection step 1 adds: its delivery is not in the log.
const PL2: PlacementId = PlacementId::from_u128(2);

/// `MUSUBI_PL_DERIVED`: step 1 derives deliveries to `PL2` (risk R10).
fn derived() -> bool {
    std::env::var_os("MUSUBI_PL_DERIVED").is_some()
}

/// The placement of the deliveries `Sent` and `Outcome` move.
fn sent_to() -> PlacementId {
    if derived() { PL2 } else { PL1 }
}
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
    o
}

fn open(dir: &Path) -> Result<Acceptor, AcceptLogError> {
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
    let t = a.log().unwrap().submit(Cmd { tenant, kind, body }).unwrap();
    t.wait().unwrap();
}

/// Projects everything above the watermark, as the tenant writer does: step 1
/// through the applier (to `PL1`, and `PL2` if [`derived`]), then step 2. Returns
/// the positions projected.
fn project_all(tn: &mut SqliteTenant) -> Vec<Pos> {
    let from = tn.projection().unwrap().projected;
    let ms = tn.unprojected(from, 1000).unwrap();
    let pos: Vec<Pos> = ms.iter().map(|m| m.pos).collect();
    let Some(&last) = pos.last() else {
        return pos;
    };
    let d: Vec<DeliveryWrite> = pos
        .iter()
        .flat_map(|&mutation| {
            let pl: &[PlacementId] = if derived() { &[PL1, PL2] } else { &[PL1] };
            pl.iter().map(move |&placement| DeliveryWrite {
                mutation,
                placement,
                remote_key: None,
            })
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

/// The workload; a no-op unless `MUSUBI_PL_DIR` is set (`powerloss` runs it).
/// Prints a line for every acknowledged command.
#[test]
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
                            placement: sent_to(),
                            at,
                            write: None,
                        };
                        submit(a, t, CmdKind::Sent, sent.encode().unwrap());
                        println!("sent {t} {}", p.0);
                        if p.0 % 2 == 0 {
                            let o = OutcomeBody {
                                mutation: p,
                                placement: sent_to(),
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

/// `musubi-syncd restore` of a backup equal to the node (plan 3.5), a no-op
/// unless `MUSUBI_PL_RESTORE` is set: the marker from the log, every outbox
/// marked, then control.db. Prints `restore R`, `marked <tenant>` and
/// `restored` as each step returns.
// shortcut: marks the outboxes in place, without copying a backup over them; the copy is musubi-syncd's (K7 crash test).
#[test]
fn powerloss_restore_child() {
    let Ok(node) = std::env::var("MUSUBI_PL_RESTORE") else {
        return;
    };
    let node = Path::new(&node);
    let path = |t: TenantId| node.join("tenants").join(t.to_string()).join("outbox.db");
    let applied = (0..TENANTS)
        .map(|i| {
            (
                tenant(i),
                Outbox::read_meta(&path(tenant(i))).unwrap().applied,
            )
        })
        .collect();
    let now: Timestamp = NOW.parse().unwrap();
    let m = restore_log(&Restore {
        dir: node.join("accept-log"),
        backup_log_head: 0,
        applied,
        discard_log: false,
        now,
    })
    .unwrap();
    // Every round ends with everything applied: the restore loses no key.
    assert!(m.lost.is_empty());
    println!("restore {}", m.r.0);
    for i in 0..TENANTS {
        Outbox::mark_restored(&path(tenant(i)), m.r, &[], now).unwrap();
        println!("marked {}", tenant(i));
    }
    SqliteControl::open(&node.join("control.db"))
        .unwrap()
        .set_restore_marker(m.r.0, m.log_id)
        .unwrap();
    println!("restored");
}

/// A LazyFS mount of `<work>/root` at `<work>/mnt`, driven through its fifos.
struct Lazy {
    bin: PathBuf,
    work: PathBuf,
    faults: File,
    done: mpsc::Receiver<String>,
    proc: Option<Child>,
}

impl Lazy {
    fn new(bin: PathBuf, work: PathBuf) -> Lazy {
        for d in ["root", "mnt"] {
            std::fs::create_dir(work.join(d)).unwrap();
        }
        for f in ["faults", "done"] {
            let st = Command::new("mkfifo").arg(work.join(f)).status().unwrap();
            assert!(st.success(), "mkfifo");
        }
        // Read-write, so neither side blocks in open and no reader sees EOF.
        let rw = |f: &str| {
            File::options()
                .read(true)
                .write(true)
                .open(work.join(f))
                .unwrap()
        };
        let (faults, done_f) = (rw("faults"), rw("done"));
        let (tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(done_f).lines() {
                if tx.send(l.unwrap()).is_err() {
                    break;
                }
            }
        });
        Lazy {
            bin,
            work,
            faults,
            done,
            proc: None,
        }
    }

    fn root(&self) -> PathBuf {
        self.work.join("root")
    }

    fn mnt(&self) -> PathBuf {
        self.work.join("mnt")
    }

    /// Mounts, with an optional `[[injection]]` table; returns once the fault
    /// worker answered (it starts in the FUSE `init`: the mount is up).
    fn mount(&mut self, injection: &str) {
        let w = &self.work;
        let cfg = format!(
            "[faults]\nfifo_path=\"{}\"\nfifo_path_completed=\"{}\"\n\
             [cache]\napply_eviction=false\n[cache.simple]\ncustom_size=\"128mb\"\nblocks_per_page=1\n\
             [filesystem]\nlog_all_operations=false\nlogfile=\"{}\"\n{injection}",
            w.join("faults").display(),
            w.join("done").display(),
            w.join("lazyfs.log").display()
        );
        std::fs::write(w.join("lazyfs.toml"), cfg).unwrap();
        let out = File::options()
            .create(true)
            .append(true)
            .open(w.join("lazyfs.out"))
            .unwrap();
        let p = Command::new(&self.bin)
            .arg(self.mnt())
            .arg("--config-path")
            .arg(w.join("lazyfs.toml"))
            .args(["-o", "modules=subdir", "-o"])
            .arg(format!("subdir={}", self.root().display()))
            .arg("-f")
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        self.proc = Some(p);
        self.clear_cache();
    }

    /// `lazyfs::clear-cache`: everything not synced is gone once it returns.
    fn clear_cache(&mut self) {
        self.faults.write_all(b"lazyfs::clear-cache\n").unwrap();
        loop {
            // The timeout only notices a LazyFS that died instead of answering.
            match self.done.recv_timeout(Duration::from_millis(200)) {
                Ok(l) => {
                    assert_eq!(l, "finished::clear-cache");
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(st) = self.proc.as_mut().unwrap().try_wait().unwrap() {
                        panic!("lazyfs exited ({st}), see {}", self.work.display());
                    }
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    fn unmount(&mut self, lazy: bool) {
        let st = Command::new("fusermount3")
            .arg(if lazy { "-uz" } else { "-u" })
            .arg(self.mnt())
            .status()
            .unwrap();
        assert!(st.success(), "fusermount3");
        self.proc.take().unwrap().wait().unwrap();
    }

    /// Whether LazyFS stopped answering: a `stat` on the mount does not return
    /// within 10 s. A child that stalls on its own leaves `stat` working.
    // shortcut: a timeout detects LazyFS hanging (seen once in 600 rounds, every thread in futex_wait during a burst of sparse writes); a fixed LazyFS replaces it.
    fn hung(&self) -> bool {
        let (tx, rx) = mpsc::channel();
        let p = self.mnt().join("node");
        std::thread::spawn(move || {
            let _ = std::fs::metadata(p);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(10)).is_err()
    }

    /// Kills a hung LazyFS: its cache is gone, as in a power loss.
    fn kill(&mut self) {
        let mut p = self.proc.take().unwrap();
        p.kill().unwrap();
        p.wait().unwrap();
        let st = Command::new("fusermount3")
            .arg("-uz")
            .arg(self.mnt())
            .status()
            .unwrap();
        assert!(st.success(), "fusermount3");
    }

    /// LazyFS died (a `torn-op` fault fired): the mount answers ENOTCONN.
    fn crashed(&self) -> bool {
        matches!(
            std::fs::metadata(self.mnt()),
            Err(e) if matches!(e.kind(), ErrorKind::NotConnected | ErrorKind::ConnectionAborted)
        )
    }
}

impl Drop for Lazy {
    fn drop(&mut self) {
        if self.proc.is_some() {
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(self.mnt())
                .status();
            if let Some(mut p) = self.proc.take() {
                let _ = p.kill();
                let _ = p.wait();
            }
        }
    }
}

/// A line of the child: an acknowledged command, its crash point, or the end.
enum Line {
    Try(TenantId, String),
    Acked(TenantId, String, u64),
    Restore(u64),
    Marked(TenantId),
    Restored,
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
    /// The restore, killed after this many outboxes are marked (`TENANTS + 1`:
    /// after control.db), then the power loss.
    Restore(u64),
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
    lazy.mount("");
    let node = lazy.mnt().join("node");

    let exe = std::env::current_exe().unwrap();
    let mut acked = Acked::default();
    let mut head = 0u64;
    let mut modes: BTreeMap<&str, u64> = BTreeMap::new();
    let mut points: BTreeMap<&str, u64> = BTreeMap::new();
    let mut tails: BTreeMap<String, u64> = BTreeMap::new();
    // The restore markers: control.db's, then every outbox's.
    let mut markers = vec![0; TENANTS as usize + 1];
    let mut h1 = 0u64;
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
                0 => TENANTS as u64 + 1,
                _ => rand(TENANTS as u64 + 1),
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
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MUSUBI_PL_RESTORE", &node);
        } else {
            c.args([
                "powerloss_child",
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
            Mode::Clear(n, k) | Mode::Kill(n, k) => {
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
                    ["restore", r] => Line::Restore(r.parse().unwrap()),
                    ["marked", t] => Line::Marked(t.parse().unwrap()),
                    ["restored"] => Line::Restored,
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
        let mut marked = 0;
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
                (Line::Restore(_), Mode::Restore(0)) => true,
                (Line::Marked(_), Mode::Restore(n)) => {
                    marked += 1;
                    marked >= n
                }
                (Line::Restored, Mode::Restore(_)) => true,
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
        let (mut r, mut marked, mut restored) = (None, HashSet::new(), false);
        for l in lines {
            match l {
                Line::Try(t, k) => tried.push((t, k)),
                Line::Acked(t, k, p) => new.push((t, k, p)),
                Line::Restore(p) => r = Some(p),
                Line::Marked(t) => {
                    marked.insert(t);
                }
                Line::Restored => restored = true,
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
            Mode::Restore(_) => {
                lazy.clear_cache();
                "restore"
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
            markers = check_markers(&node, &what, &markers, r, &marked, restored);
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
    println!(
        "powerloss: ok rounds={rounds} accepts={} sent={} synced={}",
        acked.accepts.len(),
        acked.sent.len(),
        acked.synced.len()
    );
    println!("powerloss: modes {modes:?}");
    println!("powerloss: tails {tails:?}");
    println!("powerloss: points {points:?}");
    println!("powerloss: h1 repeats={h1} restore markers {markers:?}");
}

/// After a restore and the power loss: every marker a step reported done is
/// `R`, every other one `R` or what it was (a marker is never torn). Returns
/// the markers now.
fn check_markers(
    node: &Path,
    what: &str,
    before: &[u64],
    r: Option<u64>,
    marked: &HashSet<TenantId>,
    restored: bool,
) -> Vec<u64> {
    let control = SqliteControl::open(&node.join("control.db")).unwrap();
    let mut now = vec![control.accept_log().unwrap().1];
    drop(control);
    for i in 0..TENANTS {
        let p = node
            .join("tenants")
            .join(tenant(i).to_string())
            .join("outbox.db");
        now.push(Outbox::read_meta(&p).unwrap().restored_at_pos);
    }
    let done = |i: usize| i == 0 && restored || i > 0 && marked.contains(&tenant(i as u128 - 1));
    for (i, (&b, &n)) in before.iter().zip(&now).enumerate() {
        if done(i) {
            assert_eq!(Some(n), r, "{what}: marker {i} of a finished step");
        } else {
            assert!(
                n == b || Some(n) == r,
                "{what}: marker {i} is {n}, was {b}, R {r:?}"
            );
        }
    }
    now
}

/// Starts the node on what the power loss left and checks it: the start does
/// not stop, every acknowledged command is in, once, and everything projects.
/// Returns the log head and the tail recovery found.
fn verify(
    node: &Path,
    what: &str,
    new: &[(TenantId, String, u64)],
    retry: &[(TenantId, String)],
    acked: &Acked,
) -> (u64, TailState, Vec<(TenantId, String, u64)>) {
    let a = open(node).unwrap_or_else(|e| panic!("{what}: the start stopped: {e}"));
    let ev = a.log().unwrap().events();
    let tail = ev
        .iter()
        .find_map(|e| match e {
            Event::Tail(t) => Some(*t),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{what}: no tail event in {ev:?}"));
    let head = a.log().unwrap().acked().0;
    for (t, key, pos) in new {
        let got = put(&a, *t, key).unwrap_or_else(|e| panic!("{what}: {t} {key}: {e}"));
        assert_eq!(got, (Pos(*pos), false), "{what}: {t} {key}");
    }
    let repeated: Vec<(TenantId, String, u64)> = retry
        .iter()
        .map(|(t, key)| {
            let (p, _) = put(&a, *t, key).unwrap_or_else(|e| panic!("{what}: {t} {key}: {e}"));
            (*t, key.clone(), p.0)
        })
        .collect();
    let s = SqliteStorage::new(node, TENANTS as usize).unwrap();
    s.set_outbox_writer(a.outbox_writer());
    for i in 0..TENANTS {
        let mut tn = s.open(tenant(i)).unwrap();
        let st = tn.projection().unwrap();
        assert!(st.projected <= st.applied, "{what}: {}: {st:?}", tenant(i));
        project_all(&mut tn);
        let st = tn.projection().unwrap();
        let rest = tn.unprojected(st.projected, 1).unwrap();
        assert!(rest.is_empty(), "{what}: {} not projected", tenant(i));
    }
    drop(s);
    a.close().unwrap();

    let keys = mutations(node, what);
    for i in 0..TENANTS {
        let t = tenant(i);
        let c = outbox(node, t);
        let unmatched: i64 = c
            .query_row(
                "SELECT count(*) FROM mutations m WHERE (SELECT count(*) FROM deliveries d
                   WHERE d.mutation = m.pos) <> ?1",
                [if derived() { 2 } else { 1 }],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            unmatched, 0,
            "{what}: {t}: a mutation without its deliveries"
        );
        let states: HashMap<i64, String> = c
            .prepare("SELECT mutation, state FROM deliveries WHERE placement = ?1")
            .unwrap()
            .query_map([sent_to().to_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for &(st, p) in &acked.sent {
            if st != t {
                continue;
            }
            let s = states.get(&(p as i64)).map(String::as_str);
            let want: &[&str] = if acked.synced.contains(&(t, p)) {
                &["synced"]
            } else {
                &["sent", "synced"]
            };
            assert!(
                want.contains(&s.unwrap_or("none")),
                "{what}: {t} delivery of {p}: {s:?}"
            );
        }
    }
    for (t, key, pos) in &acked.accepts {
        assert_eq!(
            keys.get(t).and_then(|k| k.get(key)),
            Some(pos),
            "{what}: acknowledged {t} {key} at {pos}"
        );
    }
    (head, tail, repeated)
}
