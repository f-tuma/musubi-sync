//! `kill -9` of a process writing the accept log (plan K0, 3.2).
//!
//! The test binary re-runs itself as the child (`accept_crash_child`, a no-op
//! unless `MUSUBI_AL_DIR` is set). Four child threads submit commands one at a
//! time and print `acked <pos> <tid> <seq>` after each acknowledgement. A round
//! kills the child either after a number of acknowledgements or parked at a
//! named crash point (`MUSUBI_CRASH_AT`). Every crash point is one the child
//! is sure to reach: batch writes and rotations by the volume it submits, the
//! idle flush and the room by going idle (`MUSUBI_AL_STOP`: each thread stops
//! after that many commands and the child waits to be killed). The parent recovers a copy of the
//! directory, so the child of the next round runs recovery on the original.
//! `MUSUBI_CRASH_ROUNDS` overrides the 200 rounds (the nightly job runs more).
//! `accept_crash_replace` kills recovery while it replaces the only segment.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use musubi_model::TenantId;
use musubi_model::store::Pos;
use musubi_model::store::{Cmd, CmdKind};
use musubi_store_sqlite::acceptlog::{AcceptLog, Event, Options, Record, SyncKind};

const LOG: u64 = 0x5EED_0A11;
const THREADS: u64 = 4;
/// Commands per child thread; a child that gets this far without being
/// killed exits, so a crash point it never reaches fails the round.
const PER_THREAD: u64 = 5000;

fn cmd(tid: u64, seq: u64) -> Cmd {
    Cmd {
        tenant: TenantId::from_u128(u128::from(tid) + 1),
        kind: CmdKind::Accept {
            idem_key: format!("{tid}-{seq}"),
            request_hash: [0; 32],
        },
        body: format!("{tid}:{seq}").into_bytes(),
    }
}

fn opts(dir: &Path) -> Options {
    let mut o = Options::new(dir, LOG);
    o.segment_bytes = 8 << 10;
    // A segment outgrows it: records go over the zeros first, then past them.
    o.room = Some(4 << 10);
    o
}

#[test]
fn accept_crash_child() {
    let Ok(dir) = std::env::var("MUSUBI_AL_DIR") else {
        return;
    };
    let round: u64 = std::env::var("MUSUBI_AL_ROUND").unwrap().parse().unwrap();
    let mut o = opts(Path::new(&dir));
    if std::env::var("MUSUBI_AL_IDLE0").is_ok() {
        o.commit_idle = Duration::ZERO;
    }
    if std::env::var("MUSUBI_AL_ONE_SEGMENT").is_ok() {
        o.segment_bytes = 64 << 20;
    }
    let stop: Option<u64> = std::env::var("MUSUBI_AL_STOP")
        .ok()
        .map(|n| n.parse().unwrap());
    let (log, _) = AcceptLog::open(o).unwrap();
    // libtest prints "test accept_crash_child ... " before this, without a newline.
    println!("ready");
    std::thread::scope(|s| {
        for t in 0..THREADS {
            let log = &log;
            s.spawn(move || {
                let tid = round * THREADS + t;
                for seq in 0..stop.unwrap_or(PER_THREAD) {
                    let pos = log.submit(cmd(tid, seq)).unwrap().wait().unwrap();
                    println!("acked {} {tid} {seq}", pos.0);
                }
            });
        }
    });
    if stop.is_some() {
        // Idle with the last batch's commit record unwritten and, in one
        // segment, the room used up: the writer flushes the record after
        // `commit_idle`, then adds room, and parks at the crash point.
        loop {
            std::thread::park();
        }
    }
    log.close().unwrap();
}

