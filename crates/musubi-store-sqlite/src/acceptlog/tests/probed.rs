//! What recovery and the writer report to a probe.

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
    // Zeros are room, not a torn write.
    assert_eq!(state(&|s| s.b.extend([0; 4096])), NoCommit);
    assert_eq!(
        state(&|s| {
            s.commit();
            s.b.extend([0; 4096]);
        }),
        Sealed
    );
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
            + count(&ev, Event::Sync(SyncKind::Room))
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

/// Commands submitted for later wait in memory, in position order, for the
/// next one somebody waits for, and add no sync to it. What is in the file
/// before that is what a crash leaves: the log without them.
#[test]
fn acceptlog_held_commands_share_the_next_sync() {
    let d = tempfile::tempdir().unwrap();
    let mut o = opts(d.path());
    o.commit_idle = std::time::Duration::from_secs(3600);
    o.later = std::time::Duration::from_secs(3600);
    let (log, _) = AcceptLog::open(o).unwrap();
    log.submit(cmd(1)).unwrap().wait().unwrap();
    assert_eq!(log.submit_later(cmd(2)).unwrap(), Pos(2));
    assert_eq!(log.submit_later(cmd(3)).unwrap(), Pos(3));
    assert_eq!(log.acked(), Pos(1));

    let crashed = tempfile::tempdir().unwrap();
    let segment = super::super::segment_path(d.path(), 1);
    std::fs::copy(&segment, crashed.path().join(segment.file_name().unwrap())).unwrap();
    let (after, recs) = AcceptLog::open(opts(crashed.path())).unwrap();
    assert_eq!(positions(&recs), [1]);
    assert_eq!(after.submit(cmd(9)).unwrap().wait().unwrap(), Pos(2));
    after.close().unwrap();

    assert_eq!(log.submit(cmd(4)).unwrap().wait().unwrap(), Pos(4));
    assert_eq!(log.acked(), Pos(4));
    let ev = log.events();
    assert_eq!(count(&ev, Event::Sync(SyncKind::Batch)), 2, "{ev:?}");
    assert_eq!(ev.last(), Some(&Event::Acked(3)), "{ev:?}");
    log.close().unwrap();
    let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
    assert_eq!(positions(&recs), [1, 2, 3, 4]);
    log.close().unwrap();
}

/// A held command nothing follows is written once its time comes, or at the
/// close if that is sooner.
#[test]
fn acceptlog_held_command_is_written_in_time_and_at_the_close() {
    let d = tempfile::tempdir().unwrap();
    let mut o = opts(d.path());
    o.later = std::time::Duration::from_secs(3600);
    let (log, _) = AcceptLog::open(o).unwrap();
    log.submit(cmd(1)).unwrap().wait().unwrap();
    let start = std::time::Instant::now();
    let by = start + std::time::Duration::from_millis(50);
    // Its ticket is the signal that it is durable; a caller of
    // `submit_later` gets none.
    let held = log.send(cmd(2), Some(by)).unwrap();
    assert_eq!(held.wait().unwrap(), Pos(2));
    assert!(std::time::Instant::now() >= by, "held until its time");
    assert_eq!(log.submit_later(cmd(3)).unwrap(), Pos(3));
    log.close().unwrap();
    let (log, recs) = AcceptLog::open(opts(d.path())).unwrap();
    assert_eq!(positions(&recs), [1, 2, 3]);
    log.close().unwrap();
}
