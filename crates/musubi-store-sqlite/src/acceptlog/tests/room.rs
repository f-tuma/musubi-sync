//! Zeros behind the records (docs/plan/phase3.md 3.1 and 3.2): the end of the
//! log is where its records end, whatever length the file has.

use super::*;

const ROOM: usize = 64 << 10;

fn with_room(dir: &Path) -> Options {
    let mut o = opts(dir);
    o.room = Some(ROOM as u64);
    o
}

fn segment(dir: &Path, first: u64) -> Vec<u8> {
    std::fs::read(segment_path(dir, first)).unwrap()
}

/// A command whose record ends in `n` zero bytes: the body is the last field.
fn zero_ended(pos: u64, n: usize) -> Cmd {
    let mut c = cmd(pos);
    c.body.extend(vec![0; n]);
    c
}

/// A segment with one batch, whose record ends in zeros, and the offset of the
/// first of them.
fn ends_in_zeros(n: usize) -> (Seg, usize) {
    let mut s = Seg::new(1, 7);
    let c = zero_ended(1, n);
    let start = s.b.len();
    let flags = F_BATCH_END | F_WRITE_END;
    format::encode_data(&mut s.b, s.seed, 0, flags, 1, 1, &c);
    s.last = Some((1, 1, start, s.b.len()));
    (s.pending, s.w, s.next) = (true, 1, 2);
    let first = s.b.len() - n;
    assert!(s.b[first..].iter().all(|&x| x == 0) && s.b[first - 1] != 0);
    (s, first)
}

fn open(b: &Seg) -> Vec<Record> {
    let d = tempfile::tempdir().unwrap();
    b.save(d.path());
    let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
    log.close().unwrap();
    let (log, again) = AcceptLog::open(opts(d.path())).unwrap();
    assert_eq!(again, recs, "the second open keeps the recovered log");
    log.close().unwrap();
    recs
}

/// The last record may end in zeros itself: they are its own, not the room's,
/// with and without room behind it and with its commit record.
#[test]
fn acceptlog_room_record_ending_in_zeros_is_whole() {
    let want = vec![Record {
        pos: Pos(1),
        cmd: zero_ended(1, 100),
    }];
    for commit in [false, true] {
        for room in [0, 1, ROOM] {
            let (mut s, _) = ends_in_zeros(100);
            if commit {
                s.commit();
            }
            s.b.extend(vec![0; room]);
            assert_eq!(open(&s), want, "commit {commit}, room {room}");
        }
    }
}

/// A write torn so that only zeros of its last record are missing. Where the
/// file ends there, the record is cut; with room behind it the missing bytes
/// are there, and the record is whole.
#[test]
fn acceptlog_room_record_torn_at_its_zeros() {
    for missing in [1, 60, 100] {
        let (mut s, first) = ends_in_zeros(100);
        s.b.truncate(first + 100 - missing);
        assert_eq!(open(&s), [], "{missing} missing at the end of the file");
        s.b.extend(vec![0; ROOM]);
        let recs = open(&s);
        assert_eq!(recs.len(), 1, "{missing} missing before the room");
        assert_eq!(recs[0].cmd, zero_ended(1, 100));
    }
}

