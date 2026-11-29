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
//! - `filelog`: like `log`, but the shared log is a plain append-only file (`accept-log.log`, one record per command,
//!   `fdatasync` per batch) instead of SQLite: no WAL and no checkpoint on the ack path. Every record carries its
//!   length and CRC-32; on open a torn tail is cut off durably, the position continues after the last record, and
//!   records above each tenant outbox's `meta.applied` are replayed into it (`crash` checks this under `kill -9`).
//!
//! In every mode a command is acked only after the transaction holding it committed with synchronous=FULL (or, in
//! `filelog`, after `fdatasync` of the log returned Ok): the writers assert the level after each commit, and `verify` checks every acked command in the files afterwards,
//! including per-tenant order (acked mutation ids increase in the order the client sent them).

use crate::sqlite::{self, OutboxWriter};
use rusqlite::{Connection, TransactionBehavior, params};
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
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
    /// `filelog` recovery on start: records replayed into tenant outboxes, torn-tail bytes cut off.
    pub recovered: (usize, u64),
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
    /// File and the next log position.
    File(File, i64),
}

/// A file log record: payload length (u32 LE), CRC-32 of the payload (u32 LE), payload = seq i64, tenant u32,
/// kind u8 (0 accept, 1 sent, 2 result), mutation i64, entity i64, idem (rest, UTF-8).
fn encode(buf: &mut Vec<u8>, seq: i64, tenant: usize, cmd: &Cmd) {
    let (kind, m, e, idem) = match cmd {
        Cmd::Accept { entity, idem } => (0u8, 0i64, *entity, idem.as_str()),
        Cmd::Sent(m) => (1, *m, 0, ""),
        Cmd::Result(m) => (2, *m, 0, ""),
    };
    let mut p = Vec::with_capacity(29 + idem.len());
    p.extend(seq.to_le_bytes());
    p.extend((tenant as u32).to_le_bytes());
    p.push(kind);
    p.extend(m.to_le_bytes());
    p.extend(e.to_le_bytes());
    p.extend(idem.as_bytes());
    buf.extend((p.len() as u32).to_le_bytes());
    buf.extend(crc32(&p).to_le_bytes());
    buf.extend(p);
}

/// CRC-32 (IEEE), bitwise.
fn crc32(b: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    !c
}

/// The valid records of a file log (seq, tenant, command) and the length of the valid prefix. The first record that
/// is short or fails its CRC ends the prefix: everything from there on is a torn tail of an append that never
/// returned from fdatasync, so none of it was acked.
fn scan_file_log(path: &Path) -> (Vec<(i64, usize, Cmd)>, u64) {
    let b = std::fs::read(path).unwrap_or_default();
    let (mut out, mut at) = (vec![], 0usize);
    while b.len() - at >= 8 {
        let len = u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap());
        let Some(p) = b.get(at + 8..at + 8 + len) else {
            break;
        };
        if len < 29 || crc32(p) != crc {
            break;
        }
        let i = |o: usize| i64::from_le_bytes(p[o..o + 8].try_into().unwrap());
        let tenant = u32::from_le_bytes(p[8..12].try_into().unwrap()) as usize;
        let cmd = match p[12] {
            0 => Cmd::Accept {
                entity: i(21),
                idem: String::from_utf8(p[29..].to_vec()).unwrap(),
            },
            1 => Cmd::Sent(i(13)),
            2 => Cmd::Result(i(13)),
            k => panic!("file log record {} has kind {k} despite a valid CRC", i(0)),
        };
        out.push((i(0), tenant, cmd));
        at += 8 + len;
    }
    (out, at as u64)
}