/// How a round ends.
#[derive(Debug, Clone, Copy)]
enum Kill {
    /// After this many acknowledgements.
    Acked(u64),
    /// Parked at the n-th pass through a crash point.
    At(&'static str, u64),
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_name() != ".lock" {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// Recovers a copy of `dir` and checks it against everything acknowledged.
/// Also says whether recovery sealed a batch in the last segment (so the next
/// child passes `acceptlog-recover-cut`).
fn check(
    dir: &Path,
    round: u64,
    acked: &HashMap<u64, (u64, u64)>,
    before: &[Record],
) -> (Vec<Record>, bool) {
    let scratch = tempfile::tempdir().unwrap();
    copy_dir(dir, scratch.path());
    let (log, recs) = AcceptLog::open(opts(scratch.path())).unwrap();
    let sealed = log.events().first() == Some(&Event::Sync(SyncKind::Seal));
    log.close().unwrap();
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r.pos.0, i as u64 + 1, "round {round}: positions");
    }
    assert!(
        recs.starts_with(before),
        "round {round}: recovered records changed"
    );
    for (pos, (tid, seq)) in acked {
        let r = recs
            .get(*pos as usize - 1)
            .unwrap_or_else(|| panic!("round {round}: acknowledged position {pos} lost"));
        assert_eq!(r.cmd, cmd(*tid, *seq), "round {round}: position {pos}");
    }
    // Every thread submits its next command only after the previous one is
    // acknowledged: its commands are in the log in order, without gaps.
    let mut next: HashMap<u64, u64> = HashMap::new();
    for r in &recs {
        let body = String::from_utf8(r.cmd.body.clone()).unwrap();
        let (tid, seq) = body.split_once(':').unwrap();
        let (tid, seq): (u64, u64) = (tid.parse().unwrap(), seq.parse().unwrap());
        assert!(tid < (round + 1) * THREADS, "round {round}: unknown thread");
        let n = next.entry(tid).or_default();
        assert_eq!(seq, *n, "round {round}: thread {tid}");
        assert_eq!(r.cmd, cmd(tid, seq));
        *n += 1;
    }
    (recs, sealed)
}

#[test]
fn accept_crash() {
    let rounds: u64 = std::env::var("MUSUBI_CRASH_ROUNDS").map_or(200, |r| r.parse().unwrap());
    let d = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut rng = jiff::Timestamp::now().as_nanosecond() as u64 | 1;
    println!("seed {rng}");
    let mut rand = |n: u64| {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (rng >> 33) % n
    };
    let mut recs: Vec<Record> = vec![];
    let mut sealed = false;
    let mut points: HashMap<&str, u64> = HashMap::new();
    for round in 0..rounds {
        let kill = match round % 11 {
            1 if sealed => Kill::At("acceptlog-recover-cut", 1),
            0 | 1 | 4 => Kill::Acked(1 + rand(300)),
            2 => Kill::At("acceptlog-before-write", 2 + rand(60)),
            3 => Kill::At("acceptlog-after-write", 2 + rand(60)),
            5 => Kill::At("acceptlog-after-sync", 2 + rand(60)),
            6 => Kill::At("acceptlog-idle-flush", 1),
            7 => Kill::At("acceptlog-rotate-sealed", 1 + rand(3)),
            8 => Kill::At("acceptlog-segment-created", 1 + rand(3)),
            9 => Kill::At("acceptlog-segment-replace", 1 + rand(3)),
            _ => Kill::At("acceptlog-room-written", 1),
        };
        let mut c = Command::new(&exe);
        c.args([
            "accept_crash_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MUSUBI_AL_DIR", d.path())
        .env("MUSUBI_AL_ROUND", round.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        if let Kill::At(name, n) = kill {
            c.env("MUSUBI_CRASH_AT", format!("{name}:{n}"));
            if name == "acceptlog-idle-flush" {
                // Idle flushes may also come earlier, between batches.
                c.env("MUSUBI_AL_IDLE0", "1")
                    .env("MUSUBI_AL_STOP", (1 + rand(30)).to_string());
            }
            if name == "acceptlog-room-written" {
                // 120 records are longer than the room.
                c.env("MUSUBI_AL_ONE_SEGMENT", "1")
                    .env("MUSUBI_AL_STOP", (30 + rand(30)).to_string());
            }
        }
        let mut child = c.spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for l in out.lines() {
                let l = l.unwrap();
                if let Some(a) = l.strip_prefix("acked ") {
                    let v: Vec<u64> = a.split(' ').map(|x| x.parse().unwrap()).collect();
                    if tx.send((v[0], (v[1], v[2]))).is_err() {
                        break;
                    }
                }
            }
        });
        let mut acked = HashMap::new();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        match kill {
            Kill::Acked(n) => {
                while (acked.len() as u64) < n {
                    let (pos, c) = rx
                        .recv()
                        .unwrap_or_else(|_| panic!("round {round}: child exited"));
                    acked.insert(pos, c);
                }
            }
            Kill::At(name, _) => {
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = err.read_line(&mut line).unwrap();
                    if n == 0 {
                        let mut out = String::new();
                        while let Ok((p, _)) = rx.recv() {
                            out += &format!("{p} ");
                        }
                        panic!("round {round}: child exited before {kill:?}; acked {out}");
                    }
                    if line.trim_end() == format!("musubi-crashpoint: {name}") {
                        break;
                    }
                }
                *points.entry(name).or_default() += 1;
            }
        }
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        reader.join().unwrap();
        acked.extend(rx.try_iter());
        (recs, sealed) = check(d.path(), round, &acked, &recs);
    }
    assert!(
        recs.len() as u64 > rounds,
        "children made too little progress: {} records",
        recs.len()
    );
    let segs = std::fs::read_dir(d.path()).unwrap().count() - 1;
    println!(
        "{rounds} kills, {} records in {segs} segments, points {points:?}",
        recs.len()
    );
}

/// Recovery replaces an empty only segment (as after maintenance deleted
/// every older one, or the first start after a restore); a kill on either
/// side of the rename leaves one valid segment and the log head.
#[test]
fn accept_crash_replace() {
    let exe = std::env::current_exe().unwrap();
    for point in ["acceptlog-segment-replace", "acceptlog-segment-created"] {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path());
        o.first_pos = Pos(41);
        AcceptLog::open(o).unwrap().0.close().unwrap();
        let mut child = Command::new(&exe)
            .args(["accept_crash_child", "--exact", "--nocapture"])
            .env("MUSUBI_AL_DIR", d.path())
            .env("MUSUBI_AL_ROUND", "0")
            .env("MUSUBI_CRASH_AT", format!("{point}:1"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let err = BufReader::new(child.stderr.take().unwrap());
        let parked = err
            .lines()
            .map(Result::unwrap)
            .any(|l| l == format!("musubi-crashpoint: {point}"));
        assert!(parked, "the child never reached {point}");
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert!(recs.is_empty(), "{point}");
        assert_eq!(
            log.submit(cmd(0, 0)).unwrap().wait().unwrap(),
            Pos(41),
            "{point}: the head survives"
        );
        log.close().unwrap();
    }
}
