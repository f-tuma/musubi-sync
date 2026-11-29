//! Phase 3 entry condition (proposal 3.5 and 5.1): group commit for the outbox accept.
//!
//! The tenant's outbox writer takes the accept of a mutation and the delivery worker's "sent" and result writes as
//! commands. Modes:
//! - `direct`: one transaction with full fsync per command (the proposal without batching);
//! - `batch-<us>`: per-tenant group commit. The writer takes the first queued command, waits up to `<us>` µs for more
//!   (`batch` = `batch-0`: no wait, only what queued while its previous commit ran) and commits them all in one
//!   transaction with one fsync. The window is a design parameter that trades latency for fewer fsyncs, not a fix
//!   for an ordering problem: correctness does not depend on it;
//! - `log`: one shared accept log per process (`accept-log.db`, synchronous=FULL). Its writer commits the commands of
//!   all tenants that queued while its previous commit ran in one transaction, acks them, and hands them to the
//!   tenant's applier, which writes them into `outbox.db` with synchronous=NORMAL and the applied log position in the
//!   same transaction. After a power loss the outbox file may lag the log; it is replayed from the applied position;
//! - `filelog`: like `log`, but the shared log is a plain append-only file (`accept-log.log`, one line per command,
//!   `fdatasync` per batch) instead of SQLite: no WAL and no checkpoint on the ack path.
//!
//! In every mode a command is acked only after the transaction holding it committed with synchronous=FULL (or, in
//! `filelog`, after `fdatasync` of the log returned Ok): the writers assert the level after each commit, and `verify` checks every acked command in the files afterwards,
//! including per-tenant order (acked mutation ids increase in the order the client sent them).

use crate::sqlite::{self, OutboxWriter};
use rusqlite::{Connection, TransactionBehavior, params};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub enum Mode {
    Direct,
    Batch(Duration),
    Log,
    FileLog,
}

impl Mode {
    pub fn parse(s: &str) -> Mode {
        match s {
            "direct" => Mode::Direct,
            "log" => Mode::Log,
            "filelog" => Mode::FileLog,
            "batch" => Mode::Batch(Duration::ZERO),
            _ => match s.strip_prefix("batch-").and_then(|us| us.parse().ok()) {
                Some(us) => Mode::Batch(Duration::from_micros(us)),
                None => {
                    panic!("accept mode {s}: expected direct|batch|batch-<window us>|log|filelog")
                }
            },
        }
    }

    pub fn name(&self) -> String {
        match self {
            Mode::Direct => "direct".into(),
            Mode::Batch(w) => format!("batch-{}", w.as_micros()),
            Mode::Log => "log".into(),
            Mode::FileLog => "filelog".into(),
        }
    }

    fn shared(&self) -> bool {
        matches!(self, Mode::Log | Mode::FileLog)
    }
}

pub enum Cmd {
    Accept { entity: i64, idem: String },
    Sent(i64),
    Result(i64),
}

struct Req {
    tenant: usize,
    cmd: Cmd,
    ack: Sender<i64>,
}

#[derive(Default)]
struct Stats {
    commits: u64,
    cmds: u64,
    max_batch: usize,
    durable: bool,
}

/// The outbox writers of a set of tenants (and in mode `log` the shared accept log writer).
pub struct Node {
    mode: Mode,
    txs: Vec<Sender<Req>>,
    hs: Vec<JoinHandle<Stats>>,
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("accept-log.db")
}

fn file_log_path(log: &Path) -> PathBuf {
    log.with_extension("log")
}

/// Where the shared log writer makes a batch durable.
enum LogSink {
    Sqlite(Connection),
    /// File and the next log position. shortcut: starts at 1 on an empty file; a restart would read the last line.
    File(File, i64),
}