/// Every kind of tail recovery cuts, with room behind it.
#[test]
fn acceptlog_room_behind_each_kind_of_tail() {
    type Tail = fn(&mut Seg);
    let tails: [(&str, Tail, u64); 9] = [
        ("no commit", |_| {}, 100),
        ("idle commit", |s| _ = s.commit(), 100),
        ("garbage", |s| s.b.extend([0x5A; 333]), 100),
        ("torn commit", |s| s.b.extend(&s.next_write(2)[..20]), 100),
        (
            "idle commit, torn write",
            |s| {
                let w = s.commit().next_write(4);
                s.b.extend(&w[..w.len() - 10]);
            },
            100,
        ),
        (
            "commit, partial batch",
            |s| {
                let rec = format::data_len(&cmd(101)) + format::data_len(&cmd(102));
                s.b.extend(&s.next_write(4)[..format::C_LEN + rec]);
            },
            100,
        ),
        (
            "bad last batch",
            |s| {
                let at = from_end(s, 2).off + format::REC_HDR + 3;
                s.b[at] ^= 0xFF;
            },
            96,
        ),
        ("cut last batch", |s| s.b.truncate(from_end(s, 1).off), 96),
        (
            "zeros in the last write, its end durable",
            |s| {
                let at = s.b.len();
                let w = s.next_write(4);
                s.b.extend(w);
                s.b[at..at + 60].fill(0);
            },
            100,
        ),
    ];
    for (name, tail, head) in tails {
        println!("{name}");
        case(
            |s| {
                tail(s);
                s.b.extend(vec![0; ROOM]);
            },
            Ok(head),
        );
    }
}

/// Zeros in place of an acknowledged batch, with room behind: its commit record
/// proves the loss, and so does any later write.
#[test]
fn acceptlog_room_lost_acknowledged_batch_is_reported() {
    // The last batch of the fixture, 97..=100, is zeroed.
    let zero = |s: &mut Seg, len: usize| {
        let (_, _, a, b) = s.last.unwrap();
        s.b[a..b].fill(0);
        assert_eq!(s.b.len(), len);
        s.b.extend(vec![0; ROOM]);
    };
    case(
        |s| {
            let len = s.commit().b.len();
            zero(s, len);
        },
        DAMAGED,
    );
    case(
        |s| {
            let lost = s.last.unwrap();
            let len = s.batch(2).b.len();
            s.last = Some(lost);
            zero(s, len);
        },
        DAMAGED,
    );
    // Nothing behind it: recovery reads the log up to the batch before. Only
    // the applied position still proves the loss (`OutboxAheadOfLog`).
    case(|s| zero(s, s.b.len()), Ok(96));
}

/// A segment before the last holds nothing behind its seal: zeros there are an
/// end that was not cut, or records lost.
#[test]
fn acceptlog_room_behind_a_sealed_segment_stops() {
    let d = tempfile::tempdir().unwrap();
    let (mut a, _) = two_segments(d.path());
    a.b.extend([0; 64]);
    a.save(d.path());
    check(d.path(), Err("DamagedSegment"));
}

/// Writes go into the room and leave the file as long as it was; a kill leaves
/// the room, the close and the next start cut it.
#[test]
fn acceptlog_room_is_overwritten_and_cut() {
    let d = tempfile::tempdir().unwrap();
    let (log, _) = AcceptLog::open(with_room(d.path())).unwrap();
    let len = HEADER_LEN + ROOM;
    assert_eq!(segment(d.path(), 1).len(), len);
    for p in 1..=20 {
        log.submit(cmd(p)).unwrap().wait().unwrap();
        assert_eq!(segment(d.path(), 1).len(), len);
    }
    let killed = tempfile::tempdir().unwrap();
    std::fs::write(segment_path(killed.path(), 1), segment(d.path(), 1)).unwrap();
    log.close().unwrap();
    let closed = segment(d.path(), 1);
    assert!(closed.len() < len / 2, "{} bytes", closed.len());

    let (log, recs) = AcceptLog::open(with_room(killed.path())).unwrap();
    assert_eq!(positions(&recs), (1..=20).collect::<Vec<_>>());
    assert_eq!(
        segment(killed.path(), 1).len(),
        closed.len(),
        "cut at the start"
    );
    log.close().unwrap();
    assert_eq!(segment(killed.path(), 21).len(), HEADER_LEN);
    check(killed.path(), Ok(20));
    check(d.path(), Ok(20));
}

