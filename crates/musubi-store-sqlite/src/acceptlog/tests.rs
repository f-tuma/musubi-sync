//! Accept log tests (plan K0): the recovery table of chapter 3.2 case by case
//! (`acceptlog_corruption_*`), segments (`acceptlog_segments_*`) and, with the
//! `crash-points` feature, the sync counter and recovery ordering.

use std::path::Path;

use musubi_model::TenantId;

use super::format::{self, Crc, F_BATCH_END, F_WRITE_END, HEADER_LEN, Header, TAIL_MAX};
use super::*;

const LOG: u64 = 0xA11C_E10C;

fn cmd(pos: u64) -> Cmd {
    Cmd {
        tenant: TenantId::from_u128(1 + u128::from(pos % 3)),
        kind: CmdKind::Accept {
            idem_key: format!("key-{pos}"),
            request_hash: [pos as u8; 32],
        },
        body: vec![b'x'; 60 + (pos % 7) as usize],
    }
}

fn opts(dir: &Path) -> Options {
    Options::new(dir, LOG)
}

/// One record in a [`Seg`]: offset, position (0 for a commit record).
#[derive(Debug, Clone, Copy)]
struct At {
    off: usize,
    pos: u64,
}

/// A segment written record by record the way the writer writes it.
struct Seg {
    h: Header,
    seed: Crc,
    b: Vec<u8>,
    w: u32,
    next: u64,
    /// Last batch: first, last position, byte range.
    last: Option<(u64, u64, usize, usize)>,
    pending: bool,
    recs: Vec<At>,
}

impl Seg {
    fn new(first_pos: u64, seg_id: u64) -> Seg {
        Seg::of_log(LOG, first_pos, seg_id)
    }

    fn of_log(log_id: u64, first_pos: u64, seg_id: u64) -> Seg {
        let h = Header {
            log_id,
            seg_id,
            first_pos,
        };
        Seg {
            h,
            seed: Crc::seeded(log_id, seg_id),
            b: format::encode_header(h).to_vec(),
            w: 0,
            next: first_pos,
            last: None,
            pending: false,
            recs: vec![],
        }
    }

    fn push_commit(&mut self, flags: u8, crc_xor: u32) {
        let (first, last, s, e) = self.last.unwrap();
        let crc = self.seed.update(&self.b[s..e]).finish() ^ crc_xor;
        let off = self.b.len();
        format::encode_commit(&mut self.b, self.seed, self.w, flags, first, last, crc);
        self.recs.push(At { off, pos: 0 });
        self.pending = false;
    }

    /// One write: `C` of the previous batch (if not written yet) and a batch of `n` records.
    fn batch(&mut self, n: usize) -> &mut Self {
        if self.pending {
            self.push_commit(0, 0);
        }
        let (first, start) = (self.next, self.b.len());
        for i in 0..n {
            let off = self.b.len();
            let flags = if i + 1 == n {
                F_BATCH_END | F_WRITE_END
            } else {
                0
            };
            format::encode_data(
                &mut self.b,
                self.seed,
                self.w,
                flags,
                self.next,
                first,
                &cmd(self.next),
            );
            self.recs.push(At {
                off,
                pos: self.next,
            });
            self.next += 1;
        }
        self.last = Some((first, self.next - 1, start, self.b.len()));
        self.pending = true;
        self.w += 1;
        self
    }

    /// A standalone `C` (idle flush or seal), as its own write.
    fn commit(&mut self) -> &mut Self {
        self.push_commit(F_WRITE_END, 0);
        self.w += 1;
        self
    }

    /// The bytes the next write `C(last) + batch of n` would add, without adding them.
    fn next_write(&self, n: usize) -> Vec<u8> {
        let mut s = Seg {
            h: self.h,
            seed: self.seed,
            b: self.b.clone(),
            w: self.w,
            next: self.next,
            last: self.last,
            pending: self.pending,
            recs: vec![],
        };
        s.batch(n);
        s.b[self.b.len()..].to_vec()
    }