impl LogSink {
    /// Appends the batch durably and returns each command's log position.
    fn append(&mut self, batch: &[Req]) -> Vec<i64> {
        fn row(r: &Req) -> (i64, Option<i64>, Option<i64>, Option<&str>) {
            match &r.cmd {
                Cmd::Accept { entity, idem } => (0, None, Some(*entity), Some(idem.as_str())),
                Cmd::Sent(m) => (1, Some(*m), None, None),
                Cmd::Result(m) => (2, Some(*m), None, None),
            }
        }
        match self {
            LogSink::Sqlite(c) => {
                let tx = c
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .unwrap();
                let seqs = {
                    let mut ins = tx.prepare_cached("INSERT INTO log(tenant, kind, mutation, entity, idem) VALUES (?,?,?,?,?)").unwrap();
                    batch
                        .iter()
                        .map(|r| {
                            let (kind, m, e, idem) = row(r);
                            ins.execute(params![r.tenant as i64, kind, m, e, idem])
                                .unwrap();
                            tx.last_insert_rowid()
                        })
                        .collect()
                };
                tx.commit().unwrap();
                assert_full(c);
                seqs
            }
            LogSink::File(f, next) => {
                let mut buf = String::new();
                let seqs = batch
                    .iter()
                    .map(|r| {
                        let (kind, m, e, idem) = row(r);
                        let seq = *next;
                        *next += 1;
                        buf += &format!(
                            "{seq}\t{}\t{kind}\t{}\t{}\t{}\n",
                            r.tenant,
                            m.unwrap_or(0),
                            e.unwrap_or(0),
                            idem.unwrap_or("")
                        );
                        seq
                    })
                    .collect();
                f.write_all(buf.as_bytes()).unwrap();
                // fail closed: an fdatasync error aborts the process (panic = "abort") before any ack goes out.
                f.sync_data().expect("fdatasync of the accept log");
                seqs
            }
        }
    }
}

impl Node {
    /// `files`: (outbox file, tenant main file) per tenant; `log`: the shared accept log (mode `log` only).
    /// All files exist with their schema when this returns.
    pub fn start(mode: Mode, files: &[(PathBuf, PathBuf)], log: &Path) -> Node {
        match mode {
            Mode::Direct | Mode::Batch(_) => {
                let window = match mode {
                    Mode::Batch(w) => Some(w),
                    _ => None,
                };
                let (txs, hs) = files
                    .iter()
                    .map(|(o, m)| {
                        let (tx, rx) = channel();
                        let ow = OutboxWriter::new(o, m).unwrap();
                        (tx, std::thread::spawn(move || writer(rx, ow, window)))
                    })
                    .unzip();
                Node { mode, txs, hs }
            }
            Mode::Log | Mode::FileLog => {
                let (appliers, mut hs): (Vec<_>, Vec<_>) = files
                    .iter()
                    .map(|(o, m)| {
                        let (tx, rx) = channel();
                        let ow = OutboxWriter::new(o, m).unwrap();
                        // Durability comes from the shared log; the outbox file is replayed from it after a power loss.
                        ow.c.execute_batch("PRAGMA synchronous=NORMAL").unwrap();
                        (tx, std::thread::spawn(move || applier(rx, ow)))
                    })
                    .unzip();
                let sink = if matches!(mode, Mode::Log) {
                    let c = sqlite::open(log).unwrap();
                    c.execute_batch(
                        "PRAGMA synchronous=FULL;
                         CREATE TABLE IF NOT EXISTS log(
                           seq INTEGER PRIMARY KEY, tenant INTEGER NOT NULL, kind INTEGER NOT NULL, mutation INTEGER,
                           entity INTEGER, idem TEXT);",
                    )
                    .unwrap();
                    LogSink::Sqlite(c)
                } else {
                    let p = file_log_path(log);
                    let f = File::options()
                        .create_new(true)
                        .append(true)
                        .open(&p)
                        .unwrap();
                    // The new file's directory entry must be durable before the first ack.
                    File::open(p.parent().unwrap()).unwrap().sync_all().unwrap();
                    LogSink::File(f, 1)
                };
                let (tx, rx) = channel();
                hs.push(std::thread::spawn(move || log_writer(rx, sink, appliers)));
                Node {
                    mode,
                    txs: vec![tx],
                    hs,
                }
            }
        }
    }