/// Opens the file log for appending: cuts a torn tail off durably and returns the file, the next position, the
/// valid records (to replay) and the number of bytes cut off.
fn open_file_log(path: &Path) -> (File, i64, Vec<(i64, usize, Cmd)>, u64) {
    let (recs, valid) = scan_file_log(path);
    let f = File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    let torn = f.metadata().unwrap().len() - valid;
    if torn > 0 {
        f.set_len(valid).unwrap();
        f.sync_all().unwrap();
    }
    // A new file's directory entry must be durable before the first ack.
    File::open(path.parent().unwrap())
        .unwrap()
        .sync_all()
        .unwrap();
    let next = recs.last().map_or(1, |r| r.0 + 1);
    (f, next, recs, torn)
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
                let mut buf = Vec::new();
                let seqs = batch
                    .iter()
                    .map(|r| {
                        let seq = *next;
                        *next += 1;
                        encode(&mut buf, seq, r.tenant, &r.cmd);
                        seq
                    })
                    .collect();
                let t = Instant::now();
                f.write_all(&buf).unwrap();
                // fail closed: an fdatasync error aborts the process (panic = "abort") before any ack goes out.
                f.sync_data().expect("fdatasync of the accept log");
                trace("logsync", t);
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
                Node {
                    mode,
                    txs,
                    hs,
                    recovered: (0, 0),
                }
            }
            Mode::Log | Mode::FileLog => {
                // shortcut: only the file log is recovered on start; `log` assumes an empty or fully applied log.
                let (sink, recs, torn) = if matches!(mode, Mode::Log) {
                    let c = sqlite::open(log).unwrap();
                    c.execute_batch(
                        "PRAGMA synchronous=FULL;
                         CREATE TABLE IF NOT EXISTS log(
                           seq INTEGER PRIMARY KEY, tenant INTEGER NOT NULL, kind INTEGER NOT NULL, mutation INTEGER,
                           entity INTEGER, idem TEXT);",
                    )
                    .unwrap();
                    (LogSink::Sqlite(c), vec![], 0)
                } else {
                    let (f, next, recs, torn) = open_file_log(&file_log_path(log));
                    (LogSink::File(f, next), recs, torn)
                };
                let mut replayed = 0;
                let (appliers, mut hs): (Vec<_>, Vec<_>) = files
                    .iter()
                    .enumerate()
                    .map(|(t, (o, m))| {
                        let (tx, rx) = channel();
                        let mut ow = OutboxWriter::new(o, m).unwrap();
                        // Durability comes from the shared log; the outbox file is replayed from it after a crash.
                        ow.c.execute_batch("PRAGMA synchronous=NORMAL").unwrap();
                        // shortcut: the tenant is its index in `files`; a real log keys records by tenant id.
                        let applied: i64 =
                            ow.c.query_row(
                                "SELECT coalesce((SELECT v FROM meta WHERE k='applied'), 0)",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap();
                        let todo: Vec<(Option<i64>, &Cmd)> = recs
                            .iter()
                            .filter(|r| r.1 == t && r.0 > applied)
                            .map(|r| (Some(r.0), &r.2))
                            .collect();
                        if let Some(last) = todo.last().and_then(|r| r.0) {
                            ow.commit(&todo, Some(last)).unwrap();
                            replayed += todo.len();
                        }
                        (tx, std::thread::spawn(move || applier(rx, ow)))
                    })
                    .unzip();
                let (tx, rx) = channel();
                hs.push(std::thread::spawn(move || log_writer(rx, sink, appliers)));
                Node {
                    mode,
                    txs: vec![tx],
                    hs,
                    recovered: (replayed, torn),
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
        let t = Instant::now();
        ow.commit(&cmds, batch.last().map(|b| b.0)).unwrap();
        trace("apply", t);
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
            trace("accept", enq);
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
            let recs = scan_file_log(&file_log_path(log)).0;
            recs.iter()
                .filter(|r| r.1 == tenant)
                .map(|r| r.0)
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
    let (tenants, ne) = setup(dir, events);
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
                let probe = Probe::start(dir);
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
                let probe = probe.finish();
                let summary = node.finish();
                for (i, (_, acked)) in res.iter().enumerate() {
                    verify(mode, &files[i].0, &log, i, acked, deliveries);
                }
                let mut lat: Vec<f64> = res.into_iter().flat_map(|r| r.0).collect();
                let rate = lat.len() as f64 / wall;
                let rule = rule(&mut lat, &probe);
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
                        "{rate:.0} accepts/s; {summary}; load1 {load}; {rule}; {}",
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

/// The 16 tenants of `run` and `crash` with their main files (EVENTS items, page 250) and the number of entities
/// the accepts may mutate.
fn setup(dir: &Path, events: u64) -> (Vec<u64>, i64) {
    let tenants: Vec<u64> = (0..16).map(|i| 400_000 + i).collect();
    let pages = crate::gen_many(&tenants, events, 250, 0);
    crate::sqlite_ingest(dir, &tenants, &pages, 16);
    (tenants, (events * 9 / 10) as i64)
}

fn pct(v: &[f64], p: f64) -> f64 {
    if v.is_empty() {
        f64::NAN
    } else {
        v[((v.len() - 1) as f64 * p).round() as usize]
    }
}

/// Bare fdatasync probe on the measured volume, concurrent with the run: append 100 B and fdatasync on a 2 ms
/// schedule. Its p99.9 (time in fdatasync) is the device's own fdatasync tail under the same load, which the accept
/// rule is measured against. It also records the open-loop latency (completion minus scheduled start): a stall
/// delays every tick scheduled during it, as it delays every accept that arrives open loop (`acceptmix`).
pub struct Probe {
    stop: Arc<AtomicBool>,
    h: JoinHandle<(Vec<f64>, Vec<f64>)>,
}

impl Probe {
    pub fn start(dir: &Path) -> Probe {
        let stop = Arc::new(AtomicBool::new(false));
        let p = dir.join("fdatasync-probe.bin");
        let st = stop.clone();
        let h = std::thread::spawn(move || {
            let mut f = File::create(&p).unwrap();
            let (mut lat, mut open) = (vec![], vec![]);
            let mut tick = Instant::now();
            while !st.load(Ordering::Relaxed) {
                if let Some(d) = tick.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
                f.write_all(&[b'x'; 100]).unwrap();
                let t = Instant::now();
                f.sync_data().unwrap();
                lat.push(crate::ms(t));
                trace("probe", t);
                // every tick scheduled before this completion is due now
                while tick <= Instant::now() {
                    open.push(crate::ms(tick));
                    tick += Duration::from_millis(2);
                }
            }
            let _ = std::fs::remove_file(&p);
            (lat, open)
        });
        Probe { stop, h }
    }

    /// Sorted probe latencies (ms): time in fdatasync, open-loop.
    pub fn finish(self) -> (Vec<f64>, Vec<f64>) {
        self.stop.store(true, Ordering::Relaxed);
        let (mut v, mut o) = self.h.join().unwrap();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        o.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (v, o)
    }
}

/// Without PLP the accept bound is the device's fdatasync tail measured in the same run:
/// p99(accept) <= p99.9(probe) + RULE_MARGIN_MS.
pub const RULE_MARGIN_MS: f64 = 3.0;

/// The rule verdict for the result notes (sorts `lat`).
pub fn rule(lat: &mut [f64], probe: &(Vec<f64>, Vec<f64>)) -> String {
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (o, probe) = (&probe.1, &probe.0);
    let (a, p99, p999) = (pct(lat, 0.99), pct(probe, 0.99), pct(probe, 0.999));
    format!(
        "probe n {} p99 {p99:.2} p99.9 {p999:.2} max {:.2} (open loop p99 {:.2} p99.9 {:.2}); rule p99 {a:.2} <= p99.9 + {RULE_MARGIN_MS} ms: {} (p99 - probe p99.9 = {:+.2})",
        probe.len(),
        pct(probe, 1.0),
        pct(o, 0.99),
        pct(o, 0.999),
        if a <= p999 + RULE_MARGIN_MS {
            "pass"
        } else {
            "FAIL"
        },
        a - p999
    )
}

static TRACE_ON: AtomicBool = AtomicBool::new(false);
static TRACE: Mutex<Vec<(&str, Instant, Instant)>> = Mutex::new(Vec::new());

/// Records an interval (start .. now) of `kind` while tracing is on (`acceptmix` gc modes).
pub fn trace(kind: &'static str, start: Instant) {
    if TRACE_ON.load(Ordering::Relaxed) {
        TRACE.lock().unwrap().push((kind, start, Instant::now()));
    }
}

/// The /proc/meminfo sampler: stop flag and its (instant, Dirty kB, Writeback kB) samples.
pub type Sampler = (Arc<AtomicBool>, JoinHandle<Vec<(Instant, u64, u64)>>);

/// Starts tracing and a /proc/meminfo sampler (Dirty, Writeback every 20 ms); `trace_report` stops both.
pub fn trace_start() -> Sampler {
    TRACE.lock().unwrap().clear();
    TRACE_ON.store(true, Ordering::Relaxed);
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    let h = std::thread::spawn(move || {
        let mut v = vec![];
        while !st.load(Ordering::Relaxed) {
            let m = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
            let kb = |k: &str| {
                m.lines()
                    .find(|l| l.starts_with(k))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|x| x.parse().ok())
                    .unwrap_or(0)
            };
            v.push((Instant::now(), kb("Dirty:"), kb("Writeback:")));
            std::thread::sleep(Duration::from_millis(20));
        }
        v
    });
    (stop, h)
}

/// What slow accepts (>= `slow` ms) and slow log fdatasyncs (>= `slow` ms) overlap with, against each kind's duty
/// cycle (share of the run it is active), so that an overlap can be told from chance. One comment line.
pub fn trace_report(sampler: Sampler, slow: f64) -> String {
    TRACE_ON.store(false, Ordering::Relaxed);
    sampler.0.store(true, Ordering::Relaxed);
    let mem = sampler.1.join().unwrap();
    let ev = std::mem::take(&mut *TRACE.lock().unwrap());
    let Some(t0) = ev.iter().map(|e| e.1).min() else {
        return "no trace".into();
    };
    let t1 = ev.iter().map(|e| e.2).max().unwrap();
    let span = (t1 - t0).as_secs_f64();
    let d = |e: &(&str, Instant, Instant)| (e.2 - e.1).as_secs_f64() * 1e3;
    let over = |a: &(&str, Instant, Instant), b: &(&str, Instant, Instant)| a.1 < b.2 && b.1 < a.2;
    let kinds = [
        "page",
        "truncate",
        "passive-main",
        "passive-outbox",
        "apply",
        "probe",
    ];
    let slow_acc: Vec<_> = ev
        .iter()
        .filter(|e| e.0 == "accept" && d(e) >= slow)
        .collect();
    let syncs: Vec<_> = ev.iter().filter(|e| e.0 == "logsync").collect();
    let slow_sync: Vec<_> = syncs.iter().filter(|e| d(e) >= slow).copied().collect();
    let acc_by_sync = slow_acc
        .iter()
        .filter(|a| slow_sync.iter().any(|s| over(a, s)))
        .count();
    let mut out = format!(
        "trace: {} accepts >= {slow} ms, {} of them overlap a log fdatasync >= {slow} ms; {} of {} log fdatasyncs >= {slow} ms (max {:.0} ms); overlap of those / duty cycle:",
        slow_acc.len(),
        acc_by_sync,
        slow_sync.len(),
        syncs.len(),
        syncs.iter().map(|e| d(e)).fold(0.0, f64::max)
    );
    for k in kinds {
        let ks: Vec<_> = ev.iter().filter(|e| e.0 == k).collect();
        let duty = ks.iter().map(|e| d(e)).sum::<f64>() / 1e3 / span;
        let hit = slow_sync
            .iter()
            .filter(|s| ks.iter().any(|e| over(s, e)))
            .count();
        out += &format!(" {k} {hit}/{} vs {:.0}%;", slow_sync.len(), duty * 100.0);
    }
    let wb = |a: Instant, b: Instant| {
        mem.iter()
            .filter(|m| m.0 >= a && m.0 <= b + Duration::from_millis(20))
            .map(|m| m.2)
            .max()
            .unwrap_or(0)
    };
    let mut all: Vec<u64> = mem.iter().map(|m| m.2).collect();
    all.sort();
    let mut at_slow: Vec<u64> = slow_sync.iter().map(|s| wb(s.1, s.2)).collect();
    at_slow.sort();
    let med = |v: &[u64]| v.get(v.len() / 2).copied().unwrap_or(0) / 1024;
    out += &format!(
        " Writeback median {} MB over the run, {} MB (max during) at slow fdatasyncs; Dirty max {} MB.",
        med(&all),
        med(&at_slow),
        mem.iter().map(|m| m.1).max().unwrap_or(0) / 1024
    );
    let mut worst = slow_sync.clone();
    worst.sort_by(|a, b| d(b).partial_cmp(&d(a)).unwrap());
    for s in worst.iter().take(3) {
        let with: Vec<String> = kinds
            .iter()
            .filter_map(|k| {
                let ds: Vec<f64> = ev
                    .iter()
                    .filter(|e| e.0 == *k && over(s, e))
                    .map(d)
                    .collect();
                (!ds.is_empty()).then(|| {
                    format!(
                        "{k} {}x max {:.0}",
                        ds.len(),
                        ds.iter().fold(0.0, |a: f64, b| a.max(*b))
                    )
                })
            })
            .collect();
        out += &format!(
            " [{:.0} ms at +{:.1} s: {}]",
            d(s),
            (s.1 - t0).as_secs_f64(),
            with.join(", ")
        );
    }
    out
}

fn crash_files(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    (0..16u64)
        .map(|i| {
            (
                sqlite::outbox_path(dir, 400_000 + i),
                sqlite::path(dir, 400_000 + i),
            )
        })
        .collect()
}

/// `sqlite filelog-child` (run by `crash`): opens the file log node (recovery + replay), prints `ready <replayed>`,
/// then 16 closed-loop clients with deliveries accept until killed; after every ack it prints `ack <tenant> <id>`.
pub fn child(dir: &Path, events: u64) {
    let (files, ne, it) = (
        crash_files(dir),
        (events * 9 / 10) as i64,
        crate::env("GC_CRASH_ITER", 0u64),
    );
    let node = Node::start(Mode::FileLog, &files, &log_path(dir));
    println!("ready {}", node.recovered.0);
    std::thread::scope(|s| {
        for i in 0..files.len() {
            let h = node.handle(i);
            s.spawn(move || {
                let idem = |k: i64| format!("idem-crash-{it}-{i}-{k}");
                client(
                    &h,
                    (0..20_000).map(|_| Instant::now()),
                    |k| 1 + k * 7 % ne,
                    idem,
                    true,
                    |mid, _| println!("ack {i} {mid}"),
                );
            });
        }
    });
    node.finish();
}

/// `sqlite filelog-crash`: `GC_CRASH_ITERS` (50) times a child process accepts under load and is SIGKILLed after a
/// random number (0..3000) of acks read from its stdout; every third time a torn record is appended to the log
/// afterwards. Then the parent restarts the node (torn tail cut, replay) and checks: the log positions continue
/// without a gap, every tenant outbox holds exactly the accepts of its log records once, every acked mutation is
/// among them, and `meta.applied` is the tenant's last log position.
pub fn crash(dir: &Path, events: u64) {
    setup(dir, events);
    let (files, log) = (crash_files(dir), log_path(dir));
    let flog = file_log_path(&log);
    reset(&files, &log);
    let iters: u64 = crate::env("GC_CRASH_ITERS", 50);
    let mut rng = crate::datagen::Rng::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
    );
    let mut acked: Vec<Vec<i64>> = vec![vec![]; files.len()];
    let (mut replayed_child, mut replayed, mut injected, mut cut, mut cut_bytes) = (0, 0, 0, 0, 0);
    for it in 0..iters {
        let mut ch = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["sqlite", "filelog-child"])
            .env("GC_CRASH_ITER", it.to_string())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let k = rng.below(3000);
        let (mut n, mut ready, mut killed) = (0, false, false);
        for line in std::io::BufReader::new(ch.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if let Some(r) = line.strip_prefix("ready ") {
                replayed_child += r.parse::<usize>().unwrap();
                ready = true;
            } else if let Some(r) = line.strip_prefix("ack ") {
                let (t, m) = r.split_once(' ').unwrap();
                acked[t.parse::<usize>().unwrap()].push(m.parse().unwrap());
                n += 1;
            }
            if ready && !killed && n >= k {
                // SAFETY: plain kill(2) on our own child, which has not been waited for yet.
                assert_eq!(unsafe { libc::kill(ch.id() as i32, libc::SIGKILL) }, 0);
                killed = true;
            }
            // acks the child wrote before it died are still read until EOF
        }
        let st = ch.wait().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&st),
            Some(libc::SIGKILL),
            "child died by SIGKILL: {st}"
        );
        if it % 3 == 2 {
            // A torn append: a record whose payload is cut short, or one complete in length with a bad CRC.
            let mut rec = vec![];
            encode(
                &mut rec,
                i64::MAX,
                0,
                &Cmd::Accept {
                    entity: 1,
                    idem: "torn".into(),
                },
            );
            if it % 2 == 0 {
                rec.truncate(8 + 10);
            } else {
                rec[4] ^= 0xFF;
            }
            File::options()
                .append(true)
                .open(&flog)
                .unwrap()
                .write_all(&rec)
                .unwrap();
            injected += 1;
        }
        let node = Node::start(Mode::FileLog, &files, &log);
        replayed += node.recovered.0;
        cut += (node.recovered.1 > 0) as usize;
        cut_bytes += node.recovered.1;
        node.finish();
        check_crash(&files, &flog, &acked);
    }
    let total: usize = acked.iter().map(|a| a.len()).sum();
    let recs = scan_file_log(&flog).0.len();
    println!(
        "| sqlite | acceptgc[filelog] kill -9 + restart, 16 tenants with deliveries | {iters} | - | - | - | {total} acked accepts all present exactly once; {recs} log records; replayed by the parent {replayed}, by the next child {replayed_child}; torn tails injected {injected}, cut {cut} ({cut_bytes} B); load1 {} |",
        load1()
    );
}

