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
//!   length, a CRC-32 over length and payload, and its batch; on open only a torn last batch is cut off durably,
//!   anything else that does not decode stops startup, the position continues after the last record, and records
//!   above each tenant outbox's `meta.applied` are replayed into it (`crash` checks this under `kill -9` and at fixed
//!   crash points). The log writer deduplicates accepts by idempotency key before the ack.
//!
//! In every mode a command is acked only after the transaction holding it committed with synchronous=FULL (or, in
//! `filelog`, after `fdatasync` of the log returned Ok): the writers assert the level after each commit, and `verify` checks every acked command in the files afterwards,
//! including per-tenant order (acked mutation ids increase in the order the client sent them).

use crate::sqlite::{self, OutboxWriter};
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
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
    /// Retried accepts answered with the position of their already logged idempotency key.
    dedup: u64,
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

/// Largest record payload and most records per appended batch: an append that never returned from fdatasync
/// leaves at most `MAX_BATCH_BYTES` behind the last complete batch.
const MIN_PAYLOAD: usize = 38;
const MAX_PAYLOAD: usize = 4096;
const MAX_BATCH: usize = 256;
const MAX_BATCH_BYTES: usize = MAX_BATCH * (8 + MAX_PAYLOAD);

/// A file log record: payload length (u32 LE), CRC-32 of length and payload (u32 LE), payload = seq i64, first seq
/// of its batch i64, tenant u32, kind u8 (0 accept, 1 sent, 2 result), batch end u8 (1 on the batch's last record),
/// mutation i64, entity i64, idem (rest, UTF-8).
fn encode(buf: &mut Vec<u8>, seq: i64, first: i64, end: bool, tenant: usize, cmd: &Cmd) {
    let (kind, m, e, idem) = match cmd {
        Cmd::Accept { entity, idem } => (0u8, 0i64, *entity, idem.as_str()),
        Cmd::Sent(m) => (1, *m, 0, ""),
        Cmd::Result(m) => (2, *m, 0, ""),
    };
    let mut p = Vec::with_capacity(MIN_PAYLOAD + idem.len());
    p.extend(seq.to_le_bytes());
    p.extend(first.to_le_bytes());
    p.extend((tenant as u32).to_le_bytes());
    p.push(kind);
    p.push(end as u8);
    p.extend(m.to_le_bytes());
    p.extend(e.to_le_bytes());
    p.extend(idem.as_bytes());
    assert!(
        p.len() <= MAX_PAYLOAD,
        "file log record of {} bytes",
        p.len()
    );
    let len = (p.len() as u32).to_le_bytes();
    buf.extend(len);
    buf.extend(crc32(&[&len, &p]).to_le_bytes());
    buf.extend(p);
}

/// CRC-32 (IEEE) over the concatenated parts, bitwise.
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for &x in parts.iter().flat_map(|p| p.iter()) {
        c ^= x as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    !c
}

/// A decoded record: seq, first seq of its batch, batch end, tenant, command, bytes taken.
type Decoded = (i64, i64, bool, usize, Cmd, usize);

/// The record at byte offset `at`, if a whole one with a matching CRC is there.
fn decode(b: &[u8], at: usize) -> Option<Decoded> {
    let h = b.get(at..at + 8)?;
    let len = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
    if !(MIN_PAYLOAD..=MAX_PAYLOAD).contains(&len) {
        return None;
    }
    let p = b.get(at + 8..at + 8 + len)?;
    if crc32(&[&h[..4], p]) != u32::from_le_bytes(h[4..].try_into().unwrap()) {
        return None;
    }
    let i = |o: usize| i64::from_le_bytes(p[o..o + 8].try_into().unwrap());
    let cmd = match p[20] {
        0 => Cmd::Accept {
            entity: i(30),
            idem: String::from_utf8(p[38..].to_vec()).ok()?,
        },
        1 => Cmd::Sent(i(22)),
        2 => Cmd::Result(i(22)),
        _ => return None,
    };
    let tenant = u32::from_le_bytes(p[16..20].try_into().unwrap()) as usize;
    Some((i(0), i(8), p[21] == 1, tenant, cmd, 8 + len))
}