    pub fn handle(&self, tenant: usize) -> Handle {
        let i = if self.mode.shared() { 0 } else { tenant };
        Handle {
            tx: self.txs[i].clone(),
            tenant,
        }
    }

    /// Waits until every writer has committed and applied all commands (all handles must be dropped first).
    /// Returns a summary of the durable commits for the result notes.
    pub fn finish(self) -> String {
        drop(self.txs);
        let st: Vec<Stats> = self
            .hs
            .into_iter()
            .map(|h| h.join().expect("outbox writer panicked"))
            .collect();
        let (mut commits, mut cmds, mut max, mut applies) = (0, 0, 0, 0);
        for s in &st {
            if s.durable {
                commits += s.commits;
                cmds += s.cmds;
                max = max.max(s.max_batch);
            } else {
                applies += s.commits;
            }
        }
        let mut out = format!(
            "{cmds} commands in {commits} fsync'd commits ({:.2}/commit, max {max})",
            cmds as f64 / commits as f64
        );
        if self.mode.shared() {
            out += &format!(", applied into outbox files in {applies} synchronous=NORMAL txns");
        }
        out
    }
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Req>,
    tenant: usize,
}

impl Handle {
    /// Sends a command and blocks until its writer acks it after the durable commit. Returns the mutation id.
    pub fn call(&self, cmd: Cmd) -> i64 {
        let (ack, r) = channel();
        self.tx
            .send(Req {
                tenant: self.tenant,
                cmd,
                ack,
            })
            .unwrap();
        r.recv()
            .expect("outbox writer dropped a command without acking it")
    }
}

fn assert_full(c: &Connection) {
    let level: i64 = c.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
    assert_eq!(
        level, 2,
        "a command is acked only after a synchronous=FULL commit"
    );
}

/// Next batch: the first command, then whatever arrives within `window`, then whatever is queued.
fn next_batch<T>(rx: &Receiver<T>, window: Duration) -> Option<Vec<T>> {
    let mut batch = vec![rx.recv().ok()?];
    let end = Instant::now() + window;
    while let Some(left) = end
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
    {
        match rx.recv_timeout(left) {
            Ok(r) => batch.push(r),
            Err(_) => break,
        }
    }
    batch.extend(rx.try_iter());
    Some(batch)
}

fn record(st: &mut Stats, n: usize) {
    st.commits += 1;
    st.cmds += n as u64;
    st.max_batch = st.max_batch.max(n);
}

/// Per-tenant outbox writer, `window` None: one command per transaction.
fn writer(rx: Receiver<Req>, mut ow: OutboxWriter, window: Option<Duration>) -> Stats {
    let mut st = Stats {
        durable: true,
        ..Default::default()
    };
    loop {
        let batch = match window {
            Some(w) => next_batch(&rx, w),
            None => rx.recv().ok().map(|r| vec![r]),
        };
        let Some(batch) = batch else { return st };
        let cmds: Vec<(Option<i64>, &Cmd)> = batch.iter().map(|r| (None, &r.cmd)).collect();
        let ids = ow.commit(&cmds, None).unwrap();
        assert_full(&ow.c);
        for (r, id) in batch.iter().zip(ids) {
            r.ack.send(id).unwrap();
        }
        record(&mut st, batch.len());
    }
}

/// The shared accept log: everything queued is made durable in one append (one fsync), then acked, then applied.
fn log_writer(rx: Receiver<Req>, mut sink: LogSink, appliers: Vec<Sender<(i64, Cmd)>>) -> Stats {
    let mut st = Stats {
        durable: true,
        ..Default::default()
    };
    while let Some(batch) = next_batch(&rx, Duration::ZERO) {
        let seqs = sink.append(&batch);
        record(&mut st, batch.len());
        for (r, seq) in batch.into_iter().zip(seqs) {
            // The log position is the mutation id: unique per tenant and increasing in the tenant's order.
            let id = match r.cmd {
                Cmd::Accept { .. } => seq,
                Cmd::Sent(m) | Cmd::Result(m) => m,
            };
            r.ack.send(id).unwrap();
            appliers[r.tenant].send((seq, r.cmd)).unwrap();
        }
    }
    st
}