    fn save(&self, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(super::segment_path(dir, self.h.first_pos), &self.b).unwrap();
    }
}

/// 40 batches of 1 to 4 records (100 records), each batch's `C` in the next
/// write; the last batch (positions 97..=100) has no `C`.
fn fixture() -> Seg {
    let mut s = Seg::new(1, 7);
    for i in 0..40 {
        s.batch([2, 3, 1, 4][i % 4]);
    }
    assert_eq!(s.next, 101);
    s
}

fn positions(r: &[Record]) -> Vec<u64> {
    r.iter().map(|r| r.pos.0).collect()
}

/// Opens `dir` and checks the outcome: `Ok(head)` keeps exactly positions
/// `1..=head` with their commands, and a second open finds the same log, now
/// sealed (the formerly last segment must pass the non-last rules).
fn check(dir: &Path, want: Result<u64, &str>) {
    let got = AcceptLog::open(opts(dir));
    match (got, want) {
        (Ok((log, recs)), Ok(head)) => {
            assert_eq!(positions(&recs), (1..=head).collect::<Vec<_>>());
            for r in &recs {
                assert_eq!(r.cmd, cmd(r.pos.0));
            }
            log.close().unwrap();
            let (log, again) = AcceptLog::open(opts(dir)).unwrap();
            assert_eq!(again, recs, "the second open keeps the recovered log");
            let t = log.submit(cmd(head + 1)).unwrap();
            assert_eq!(t.wait().unwrap(), Pos(head + 1), "positions continue");
            log.close().unwrap();
        }
        (Err(e), Err(name)) => {
            let dbg = format!("{e:?}");
            assert!(dbg.starts_with(name), "want {name}, got {dbg}");
        }
        (Ok((_, recs)), Err(name)) => {
            panic!("want {name}, recovered {} records", recs.len())
        }
        (Err(e), Ok(head)) => panic!("want head {head}, got {e}"),
    }
}

fn case(f: impl FnOnce(&mut Seg), want: Result<u64, &str>) {
    let d = tempfile::tempdir().unwrap();
    let mut s = fixture();
    f(&mut s);
    s.save(d.path());
    check(d.path(), want);
}

/// Offset of the first byte of the n-th record from the end (1 = last).
fn from_end(s: &Seg, n: usize) -> At {
    s.recs[s.recs.len() - n]
}

const DAMAGED: Result<u64, &str> = Err("DamagedAckedBatch");

// The spike's corruption cases (acceptgc.rs, corruption_cases).

#[test]
fn acceptlog_corruption_torn_length_header_at_tail_is_cut() {
    case(|s| s.b.extend([7, 0, 0, 0, 1]), Ok(100));
}