/// The acked part of a file log: its records (seq, tenant, command) and its length in bytes.
///
/// Batches are appended one at a time, each fdatasynced before the next is written, and only a batch's last record
/// carries the end mark. So only the bytes after the last complete batch can be an append that never returned from
/// fdatasync (none of it acked), and only they may be cut. They must be no longer than one batch and hold no valid
/// record of any batch but the next one; otherwise the bad region lies in fsynced data and this is an error, as is
/// any read error but a missing file. shortcut: a damaged last batch whose end record survives looks like a torn
/// append and is cut; telling the two apart needs a commit record outside the batch (phase 3).
/// The records (seq, tenant, command) and the byte length of the acked part of a file log.
type Scan = (Vec<(i64, usize, Cmd)>, u64);

fn scan_file_log(path: &Path) -> Result<Scan, String> {
    let b = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let (mut recs, mut at, mut good, mut good_n, mut bfirst) = (vec![], 0, 0, 0, 0);
    while let Some((seq, first, end, tenant, cmd, n)) = decode(&b, at) {
        let prev = recs.last().map_or(0, |r: &(i64, usize, Cmd)| r.0);
        if seq != prev + 1 || first != if at == good { seq } else { bfirst } {
            return Err(format!(
                "record at offset {at} has position {seq} in batch {first} after position {prev}: corrupt log"
            ));
        }
        bfirst = first;
        recs.push((seq, tenant, cmd));
        at += n;
        if end {
            (good, good_n) = (at, recs.len());
        }
    }
    recs.truncate(good_n);
    let tail = b.len() - good;
    if tail > MAX_BATCH_BYTES {
        return Err(format!(
            "{tail} bytes after the last complete batch (offset {good}), more than one batch: corrupt log"
        ));
    }
    let next = recs.last().map_or(1, |r| r.0 + 1);
    for o in good..b.len() {
        if let Some((seq, first, ..)) = decode(&b, o)
            && first != next
        {
            return Err(format!(
                "valid record {seq} of batch {first} at offset {o} behind the bad region at offset {good}: corrupt log"
            ));
        }
    }
    Ok((recs, good as u64))
}