/// Applies durable log entries of one tenant into its outbox file, with the applied log position in the same txn.
fn applier(rx: Receiver<(i64, Cmd)>, mut ow: OutboxWriter) -> Stats {
    let mut st = Stats::default();
    while let Some(batch) = next_batch(&rx, Duration::ZERO) {
        let cmds: Vec<(Option<i64>, &Cmd)> = batch.iter().map(|(seq, c)| (Some(*seq), c)).collect();
        ow.commit(&cmds, batch.last().map(|b| b.0)).unwrap();
        record(&mut st, batch.len());
    }
    st
}

/// One client of a tenant: an accept per arrival (an iterator evaluated after the previous ack is a closed loop,
/// a channel of enqueue instants an open loop). Latency is arrival -> ack. With `deliveries` a delivery worker writes
/// "sent" and then the result of every accepted mutation through the same writer, concurrently with the accepts.
/// `accepted(mutation id, entity)` runs after each ack. Returns the latencies and the acked mutation ids in order.
pub fn client(
    h: &Handle,
    arrivals: impl Iterator<Item = Instant>,
    entity: impl Fn(i64) -> i64,
    idem: impl Fn(i64) -> String,
    deliveries: bool,
    mut accepted: impl FnMut(i64, i64),
) -> (Vec<f64>, Vec<i64>) {
    std::thread::scope(|s| {
        let (dtx, drx) = channel::<i64>();
        if deliveries {
            let h = h.clone();
            s.spawn(move || {
                for m in drx {
                    assert_eq!(h.call(Cmd::Sent(m)), m);
                    assert_eq!(h.call(Cmd::Result(m)), m);
                }
            });
        }
        let (mut lat, mut acked) = (vec![], vec![]);
        for (k, enq) in arrivals.enumerate() {
            let k = k as i64;
            let mid = h.call(Cmd::Accept {
                entity: entity(k),
                idem: idem(k),
            });
            lat.push(crate::ms(enq));
            acked.push(mid);
            accepted(mid, entity(k));
            if deliveries {
                dtx.send(mid).unwrap();
            }
        }
        (lat, acked)
    })
}

/// After `Node::finish`: every acked accept is in the tenant's outbox file, in the order it was acked; with
/// deliveries every outbox row reached the result state; in mode `log` the applied position is the tenant's last
/// log entry.
pub fn verify(
    mode: Mode,
    outbox: &Path,
    log: &Path,
    tenant: usize,
    acked: &[i64],
    deliveries: bool,
) {
    assert!(
        acked.windows(2).all(|w| w[0] < w[1]),
        "per-tenant order: mutation ids increase in ack order"
    );
    let c = Connection::open(outbox).unwrap();
    let (n, max): (i64, Option<i64>) = c
        .query_row("SELECT count(*), max(id) FROM mutations", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (n as usize, max),
        (acked.len(), acked.last().copied()),
        "every acked accept is in {}",
        outbox.display()
    );
    if deliveries {
        let open: i64 = c
            .query_row("SELECT count(*) FROM outbox WHERE state != 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(open, 0, "every delivery has its result");
    }
    if mode.shared() {
        let applied: i64 = c
            .query_row("SELECT v FROM meta WHERE k='applied'", [], |r| r.get(0))
            .unwrap();
        let last: i64 = if matches!(mode, Mode::Log) {
            Connection::open(log)
                .unwrap()
                .query_row(
                    "SELECT max(seq) FROM log WHERE tenant=?",
                    [tenant as i64],
                    |r| r.get(0),
                )
                .unwrap()
        } else {
            let text = std::fs::read_to_string(file_log_path(log)).unwrap();
            let lines = text.lines().map(|l| {
                l.split('\t')
                    .map(|f| f.parse::<i64>().unwrap_or(0))
                    .collect::<Vec<_>>()
            });
            lines
                .filter(|f| f[1] == tenant as i64)
                .map(|f| f[0])
                .max()
                .unwrap()
        };
        assert_eq!(
            applied, last,
            "the outbox file applied the tenant's whole log"
        );
    }
}

fn remove_db(p: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
}

/// Removes the outbox files and the shared log so a pass starts empty.
pub fn reset(files: &[(PathBuf, PathBuf)], log: &Path) {
    for (o, _) in files {
        remove_db(o);
    }
    remove_db(log);
    let _ = std::fs::remove_file(file_log_path(log));
}

pub fn load1() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or("?")
        .to_string()
}