#[test]
fn acceptlog_corruption_next_write_cut_short_is_cut() {
    case(
        |s| {
            let w = s.next_write(3);
            s.b.extend(&w[..format::C_LEN + 30]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_huge_length_at_tail_is_cut() {
    case(
        |s| {
            s.b.extend(0xFFFF_FFF0u32.to_le_bytes());
            s.b.extend([0xAB; 100]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_zero_tail_is_cut() {
    case(|s| s.b.extend([0; 4096]), Ok(100));
}

/// The spike stopped on this; with one write as the bound (plan K0) a zero
/// region shorter than `max_write` behind the data is a torn write.
#[test]
fn acceptlog_corruption_two_mib_zero_tail_is_cut() {
    case(|s| s.b.extend(vec![0; 2 << 20]), Ok(100));
}

#[test]
fn acceptlog_corruption_bad_crc_in_the_middle_stops() {
    case(
        |s| {
            let r = s.recs[s.recs.len() / 2];
            s.b[r.off + format::REC_HDR + 5] ^= 0xFF;
        },
        DAMAGED,
    );
}

#[test]
fn acceptlog_corruption_huge_length_in_the_middle_stops() {
    case(
        |s| {
            let o = s.recs[s.recs.len() / 2].off;
            s.b[o..o + 4].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        },
        DAMAGED,
    );
}

#[test]
fn acceptlog_corruption_zero_hole_in_the_middle_stops() {
    case(
        |s| {
            let o = s.recs[s.recs.len() / 2].off;
            assert!(o + 4096 < s.b.len() - 1000);
            s.b[o..o + 4096].fill(0);
        },
        DAMAGED,
    );
}

#[test]
fn acceptlog_corruption_bad_record_before_valid_records_stops() {
    case(
        |s| {
            let r = from_end(s, 8);
            s.b[r.off + format::REC_HDR + 5] ^= 0xFF;
        },
        DAMAGED,
    );
}

#[test]
fn acceptlog_corruption_torn_record_then_a_later_write_stops() {
    case(
        |s| {
            let mut later = fixture();
            later.batch(2).batch(2);
            let n = s.b.len();
            let w1 = later.recs.len() - 6; // C(97..=100) of write 41
            let w2 = later.recs.len() - 3; // C(101..=102) of write 42
            let torn = &later.b[later.recs[w1].off..later.recs[w1].off + 30];
            let tail = later.b[later.recs[w2].off..].to_vec();
            assert_eq!(later.recs[w1].off, n);
            s.b.extend(torn);
            s.b.extend(tail);
        },
        DAMAGED,
    );
}

// Plan K0: the new cases.

#[test]
fn acceptlog_corruption_commit_not_matching_its_batch_stops() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Seg::new(1, 7);
    s.batch(3);
    s.push_commit(0, 1); // C(1..=3) with a wrong batch CRC, valid itself
    s.pending = false;
    let w = s.next_write(2);
    s.b.extend(w);
    s.save(d.path());
    let e = AcceptLog::open(opts(d.path())).err().unwrap();
    assert!(
        matches!(&e, AcceptLogError::DamagedAckedBatch { what, .. } if what.contains("does not match")),
        "{e:?}"
    );
}

#[test]
fn acceptlog_corruption_damaged_last_batch_covered_by_commit_stops() {
    case(
        |s| {
            s.commit(); // idle flush: C(97..=100)
            let r = from_end(s, 2); // a record of batch 97..=100
            s.b[r.off + format::REC_HDR + 1] ^= 0x01;
        },
        DAMAGED,
    );
}

#[test]
fn acceptlog_corruption_last_batch_without_commit_is_kept() {
    case(|_| {}, Ok(100));
}

#[test]
fn acceptlog_corruption_garbage_after_the_last_batch_is_cut() {
    case(|s| s.b.extend([0x5A; 333]), Ok(100));
}

#[test]
fn acceptlog_corruption_torn_commit_at_the_start_of_the_last_write_is_cut() {
    case(
        |s| {
            let w = s.next_write(2);
            s.b.extend(&w[..20]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_idle_commit_then_torn_write_cuts_both() {
    case(
        |s| {
            s.commit();
            let w = s.next_write(4);
            s.b.extend(&w[..w.len() - 10]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_commit_then_partial_batch_cuts_both() {
    case(
        |s| {
            let w = s.next_write(4);
            // C(97..=100) and the first two whole records of batch 101..=104.
            let rec = format::data_len(&cmd(101)) + format::data_len(&cmd(102));
            s.b.extend(&w[..format::C_LEN + rec]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_bad_last_batch_with_nothing_later_is_cut() {
    case(
        |s| {
            let r = from_end(s, 2);
            s.b[r.off + format::REC_HDR + 3] ^= 0xFF;
        },
        Ok(96),
    );
}

#[test]
fn acceptlog_corruption_incomplete_last_batch_is_cut() {
    case(
        |s| {
            let r = from_end(s, 1);
            s.b.truncate(r.off);
        },
        Ok(96),
    );
}

#[test]
fn acceptlog_corruption_tail_longer_than_one_write_stops() {
    case(|s| s.b.extend(vec![0; TAIL_MAX + 1]), Err("TailTooLong"));
}

/// Old blocks of a deleted segment behind the data: whole records of another
/// segment, with later positions and writes, fail under this segment's seed.
#[test]
fn acceptlog_corruption_old_blocks_of_another_segment_are_cut() {
    case(
        |s| {
            let mut other = fixture();
            other.h.seg_id = 99;
            let mut old = Seg::new(1, 99);
            for i in 0..42 {
                old.batch([2, 3, 1, 4][i % 4]);
            }
            let from = old.recs.iter().position(|r| r.pos == 101).unwrap();
            s.b.extend(&old.b[old.recs[from].off..]);
        },
        Ok(100),
    );
}

#[test]
fn acceptlog_corruption_unknown_format_version_stops() {
    case(
        |s| {
            s.b[8] = 2;
            let crc = Crc::new().update(&s.b[..36]).finish();
            s.b[36..40].copy_from_slice(&crc.to_le_bytes());
        },
        Err("Version"),
    );
}

#[test]
fn acceptlog_corruption_unreadable_segment_stops() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    fixture().save(d.path());
    let p = super::segment_path(d.path(), 1);
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
    let r = AcceptLog::open(opts(d.path()));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(r, Err(AcceptLogError::Io(_))), "EACCES stops");
    check(d.path(), Ok(100));
}

// Segments.

/// Two segments: 1..=10 sealed, then 11..=20 whose last batch has no `C`.
fn two_segments(dir: &Path) -> (Seg, Seg) {
    let mut a = Seg::new(1, 1);
    a.batch(4).batch(6).commit();
    let mut b = Seg::new(11, 2);
    b.batch(5).batch(5);
    a.save(dir);
    b.save(dir);
    (a, b)
}

#[test]
fn acceptlog_segments_continue_across_files() {
    let d = tempfile::tempdir().unwrap();
    two_segments(d.path());
    check(d.path(), Ok(20));
}

#[test]
fn acceptlog_corruption_damaged_sealed_segment_stops() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, _) = two_segments(d.path());
    let r = a.recs[a.recs.len() - 1]; // its C
    a.b[r.off + format::REC_HDR] ^= 1;
    a.save(d.path());
    check(d.path(), Err("DamagedSegment"));
}

#[test]
fn acceptlog_corruption_unsealed_segment_before_the_last_stops() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, _) = two_segments(d.path());
    let r = a.recs[a.recs.len() - 1];
    a.b.truncate(r.off);
    a.save(d.path());
    check(d.path(), Err("DamagedSegment"));
}

#[test]
fn acceptlog_corruption_bad_header_before_the_last_stops() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, _) = two_segments(d.path());
    a.b[20] ^= 1;
    a.save(d.path());
    check(d.path(), Err("DamagedSegment"));
}

#[test]
fn acceptlog_corruption_gap_between_segments_stops() {
    let d = tempfile::tempdir().unwrap();
    two_segments(d.path());
    std::fs::remove_file(super::segment_path(d.path(), 11)).unwrap();
    let mut c = Seg::new(12, 3);
    c.batch(2);
    c.save(d.path());
    check(d.path(), Err("Gap"));
}

#[test]
fn acceptlog_segments_foreign_log_stops() {
    let d = tempfile::tempdir().unwrap();
    two_segments(d.path());
    let mut b = Seg::new(11, 2);
    b.batch(5).batch(5).commit();
    b.save(d.path());
    let mut c = Seg::of_log(LOG + 1, 21, 3);
    c.batch(2);
    c.save(d.path());
    check(d.path(), Err("ForeignLog"));
}

#[test]
fn acceptlog_segments_torn_last_header_is_an_empty_segment() {
    for torn in [vec![0u8; HEADER_LEN], fixture().b[..20].to_vec(), vec![]] {
        let d = tempfile::tempdir().unwrap();
        two_segments(d.path());
        let mut b = Seg::new(11, 2);
        b.batch(5).batch(5).commit();
        b.save(d.path());
        std::fs::write(super::segment_path(d.path(), 21), &torn).unwrap();
        check(d.path(), Ok(20));
    }
}

/// The only segment, empty or with a torn header, is replaced in place and
/// keeps the head its name gives: the state after maintenance deleted every
/// older segment, or the first start after a restore.
#[test]
fn acceptlog_segments_only_empty_segment_keeps_the_head() {
    let header_only = {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path());
        o.first_pos = Pos(21);
        AcceptLog::open(o).unwrap().0.close().unwrap();
        std::fs::read(super::segment_path(d.path(), 21)).unwrap()
    };
    assert_eq!(header_only.len(), HEADER_LEN);
    for b in [
        header_only,
        vec![0u8; HEADER_LEN],
        fixture().b[..20].to_vec(),
        vec![],
    ] {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(super::segment_path(d.path(), 21), &b).unwrap();
        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert!(recs.is_empty());
        assert_eq!(log.submit(cmd(21)).unwrap().wait().unwrap(), Pos(21));
        log.close().unwrap();
        let mut names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".lock", "seg-00000000000000000021.log"]);
    }
}

/// A bad header with bytes behind it is not a header write cut short.
#[test]
fn acceptlog_corruption_bad_last_header_with_data_stops() {
    case(|s| s.b[20] ^= 1, Err("DamagedSegment"));
}

fn segment_files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("seg-"))
        .collect();
    v.sort();
    v
}

#[test]
fn acceptlog_segments_rotate_by_size() {
    let d = tempfile::tempdir().unwrap();
    let mut o = opts(d.path());
    o.segment_bytes = 2048;
    let (log, recs) = AcceptLog::open(o.clone()).unwrap();
    assert!(recs.is_empty());
    for p in 1..=100 {
        assert_eq!(log.submit(cmd(p)).unwrap().wait().unwrap(), Pos(p));
    }
    log.close().unwrap();
    let n = segment_files(d.path()).len();
    assert!(n > 5, "{n} segments");
    let (log, recs) = AcceptLog::open(o).unwrap();
    assert_eq!(positions(&recs), (1..=100).collect::<Vec<_>>());
    log.close().unwrap();
}

/// Time rotation waits for the first record: an empty segment never rotates,
/// however old; a segment with a batch rotates on the next batch.
#[test]
fn acceptlog_segments_empty_segment_does_not_rotate_by_age() {
    let d = tempfile::tempdir().unwrap();
    let mut o = opts(d.path());
    o.segment_age = Duration::ZERO;
    let (log, _) = AcceptLog::open(o.clone()).unwrap();
    log.close().unwrap();
    let (log, _) = AcceptLog::open(o.clone()).unwrap();
    assert_eq!(segment_files(d.path()), ["seg-00000000000000000001.log"]);
    log.submit(cmd(1)).unwrap().wait().unwrap();
    assert_eq!(segment_files(d.path()).len(), 1);
    log.submit(cmd(2)).unwrap().wait().unwrap();
    assert_eq!(
        segment_files(d.path()),
        [
            "seg-00000000000000000001.log",
            "seg-00000000000000000002.log"
        ]
    );
    log.close().unwrap();
    let (log, recs) = AcceptLog::open(o).unwrap();
    assert_eq!(positions(&recs), [1, 2]);
    log.close().unwrap();
}

#[test]
fn acceptlog_segments_lock_and_limits() {
    let d = tempfile::tempdir().unwrap();
    let (log, _) = AcceptLog::open(opts(d.path())).unwrap();
    assert!(matches!(
        AcceptLog::open(opts(d.path())),
        Err(AcceptLogError::Locked(_))
    ));
    let mut big = cmd(1);
    big.body = vec![0; format::MAX_BATCH_BYTES];
    assert!(matches!(log.submit(big), Err(AcceptLogError::TooLarge(_))));
    log.close().unwrap();
}

/// A lock file that cannot be opened is an I/O error, not `Locked`. A
/// directory in its place fails the open even for root, unlike a read-only
/// parent.
#[test]
fn acceptlog_lock_open_failure_is_io() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join(".lock")).unwrap();
    assert!(matches!(
        AcceptLog::open(opts(d.path())),
        Err(AcceptLogError::Io(_))
    ));
}

/// Concurrent submitters: every acknowledged command is in the log once, at
/// its position, in submit order.
#[test]
fn acceptlog_concurrent_submits_recover_in_order() {
    let d = tempfile::tempdir().unwrap();
    let (log, _) = AcceptLog::open(opts(d.path())).unwrap();
    let acked: Vec<(u64, Cmd)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..16u64)
            .map(|t| {
                let log = &log;
                s.spawn(move || {
                    (0..50u64)
                        .map(|i| {
                            let c = cmd(t * 1000 + i);
                            (log.submit(c.clone()).unwrap().wait().unwrap().0, c)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    log.close().unwrap();
    let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
    assert_eq!(positions(&recs), (1..=800).collect::<Vec<_>>());
    for (pos, c) in acked {
        assert_eq!(recs[pos as usize - 1].cmd, c);
    }
    log.close().unwrap();
}

#[cfg(feature = "crash-points")]
mod probed {
    use super::*;

    fn count(ev: &[Event], e: Event) -> usize {
        ev.iter().filter(|x| **x == e).count()
    }

    /// Recovery reports which row of the table in plan 3.2 it found (the
    /// power-loss test counts them).
    #[test]
    fn acceptlog_tail_state_names_the_row() {
        let state = |f: &dyn Fn(&mut Seg)| {
            let d = tempfile::tempdir().unwrap();
            let mut s = fixture();
            f(&mut s);
            s.save(d.path());
            let (log, _) = AcceptLog::open(opts(d.path())).unwrap();
            let ev = log.events();
            log.close().unwrap();
            let tails: Vec<TailState> = ev
                .iter()
                .filter_map(|e| match e {
                    Event::Tail(t) => Some(*t),
                    _ => None,
                })
                .collect();
            assert_eq!(tails.len(), 1, "{ev:?}");
            tails[0]
        };
        use TailState::*;
        assert_eq!(state(&|_| {}), NoCommit);
        assert_eq!(state(&|s| s.b.extend([0x5A; 333])), TornAfterBatch);
        assert_eq!(state(&|s| s.b.extend([0; 4096])), TornAfterBatch);
        let torn_c = |s: &mut Seg| {
            let w = s.next_write(2);
            s.b.extend(&w[..20]);
        };
        assert_eq!(state(&torn_c), TornAfterBatch);
        assert_eq!(
            state(&|s| {
                s.commit();
            }),
            Sealed
        );
        let idle_torn = |s: &mut Seg| {
            s.commit();
            let w = s.next_write(4);
            s.b.extend(&w[..w.len() - 10]);
        };
        assert_eq!(state(&idle_torn), CommitThenTornWrite);
        let partial = |s: &mut Seg| {
            let w = s.next_write(4);
            let rec = format::data_len(&cmd(101)) + format::data_len(&cmd(102));
            s.b.extend(&w[..format::C_LEN + rec]);
        };
        assert_eq!(state(&partial), CommitThenPartialBatch);
        assert_eq!(
            state(&|s| {
                s.b.truncate(HEADER_LEN + 7);
            }),
            NoBatch
        );
        assert_eq!(
            state(&|s| {
                s.b.truncate(HEADER_LEN - 3);
            }),
            TornHeader
        );
    }

    /// Under continuous load from 16 tenants, `fdatasync` calls are batches +
    /// idle flushes + seals (+ segment headers), and no acknowledgement waits
    /// for a commit record: the sync right before every `Acked` is the batch's.
    #[test]
    fn acceptlog_one_sync_per_batch() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path());
        o.segment_bytes = 256 << 10;
        let (log, _) = AcceptLog::open(o).unwrap();
        std::thread::scope(|s| {
            for t in 0..16u64 {
                let log = &log;
                s.spawn(move || {
                    for i in 0..200u64 {
                        let mut c = cmd(i);
                        c.tenant = TenantId::from_u128(u128::from(t) + 1);
                        log.submit(c).unwrap().wait().unwrap();
                    }
                });
            }
        });
        let ev = log.events();
        log.close().unwrap();
        let syncs: Vec<SyncKind> = ev
            .iter()
            .filter_map(|e| match e {
                Event::Sync(k) => Some(*k),
                _ => None,
            })
            .collect();
        let batches = count(&ev, Event::Sync(SyncKind::Batch));
        let acked: usize = ev
            .iter()
            .filter_map(|e| match e {
                Event::Acked(n) => Some(*n),
                _ => None,
            })
            .sum();
        assert_eq!(acked, 3200);
        assert_eq!(
            batches,
            ev.iter().filter(|e| matches!(e, Event::Acked(_))).count()
        );
        let other = syncs.len() - batches;
        assert_eq!(
            other,
            count(&ev, Event::Sync(SyncKind::Idle))
                + count(&ev, Event::Sync(SyncKind::Seal))
                + count(&ev, Event::Sync(SyncKind::Header))
        );
        for (i, e) in ev.iter().enumerate() {
            if matches!(e, Event::Acked(_)) {
                let before = ev[..i].iter().rev().find(|e| matches!(e, Event::Sync(_)));
                assert_eq!(before, Some(&Event::Sync(SyncKind::Batch)), "event {i}");
            }
        }
        println!(
            "3200 commands, {batches} batches, {} idle flushes, {} seals",
            count(&ev, Event::Sync(SyncKind::Idle)),
            count(&ev, Event::Sync(SyncKind::Seal))
        );
    }

    /// A batch written but not synced (`fdatasync` fails, as a crash after
    /// `write`): the batch is lost to its caller, the log stops; on restart the
    /// whole batch is kept, made durable by the seal, and a new segment
    /// starting at `w = 0` exists before anything is acknowledged.
    #[test]
    fn acceptlog_flush_after_recovery() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path());
        o.inject.fail_sync = Some(2); // 1 is the header of the first segment
        let (log, _) = AcceptLog::open(o).unwrap();
        assert!(matches!(
            log.submit(cmd(1)).unwrap().wait(),
            Err(AcceptLogError::Failed(_))
        ));
        assert!(log.failure().unwrap().contains("injected fdatasync"));
        assert!(matches!(log.submit(cmd(2)), Err(AcceptLogError::Failed(_))));
        assert!(log.close().is_err());

        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert_eq!(positions(&recs), [1]);
        assert_eq!(
            log.events(),
            [
                Event::Tail(TailState::NoCommit),
                Event::Sync(SyncKind::Seal),
                Event::Sync(SyncKind::Header),
                Event::DirSync
            ]
        );
        assert_eq!(log.submit(cmd(2)).unwrap().wait().unwrap(), Pos(2));
        assert_eq!(
            log.events()[4..6],
            [Event::Sync(SyncKind::Batch), Event::Acked(1)]
        );
        log.close().unwrap();
        let b = std::fs::read(super::super::segment_path(d.path(), 2)).unwrap();
        let format::HeaderRead::Valid(h) = format::decode_header(&b) else {
            panic!("header")
        };
        let r = format::decode(&b, HEADER_LEN, Crc::seeded(h.log_id, h.seg_id)).unwrap();
        assert_eq!(r.w, 0);
        assert!(matches!(r.body, format::Body::Data { pos: 2, .. }));
    }

    /// A short write is fatal; restart cuts the torn write and reuses its
    /// position, which was never acknowledged.
    #[test]
    fn acceptlog_short_write_stops_the_log() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(d.path());
        o.inject.short_write = Some(3); // 1: header, 2: batch 1, 3: C(1) + batch 2
        // No idle flush may take write 3 before batch 2 does.
        o.commit_idle = std::time::Duration::from_secs(3600);
        let (log, _) = AcceptLog::open(o).unwrap();
        log.submit(cmd(1)).unwrap().wait().unwrap();
        assert!(log.submit(cmd(2)).unwrap().wait().is_err());
        assert!(log.submit(cmd(3)).is_err());
        assert!(log.close().is_err());
        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert_eq!(positions(&recs), [1]);
        assert!(log.events().contains(&Event::Truncate));
        assert_eq!(log.submit(cmd(2)).unwrap().wait().unwrap(), Pos(2));
        log.close().unwrap();
    }
}