/// Opens the file log for appending: cuts a torn last batch off durably and returns the file, the next position,
/// the valid records (to replay) and the number of bytes cut off. Any corruption stops startup (fail closed).
fn open_file_log(path: &Path) -> (File, i64, Vec<(i64, usize, Cmd)>, u64) {
    let (recs, valid) = scan_file_log(path).unwrap_or_else(|e| panic!("file accept log: {e}"));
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

/// Fixed crash points for `crash` (`GC_CRASH_POINT` = sync | apply | applied, `GC_CRASH_AT` = n): the process
/// aborts at the n-th pass through the named point.
pub fn crash_point(name: &str) {
    static CFG: OnceLock<(String, u64)> = OnceLock::new();
    static PASSES: AtomicU64 = AtomicU64::new(0);
    let (point, at) = CFG.get_or_init(|| {
        (
            std::env::var("GC_CRASH_POINT").unwrap_or_default(),
            std::env::var("GC_CRASH_AT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        )
    });
    if point == name && PASSES.fetch_add(1, Ordering::Relaxed) + 1 == *at {
        std::process::abort();
    }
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
                let mut seqs = Vec::with_capacity(batch.len());
                for chunk in batch.chunks(MAX_BATCH) {
                    let (mut buf, first) = (Vec::new(), *next);
                    for (k, r) in chunk.iter().enumerate() {
                        encode(
                            &mut buf,
                            *next,
                            first,
                            k + 1 == chunk.len(),
                            r.tenant,
                            &r.cmd,
                        );
                        seqs.push(*next);
                        *next += 1;
                    }
                    let t = Instant::now();
                    f.write_all(&buf).unwrap();
                    // fail closed: an fdatasync error aborts the process (panic = "abort") before any ack goes out.
                    f.sync_data().expect("fdatasync of the accept log");
                    trace("logsync", t);
                }
                crash_point("sync");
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
                    (LogSink::Sqlite(c), vec![], 0) // shortcut: no dedup index from an existing `log`
                } else {
                    let (f, next, recs, torn) = open_file_log(&file_log_path(log));
                    (LogSink::File(f, next), recs, torn)
                };
                if let Some(r) = recs.iter().find(|r| r.1 >= files.len()) {
                    panic!(
                        "file accept log: record {} names tenant {}, the node has {}",
                        r.0,
                        r.1,
                        files.len()
                    );
                }
                let mut seen = HashMap::new();
                for r in &recs {
                    if let Cmd::Accept { idem, .. } = &r.2 {
                        let old = seen.insert((r.1, idem.clone()), r.0);
                        assert!(
                            old.is_none(),
                            "file accept log: idempotency key {idem} logged twice"
                        );
                    }
                }
                // negative control of `crash`: without replay the check must fail
                let replay = std::env::var("GC_CRASH_NO_REPLAY").as_deref() != Ok("1");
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
                        // An outbox ahead of the log (applied names no record of the tenant) means the log lost
                        // records it had acked: stop rather than hand out their positions again.
                        assert!(
                            applied == 0 || recs.iter().any(|r| r.0 == applied && r.1 == t),
                            "outbox of tenant {t} applied log position {applied}, which the log does not hold: corrupt"
                        );
                        let todo: Vec<(Option<i64>, &Cmd)> = recs
                            .iter()
                            .filter(|r| r.1 == t && r.0 > applied)
                            .map(|r| (Some(r.0), &r.2))
                            .collect();
                        if let Some(last) = todo.last().and_then(|r| r.0)
                            && replay
                        {
                            ow.commit(&todo, Some(last)).unwrap();
                            replayed += todo.len();
                        }
                        (tx, std::thread::spawn(move || applier(rx, ow)))
                    })
                    .unzip();
                let (tx, rx) = channel();
                hs.push(std::thread::spawn(move || {
                    log_writer(rx, sink, appliers, seen)
                }));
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
        let dedup: u64 = st.iter().map(|s| s.dedup).sum();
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
        if dedup > 0 {
            out += &format!(", {dedup} retried accepts answered from the log");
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
/// An accept whose idempotency key (per tenant) is already logged, earlier or in the same batch, is not logged
/// again: it is acked with the original position after this batch's fdatasync, and never reaches the applier.
/// shortcut: `seen` keeps every key of the log in memory; with rotation (phase 3) it becomes a bounded window.
fn log_writer(
    rx: Receiver<Req>,
    mut sink: LogSink,
    appliers: Vec<Sender<(i64, Cmd)>>,
    mut seen: HashMap<(usize, String), i64>,
) -> Stats {
    let mut st = Stats {
        durable: true,
        ..Default::default()
    };
    while let Some(all) = next_batch(&rx, Duration::ZERO) {
        let (mut batch, mut logged, mut in_batch) = (vec![], vec![], vec![]);
        let mut pending: HashMap<(usize, String), usize> = HashMap::new();
        for r in all {
            if let Cmd::Accept { idem, .. } = &r.cmd {
                let key = (r.tenant, idem.clone());
                if let Some(&seq) = seen.get(&key) {
                    logged.push((r, seq));
                    continue;
                }
                if let Some(&i) = pending.get(&key) {
                    in_batch.push((r, i));
                    continue;
                }
                pending.insert(key, batch.len());
            }
            batch.push(r);
        }
        let seqs = if batch.is_empty() {
            vec![]
        } else {
            record(&mut st, batch.len());
            sink.append(&batch)
        };
        for (key, i) in pending {
            seen.insert(key, seqs[i]);
        }
        let dups = logged
            .into_iter()
            .chain(in_batch.into_iter().map(|(r, i)| (r, seqs[i])));
        for (r, seq) in dups {
            st.dedup += 1;
            r.ack.send(seq).unwrap();
        }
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
        crash_point("applied");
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
            let recs = scan_file_log(&file_log_path(log)).unwrap().0;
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
                let solo = Probe::solo(dir);
                let node = Node::start(mode, &files, &log);
                let mut ckfiles: Vec<PathBuf> = files.iter().map(|f| f.0.clone()).collect();
                if matches!(mode, Mode::Log) {
                    ckfiles.push(log.clone());
                }
                let ck = sqlite::Checkpointer::start(ckfiles, 2);
                let load = load1();
                let probe = Probe::concurrent(dir);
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
                let probe = probe.map(Probe::finish);
                let summary = node.finish();
                for (i, (_, acked)) in res.iter().enumerate() {
                    verify(mode, &files[i].0, &log, i, acked, deliveries);
                }
                let mut lat: Vec<f64> = res.into_iter().flat_map(|r| r.0).collect();
                let rate = lat.len() as f64 / wall;
                let rule = rule(&mut lat, &solo, probe.as_ref());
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

/// Bare fdatasync probe on the measured volume. The rule's reference is `solo`, run alone on the idle volume right
/// before each run. `concurrent` runs during the run (unless `GC_PROBE_CONCURRENT=0`) and is reported as the co-load
/// figure only: append 100 B and fdatasync on a 2 ms schedule, with time in fdatasync and the open-loop latency
/// (completion minus scheduled start: a stall delays every tick scheduled during it, as it delays every accept that
/// arrives open loop in `acceptmix`).
pub struct Probe {
    stop: Arc<AtomicBool>,
    h: JoinHandle<(Vec<f64>, Vec<f64>)>,
}

impl Probe {
    /// `GC_SOLO_N` (10,000) bare fdatasyncs back to back on the idle volume; sorted latencies (ms).
    pub fn solo(dir: &Path) -> Vec<f64> {
        let p = dir.join("fdatasync-solo.bin");
        let mut f = File::create(&p).unwrap();
        let mut v: Vec<f64> = (0..crate::env("GC_SOLO_N", 10_000))
            .map(|_| {
                f.write_all(&[b'x'; 100]).unwrap();
                let t = Instant::now();
                f.sync_data().unwrap();
                crate::ms(t)
            })
            .collect();
        std::fs::remove_file(&p).unwrap();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v
    }

    pub fn concurrent(dir: &Path) -> Option<Probe> {
        (crate::env("GC_PROBE_CONCURRENT", 1u64) == 1).then(|| Probe::start(dir))
    }

    fn start(dir: &Path) -> Probe {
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

/// Without PLP the accept bound is the device's own fdatasync tail, measured alone on the idle volume right before
/// the run: the gate holds if (i) p99(accept) <= solo p99.9 + RULE_MARGIN_MS and (ii) p99(accept) <= solo p99 +
/// RULE_MARGIN_MS.
pub const RULE_MARGIN_MS: f64 = 3.0;

/// The rule verdict for the result notes (sorts `lat`), with the concurrent probe as the co-load figure.
pub fn rule(lat: &mut [f64], solo: &[f64], co: Option<&(Vec<f64>, Vec<f64>)>) -> String {
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (a, p99, p999) = (pct(lat, 0.99), pct(solo, 0.99), pct(solo, 0.999));
    let ok = |b: f64| {
        if a <= b + RULE_MARGIN_MS {
            "pass"
        } else {
            "FAIL"
        }
    };
    let co = match co {
        Some((v, o)) => format!(
            "co-load probe n {} p99 {:.2} p99.9 {:.2} max {:.2} (open loop p99 {:.2} p99.9 {:.2})",
            v.len(),
            pct(v, 0.99),
            pct(v, 0.999),
            pct(v, 1.0),
            pct(o, 0.99),
            pct(o, 0.999)
        ),
        None => "no co-load probe".into(),
    };
    format!(
        "solo probe n {} p50 {:.2} p99 {p99:.2} p99.9 {p999:.2}; rule (i) p99 {a:.2} <= solo p99.9 + {RULE_MARGIN_MS}: {} ({:+.2}); (ii) <= solo p99 + {RULE_MARGIN_MS}: {} ({:+.2}); gate {}; {co}",
        solo.len(),
        pct(solo, 0.5),
        ok(p999),
        a - p999,
        ok(p99),
        a - p99,
        if a <= p99 + RULE_MARGIN_MS && a <= p999 + RULE_MARGIN_MS {
            "pass"
        } else {
            "FAIL"
        },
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

fn crash_idem(tenant: usize, k: usize) -> String {
    format!("idem-crash-{tenant}-{k}")
}

fn crash_entity(k: usize, ne: i64) -> i64 {
    1 + k as i64 * 7 % ne
}

/// `sqlite filelog-child` (run by `crash`): opens the file log node (recovery + replay), prints
/// `ready <replayed> <torn bytes>`, then 16 closed-loop clients with deliveries accept until killed or aborted at a
/// crash point; after every ack it prints `ack <tenant> <id>`. Tenant t's client starts at request k =
/// `GC_CRASH_START`[t], so its first request repeats an unacked one with the same idempotency key.
/// `GC_CRASH_OPEN_ONLY=1`: exit after `ready`.
pub fn child(dir: &Path, events: u64) {
    let (files, ne) = (crash_files(dir), (events * 9 / 10) as i64);
    let start: Vec<usize> = std::env::var("GC_CRASH_START")
        .map(|v| v.split(',').map(|x| x.parse().unwrap()).collect())
        .unwrap_or_else(|_| vec![0; files.len()]);
    let node = Node::start(Mode::FileLog, &files, &log_path(dir));
    println!("ready {} {}", node.recovered.0, node.recovered.1);
    if std::env::var("GC_CRASH_OPEN_ONLY").as_deref() == Ok("1") {
        node.finish();
        return;
    }
    std::thread::scope(|s| {
        for (i, &k0) in start.iter().enumerate() {
            let h = node.handle(i);
            s.spawn(move || {
                client(
                    &h,
                    (0..20_000).map(|_| Instant::now()),
                    |k| crash_entity(k0 + k as usize, ne),
                    |k| crash_idem(i, k0 + k as usize),
                    true,
                    |mid, _| println!("ack {i} {mid}"),
                );
            });
        }
    });
    node.finish();
}

/// One recovery child: its exit status, `ready` line (replayed, torn) if it got there, ack lines and stderr.
struct ChildRun {
    status: std::process::ExitStatus,
    ready: Option<(usize, u64)>,
    stderr: String,
}

fn run_child(envs: &[(&str, String)], kill_after: Option<u64>, acked: &mut [Vec<i64>]) -> ChildRun {
    let mut ch = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["sqlite", "filelog-child"])
        .envs(envs.iter().map(|(k, v)| (k, v)))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = ch.stderr.take().unwrap();
    let errh = std::thread::spawn(move || {
        let mut e = String::new();
        std::io::Read::read_to_string(&mut err, &mut e).unwrap();
        e
    });
    let (mut n, mut ready, mut killed) = (0, None, false);
    for line in std::io::BufReader::new(ch.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if let Some(r) = line.strip_prefix("ready ") {
            let (a, b) = r.split_once(' ').unwrap();
            ready = Some((a.parse().unwrap(), b.parse().unwrap()));
        } else if let Some(r) = line.strip_prefix("ack ") {
            let (t, m) = r.split_once(' ').unwrap();
            acked[t.parse::<usize>().unwrap()].push(m.parse().unwrap());
            n += 1;
        }
        if let Some(k) = kill_after
            && ready.is_some()
            && !killed
            && n >= k
        {
            // SAFETY: plain kill(2) on our own child, which has not been waited for yet.
            assert_eq!(unsafe { libc::kill(ch.id() as i32, libc::SIGKILL) }, 0);
            killed = true;
        }
        // acks the child wrote before it died are still read until EOF
    }
    ChildRun {
        status: ch.wait().unwrap(),
        ready,
        stderr: errh.join().unwrap(),
    }
}

/// `sqlite filelog-crash`: for every crash point of `GC_CRASH_POINTS` (`kill,sync,apply,applied`),
/// `GC_CRASH_ITERS` (30) times a child process accepts under load and dies:
/// - `kill`: SIGKILL from the parent after a random number (0..3000) of acks read from its stdout;
/// - `sync`: abort() after the batch's fdatasync, before its acks; `apply`: inside an apply transaction, before its
///   commit; `applied`: after an apply commit, before the next batch (each at a random pass 1..1500).
///
/// Every third time a torn record of the next batch is appended to the log afterwards. On even iterations (and the
/// last) the parent restarts the node (torn tail cut, replay), retries every tenant's unacked request with the same
/// idempotency key and checks: the log positions continue without a gap, every tenant outbox holds exactly the
/// accepts of its log records, those are exactly the tenant's requests 0..k each once with the acked ids, a retry of
/// a logged key got the original position, and `meta.applied` is the tenant's last log position. On odd iterations
/// the next child recovers and makes the retry itself. Then the corruption cases of `corruption_cases`.
/// `GC_CRASH_NO_REPLAY=1` (negative control) switches the replay off; the check must then fail.
///
/// `kill -9` and abort() keep the page cache, so this tests the recovery logic, not durability across power loss.
pub fn crash(dir: &Path, events: u64) {
    setup(dir, events);
    let (files, log) = (crash_files(dir), log_path(dir));
    let flog = file_log_path(&log);
    let ne = (events * 9 / 10) as i64;
    reset(&files, &log);
    let iters: u64 = crate::env("GC_CRASH_ITERS", 30);
    let points =
        std::env::var("GC_CRASH_POINTS").unwrap_or_else(|_| "kill,sync,apply,applied".into());
    let mut rng = crate::datagen::Rng::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
    );
    let mut acked: Vec<Vec<i64>> = vec![vec![]; files.len()];
    for point in points.split(',') {
        let before: usize = acked.iter().map(|a| a.len()).sum();
        let (
            mut replayed_child,
            mut replayed,
            mut injected,
            mut cut,
            mut cut_bytes,
            mut retried,
            mut dedup,
        ) = (0, 0, 0, 0, 0, 0, 0);
        let mut in_recovery = 0;
        for it in 0..iters {
            let start = acked
                .iter()
                .map(|a| a.len().to_string())
                .collect::<Vec<_>>()
                .join(",");
            let mut envs = vec![("GC_CRASH_START", start)];
            let kill_after = if point == "kill" {
                Some(rng.below(3000))
            } else {
                envs.push(("GC_CRASH_POINT", point.to_string()));
                envs.push(("GC_CRASH_AT", (1 + rng.below(1500)).to_string()));
                None
            };
            let r = run_child(&envs, kill_after, &mut acked);
            let want = if point == "kill" {
                libc::SIGKILL
            } else {
                libc::SIGABRT
            };
            assert_eq!(
                std::os::unix::process::ExitStatusExt::signal(&r.status),
                Some(want),
                "child of point {point} died by signal {want}: {}; {}",
                r.status,
                r.stderr
            );
            // `apply` can also hit inside the child's own replay, before `ready`: a crash during recovery.
            match r.ready {
                Some((rc, tc)) => {
                    replayed_child += rc;
                    cut += (tc > 0) as usize;
                    cut_bytes += tc;
                }
                None => {
                    assert_eq!(
                        point, "apply",
                        "the child recovered before it died: {}",
                        r.stderr
                    );
                    in_recovery += 1;
                }
            }
            if it % 3 == 2 {
                // A torn append of the next batch: a record cut short, or whole in length with a bad CRC.
                let next = scan_file_log(&flog)
                    .unwrap()
                    .0
                    .last()
                    .map_or(1, |r| r.0 + 1);
                let mut rec = vec![];
                let cmd = Cmd::Accept {
                    entity: 1,
                    idem: "torn".into(),
                };
                encode(&mut rec, next, next, true, 0, &cmd);
                if it % 2 == 0 {
                    rec.truncate(8 + 10);
                } else {
                    rec[9] ^= 0xFF;
                }
                File::options()
                    .append(true)
                    .open(&flog)
                    .unwrap()
                    .write_all(&rec)
                    .unwrap();
                injected += 1;
            }
            if it % 2 == 1 && it + 1 < iters {
                continue; // the next child recovers
            }
            let node = Node::start(Mode::FileLog, &files, &log);
            replayed += node.recovered.0;
            cut += (node.recovered.1 > 0) as usize;
            cut_bytes += node.recovered.1;
            let recs = scan_file_log(&flog).unwrap().0;
            for (t, a) in acked.iter_mut().enumerate() {
                let (k, idem) = (a.len(), crash_idem(t, a.len()));
                let logged = recs.iter().find(|r| {
                    r.1 == t && matches!(&r.2, Cmd::Accept { idem: i, .. } if *i == idem)
                });
                let id = node.handle(t).call(Cmd::Accept {
                    entity: crash_entity(k, ne),
                    idem,
                });
                if let Some(r) = logged {
                    assert_eq!(
                        id, r.0,
                        "tenant {t}: a retry of a logged key gets its original position"
                    );
                    dedup += 1;
                }
                a.push(id);
                retried += 1;
            }
            node.finish();
            check_crash(&files, &flog, &acked);
        }
        let total: usize = acked.iter().map(|a| a.len()).sum();
        let recs = scan_file_log(&flog).unwrap().0.len();
        println!(
            "| sqlite | acceptgc[filelog] crash point {point} + restart, 16 tenants with deliveries | {iters} | - | - | - | {} acked accepts this point ({total} in all), each exactly once in its outbox; {recs} log records; replayed by the parent {replayed}, by the next child {replayed_child}; {retried} unacked requests retried by the parent, {dedup} of them already logged and answered with the original position; torn tails injected {injected}, cut {cut} ({cut_bytes} B); {in_recovery} crashes inside the child's own replay; load1 {} |",
            total - before,
            load1()
        );
    }
    corruption_cases(&flog);
}

/// Damages a copy of the healthy log in one way each and starts a recovery child on it (`GC_CRASH_OPEN_ONLY=1`):
/// a torn last batch must be cut and recovery go on, everything else must stop startup. The log is restored after
/// each case.
fn corruption_cases(flog: &Path) {
    let good = std::fs::read(flog).unwrap();
    let (mut offs, mut ends, mut at) = (vec![], vec![], 0);
    while let Some(d) = decode(&good, at) {
        offs.push(at);
        at += d.5;
        if d.2 {
            ends.push(at);
        }
    }
    assert_eq!(
        at,
        good.len(),
        "the log is healthy before the corruption cases"
    );
    let (mid, next) = (offs[offs.len() / 2], offs.len() as i64 + 1);
    let rec = |seq: i64, first: i64, end: bool, tenant: usize| {
        let mut r = vec![];
        encode(
            &mut r,
            seq,
            first,
            end,
            tenant,
            &Cmd::Accept {
                entity: 1,
                idem: format!("corrupt-{seq}"),
            },
        );
        r
    };
    let near_end = offs[offs.len() - 5];
    type Damage = Box<dyn Fn(&mut Vec<u8>)>;
    let cases: Vec<(&str, bool, Damage)> = vec![
        (
            "torn length header (5 B) at the tail",
            true,
            Box::new(|b| b.extend([7, 0, 0, 0, 1])),
        ),
        (
            "record of the next batch cut short at the tail",
            true,
            Box::new(move |b| b.extend(&rec(next, next, false, 0)[..30])),
        ),
        (
            "huge len (0xFFFFFFF0) at the tail",
            true,
            Box::new(|b| {
                b.extend(0xFFFF_FFF0u32.to_le_bytes());
                b.extend([0xAB; 100]);
            }),
        ),
        (
            "zero-filled tail (4 KiB)",
            true,
            Box::new(|b| b.extend([0; 4096])),
        ),
        (
            "bad CRC in a record in the middle",
            false,
            Box::new(move |b| b[mid + 8 + 5] ^= 0xFF),
        ),
        (
            "huge len (0xFFFFFFF0) in the middle",
            false,
            Box::new(move |b| b[mid..mid + 4].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes())),
        ),
        (
            "zero-filled hole (4 KiB) in the middle",
            false,
            Box::new(move |b| b[mid..mid + 4096].fill(0)),
        ),
        (
            "bad record 5 records before the end, valid records behind it",
            false,
            Box::new(move |b| b[near_end + 8 + 5] ^= 0xFF),
        ),
        (
            "torn record, then a valid record of a later batch",
            false,
            Box::new(move |b| {
                b.extend(&rec(next, next, false, 0)[..30]);
                b.extend(rec(next + 1, next + 1, true, 0));
            }),
        ),
        (
            "bad region longer than one batch at the tail (2 MiB zeros)",
            false,
            Box::new(|b| b.extend(vec![0; 2 << 20])),
        ),
        (
            "log cut at a batch boundary halfway: outboxes ahead of the log",
            false,
            {
                let half = ends[ends.len() / 2];
                Box::new(move |b| b.truncate(half))
            },
        ),
        (
            "valid record of an unknown tenant (99)",
            false,
            Box::new(move |b| b.extend(rec(next, next, true, 99))),
        ),
    ];
    let row = |name: &str, want_cut: bool, r: &ChildRun| {
        let ok = r.status.success() && r.ready.is_some_and(|x| x.1 > 0);
        let what = if want_cut {
            assert!(ok, "{name}: cut and recovered: {}; {}", r.status, r.stderr);
            format!("cut {} B, recovery went on", r.ready.unwrap().1)
        } else {
            assert!(
                !r.status.success() && r.ready.is_none(),
                "{name}: startup stops: {}",
                r.status
            );
            let msg = r
                .stderr
                .lines()
                .skip_while(|l| !l.contains("panicked"))
                .nth(1)
                .unwrap_or("?");
            format!("startup stopped ({}): {msg}", r.status)
        };
        println!("| sqlite | acceptgc[filelog] corrupt log: {name} | 1 | - | - | - | {what} |");
    };
    let mut none = vec![vec![]; 16];
    for (name, want_cut, damage) in cases {
        let mut b = good.clone();
        damage(&mut b);
        std::fs::write(flog, &b).unwrap();
        let r = run_child(&[("GC_CRASH_OPEN_ONLY", "1".into())], None, &mut none);
        row(name, want_cut, &r);
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(flog, &good).unwrap();
    std::fs::set_permissions(flog, std::fs::Permissions::from_mode(0o000)).unwrap();
    let r = run_child(&[("GC_CRASH_OPEN_ONLY", "1".into())], None, &mut none);
    std::fs::set_permissions(flog, std::fs::Permissions::from_mode(0o644)).unwrap();
    row("unreadable log (mode 000, EACCES)", false, &r);
    std::fs::write(flog, &good).unwrap();
    let r = run_child(&[("GC_CRASH_OPEN_ONLY", "1".into())], None, &mut none);
    assert!(
        r.status.success() && r.ready == Some((0, 0)),
        "the restored log opens clean: {}",
        r.stderr
    );
}

fn check_crash(files: &[(PathBuf, PathBuf)], flog: &Path, acked: &[Vec<i64>]) {
    let (recs, valid) = scan_file_log(flog).unwrap();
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
        let rows: Vec<(i64, String)> = c
            .prepare("SELECT id, idem_key FROM mutations ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        assert_eq!(
            ids, logged,
            "outbox of tenant {t} holds exactly the logged accepts"
        );
        assert_eq!(
            ids, acked[t],
            "tenant {t}: the outbox holds exactly the acked accepts, in request order"
        );
        assert!(
            rows.iter()
                .enumerate()
                .all(|(k, r)| r.1 == crash_idem(t, k)),
            "tenant {t}: requests 0..{} are each in the outbox exactly once",
            rows.len()
        );
        if let Some(last) = recs.iter().filter(|r| r.1 == t).map(|r| r.0).max() {
            let applied: i64 = c
                .query_row("SELECT v FROM meta WHERE k='applied'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(applied, last, "tenant {t}: applied position");
        }
    }
}