/// Rotation leaves sealed segments without room, whether the commit record of
/// the last batch was written with the seal or before it.
#[test]
fn acceptlog_room_is_cut_at_rotation() {
    for idle in [Duration::ZERO, Duration::from_secs(3600)] {
        let d = tempfile::tempdir().unwrap();
        let mut o = with_room(d.path());
        o.segment_bytes = 2048;
        o.commit_idle = idle;
        let (log, _) = AcceptLog::open(o).unwrap();
        for p in 1..=100 {
            log.submit(cmd(p)).unwrap().wait().unwrap();
        }
        let files = segment_files(d.path());
        assert!(files.len() > 5, "{} segments", files.len());
        for (i, f) in files.iter().enumerate() {
            let len = std::fs::metadata(d.path().join(f)).unwrap().len() as usize;
            let last = i + 1 == files.len();
            assert_eq!(last, len > ROOM, "{f}: {len} bytes");
        }
        log.close().unwrap();
        check(d.path(), Ok(100));
    }
}

/// A `.tmp` left by a crash in the middle of a segment's creation is not a
/// segment, and the next creation of that segment replaces it.
#[test]
fn acceptlog_room_unfinished_segment_is_ignored() {
    let d = tempfile::tempdir().unwrap();
    fixture().save(d.path());
    let tmp = segment_path(d.path(), 101).with_extension("log.tmp");
    std::fs::write(&tmp, vec![0; HEADER_LEN + 2 * ROOM]).unwrap();
    check(d.path(), Ok(100));
    assert!(!tmp.exists());
}

/// A restore starts the log at a far position, where no segment of the old
/// name comes again: it removes the `.tmp` too, and nothing it does not know.
/// A restore that fails leaves everything.
#[test]
fn acceptlog_room_unfinished_segment_goes_with_a_restore() {
    let d = tempfile::tempdir().unwrap();
    let restore = |dir: &Path| {
        restore_log(&Restore {
            dir: dir.to_owned(),
            backup_log_head: 200,
            applied: vec![],
            discard_log: false,
            now: jiff::Timestamp::now(),
        })
    };
    let unfinished = |dir: &Path, pos| {
        let tmp = segment_path(dir, pos).with_extension("log.tmp");
        std::fs::write(&tmp, vec![0; HEADER_LEN + ROOM]).unwrap();
        tmp
    };

    let behind = d.path().join("behind");
    fixture().save(&behind);
    let tmp = unfinished(&behind, 101);
    let e = restore(&behind).unwrap_err();
    assert!(matches!(e, AcceptLogError::LogBehindBackup { .. }), "{e}");
    assert!(tmp.exists());

    // Killed while its first segment was made.
    let new = d.path().join("new");
    std::fs::create_dir(&new).unwrap();
    unfinished(&new, 1);
    std::fs::write(new.join("other.log.tmp"), "").unwrap();
    let r = restore(&new).unwrap().r.0;
    assert_eq!(r, 200 + RESTORE_GAP);
    let names: std::collections::BTreeSet<_> = std::fs::read_dir(&new)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let left = [
        new.join(".lock"),
        new.join("other.log.tmp"),
        segment_path(&new, r + 1),
    ];
    assert_eq!(names, left.into());
}