fn check_crash(files: &[(PathBuf, PathBuf)], flog: &Path, acked: &[Vec<i64>]) {
    let (recs, valid) = scan_file_log(flog);
    assert_eq!(
        valid,
        std::fs::metadata(flog).unwrap().len(),
        "the torn tail is cut off"
    );
    assert!(
        recs.windows(2).all(|w| w[1].0 == w[0].0 + 1),
        "log positions continue across restarts without a gap"
    );
    for (t, (o, _)) in files.iter().enumerate() {
        let logged: Vec<i64> = recs
            .iter()
            .filter(|r| r.1 == t && matches!(r.2, Cmd::Accept { .. }))
            .map(|r| r.0)
            .collect();
        let c = Connection::open(o).unwrap();
        let ids: Vec<i64> = c
            .prepare("SELECT id FROM mutations ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            ids, logged,
            "outbox of tenant {t} holds exactly the logged accepts, each once"
        );
        let have: std::collections::HashSet<i64> = ids.into_iter().collect();
        let mut a = acked[t].clone();
        a.sort();
        a.dedup();
        assert_eq!(a.len(), acked[t].len(), "tenant {t}: an id was acked twice");
        assert!(
            a.iter().all(|m| have.contains(m)),
            "tenant {t}: an acked mutation is missing"
        );
        if let Some(last) = recs.iter().filter(|r| r.1 == t).map(|r| r.0).max() {
            let applied: i64 = c
                .query_row("SELECT v FROM meta WHERE k='applied'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(applied, last, "tenant {t}: applied position");
        }
    }
}