/// `sqlite acceptgc`: 1 and 16 tenants, each with one closed-loop client (as `outbox`: 2,000 accepts with one
/// tenant, 300 per tenant with 16, `GC_PER_TENANT` for a longer run), without and with the delivery worker's "sent" + result writes, per mode
/// (`GC_MODES`, default `direct,batch,batch-1000,log,filelog`). The tenants' main files are created first (EVENTS items, page 250).
pub fn run(dir: &Path, events: u64) {
    let tenants: Vec<u64> = (0..16).map(|i| 400_000 + i).collect();
    let pages = crate::gen_many(&tenants, events, 250, 0);
    crate::sqlite_ingest(dir, &tenants, &pages, 16);
    let ne = (events * 9 / 10) as i64;
    let log = log_path(dir);
    let modes =
        std::env::var("GC_MODES").unwrap_or_else(|_| "direct,batch,batch-1000,log,filelog".into());
    for mode in modes.split(',').map(Mode::parse) {
        for nt in [1usize, 16] {
            for deliveries in [false, true] {
                let n = if nt == 1 {
                    2000
                } else {
                    crate::env("GC_PER_TENANT", 300)
                };
                let files: Vec<(PathBuf, PathBuf)> = tenants[..nt]
                    .iter()
                    .map(|t| (sqlite::outbox_path(dir, *t), sqlite::path(dir, *t)))
                    .collect();
                reset(&files, &log);
                let node = Node::start(mode, &files, &log);
                let mut ckfiles: Vec<PathBuf> = files.iter().map(|f| f.0.clone()).collect();
                if matches!(mode, Mode::Log) {
                    ckfiles.push(log.clone());
                }
                let ck = sqlite::Checkpointer::start(ckfiles, 2);
                let load = load1();
                let t0 = Instant::now();
                let res: Vec<(Vec<f64>, Vec<i64>)> = std::thread::scope(|s| {
                    let hs: Vec<_> = (0..nt)
                        .map(|i| {
                            let h = node.handle(i);
                            let name = mode.name();
                            s.spawn(move || {
                                let idem = |k: i64| {
                                    format!(
                                        "idem-gc-{}-{name}-{nt}-{deliveries}-{i}-{k}",
                                        std::process::id()
                                    )
                                };
                                client(
                                    &h,
                                    (0..n).map(|_| Instant::now()),
                                    |k| 1 + k * 7 % ne,
                                    idem,
                                    deliveries,
                                    |_, _| {},
                                )
                            })
                        })
                        .collect();
                    hs.into_iter().map(|h| h.join().unwrap()).collect()
                });
                let wall = t0.elapsed().as_secs_f64();
                let summary = node.finish();
                for (i, (_, acked)) in res.iter().enumerate() {
                    verify(mode, &files[i].0, &log, i, acked, deliveries);
                }
                let mut lat: Vec<f64> = res.into_iter().flat_map(|r| r.0).collect();
                let rate = lat.len() as f64 / wall;
                let what = if deliveries {
                    "accept + sent + result"
                } else {
                    "accept only"
                };
                row(
                    &mode,
                    nt,
                    what,
                    &mut lat,
                    &format!(
                        "{rate:.0} accepts/s; {summary}; load1 {load}; {}",
                        ck.summary()
                    ),
                );
            }
        }
    }
}

fn row(mode: &Mode, nt: usize, what: &str, lat: &mut [f64], notes: &str) {
    let t = if nt == 1 {
        "1 tenant".to_string()
    } else {
        format!("{nt} tenants concurrently")
    };
    crate::row(
        "sqlite",
        &format!("acceptgc[{}] {t}, {what}", mode.name()),
        lat,
        &format!("enqueue->ack, closed loop; {notes}"),
    );
}