/// A log goes to a binary from before the room and back. `room.seg` is a log
/// with 4 KiB of room and commands 1 to 3, its writer killed. That older binary
/// opened it, appended 4 to 6 and was killed too: `older-*.seg` are its files.
/// Here the writer must still write `room.seg` up to the random ids, so the
/// older binary reads the logs of today, and both logs must open.
#[test]
fn acceptlog_room_goes_to_an_older_binary_and_back() {
    let with: &[u8] = include_bytes!("fixtures/room.seg");
    let older: [(u64, &[u8]); 2] = [
        (1, include_bytes!("fixtures/older-1.seg")),
        (4, include_bytes!("fixtures/older-4.seg")),
    ];
    let d = tempfile::tempdir().unwrap();

    let today = d.path().join("today");
    let mut o = opts(&today);
    o.room = Some(4096);
    o.commit_idle = Duration::from_secs(3600);
    let (log, _) = AcceptLog::open(o).unwrap();
    for p in 1..=3 {
        log.submit(cmd(p)).unwrap().wait().unwrap();
    }
    let written = segment(&today, 1);
    log.close().unwrap();
    for b in [with, &written] {
        let mut s = Seg::new(1, u64::from_le_bytes(b[20..28].try_into().unwrap()));
        s.batch(1).batch(1).batch(1);
        s.b.resize(HEADER_LEN + 4096, 0);
        assert!(s.b == b, "the bytes of the log changed");
    }

    for (name, files, head) in [("room", &[(1, with)][..], 3), ("older", &older, 6)] {
        let dir = d.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        for (first, b) in files {
            std::fs::write(segment_path(&dir, *first), b).unwrap();
        }
        check(&dir, Ok(head));
    }
}

#[cfg(feature = "crash-points")]
mod probed {
    use super::*;

    fn rooms(log: &AcceptLog) -> usize {
        let ev = log.events();
        ev.iter()
            .filter(|e| **e == Event::Sync(SyncKind::Room))
            .count()
    }

    /// Until the writer has added room `n` times, seen by the file's length.
    fn until_len(path: &Path, len: usize) {
        while std::fs::metadata(path).unwrap().len() as usize != len {
            std::thread::yield_now();
        }
    }

    /// Once half of the room is used, the quiet writer fills it up behind the
    /// records, with a sync of its own; before that it adds none.
    #[test]
    fn acceptlog_room_is_filled_up_when_quiet() {
        let d = tempfile::tempdir().unwrap();
        let (log, _) = AcceptLog::open(with_room(d.path())).unwrap();
        let mut c = cmd(1);
        c.body = vec![b'x'; ROOM / 2 + 1];
        let end = HEADER_LEN + format::data_len(&c);
        log.submit(c).unwrap().wait().unwrap();
        until_len(&segment_path(d.path(), 1), end + format::C_LEN + ROOM);
        log.submit(cmd(2)).unwrap().wait().unwrap();
        assert_eq!(rooms(&log), 1);
        log.close().unwrap();
        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert_eq!(positions(&recs), [1, 2]);
        log.close().unwrap();
    }

    /// A disk with no space for the room takes nothing from the log: commands
    /// before and after it are accepted, the file is as without room.
    #[test]
    fn acceptlog_room_that_does_not_fit_is_given_back() {
        let d = tempfile::tempdir().unwrap();
        let mut o = with_room(d.path());
        o.inject.disk_full = Some(ROOM / 4);
        let (log, _) = AcceptLog::open(o).unwrap();
        assert_eq!(segment(d.path(), 1).len(), HEADER_LEN);
        for p in 1..=20 {
            log.submit(cmd(p)).unwrap().wait().unwrap();
        }
        assert_eq!(log.failure(), None);
        assert!(segment(d.path(), 1).len() < ROOM / 4);
        assert_eq!(rooms(&log), 0);
        log.close().unwrap();
        check(d.path(), Ok(20));
    }

    /// Room not durable for another reason is an error of the disk, fatal like
    /// any other; what was acknowledged before it is kept.
    #[test]
    fn acceptlog_room_sync_error_stops_the_log() {
        let d = tempfile::tempdir().unwrap();
        let mut o = with_room(d.path());
        o.inject.fail_sync = Some(4); // header, batch, idle flush, room
        let (log, _) = AcceptLog::open(o).unwrap();
        let mut c = cmd(1);
        c.body = vec![b'x'; ROOM];
        log.submit(c.clone()).unwrap().wait().unwrap();
        while log.failure().is_none() {
            std::thread::yield_now();
        }
        assert!(log.close().is_err());
        let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].cmd, c);
        log.close().unwrap();
    }
}
