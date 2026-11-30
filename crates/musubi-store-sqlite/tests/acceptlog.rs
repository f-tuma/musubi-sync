//! The accept path over the log (docs/plan/phase3.md K0): rotation and the
//! deduplication window, start-up checks against the outboxes, the tenant
//! tombstone, the key handoff between pending set and outbox, and the
//! restore marker.

include!("acceptlog/node.rs");

use musubi_store_sqlite::acceptlog::{RESTORE_GAP, Restore, restore_log};

const C: TenantId = TenantId::from_u128(0xC);

/// K: accepted in segment 1; rotation, barrier, deletion of segment 1; the
/// repeat gets the original position with nothing new in the log; past the
/// window a settled K is a new mutation, an unsettled key stays taken.
#[test]
fn acceptlog_rotation() {
    let d = TempDir::new().unwrap();
    let n = Node::new(d.path(), &[A]);
    let a = n.open().unwrap();
    let (k, new) = put(&a, A, "K", 1).unwrap();
    assert!(new);
    assert_eq!(
        n.segments(),
        [k.0],
        "the first accept fills the segment recovery made"
    );
    let (x, _) = put(&a, A, "X", 2).unwrap();
    applied(&a);
    assert_eq!(n.segments(), [x.0], "segment 1 deleted after the barrier");
    assert!(n.meta(A).durable >= k.0);

    let head = a.log().unwrap().acked();
    assert_eq!(put(&a, A, "K", 1).unwrap(), (k, false));
    assert_eq!(a.log().unwrap().acked(), head, "nothing new in the log");
    assert!(matches!(
        put(&a, A, "K", 9),
        Err(AcceptLogError::IdemKeyReused { pos }) if pos == k
    ));

    n.settle(A, k);
    n.advance(SignedDuration::from_hours(23));
    assert_eq!(applied(&a), 0, "inside the window");
    n.advance(SignedDuration::from_hours(2));
    assert_eq!(applied(&a), 1, "K settled and past the window");
    assert_eq!(
        put(&a, A, "X", 2).unwrap(),
        (x, false),
        "unsettled X is still taken"
    );
    let (k2, new) = put(&a, A, "K", 1).unwrap();
    assert!(new && k2 > x, "K is a new mutation");
    a.close().unwrap();
    // The old K record is gone with its segment; the new one is applied.
    let a = n.open().unwrap();
    assert_eq!(put(&a, A, "K", 1).unwrap(), (k2, false));
    a.close().unwrap();
}

/// Plan 3.2 point 6: an outbox ahead of the log, an outbox behind the oldest
/// segment and a log behind the restore marker stop the start.
#[test]
fn acceptlog_outbox_ahead() {
    let d = TempDir::new().unwrap();
    let n = Node::new(d.path(), &[A]);
    let a = n.open().unwrap();
    for k in ["k1", "k2", "k3"] {
        put(&a, A, k, 1).unwrap();
    }
    let head = a.log().unwrap().acked().0;
    a.close().unwrap();

    n.set_applied(A, head + 1);
    let before = n.log_files();
    assert!(matches!(
        n.open(),
        Err(AcceptLogError::OutboxAheadOfLog { tenant: A, applied, head: h }) if applied == head + 1 && h == head
    ));
    assert!(
        n.log_files() == before,
        "a failed start check writes nothing"
    );
    // Records 1 and 2 went with their segments.
    n.set_applied(A, 1);
    assert!(matches!(
        n.open(),
        Err(AcceptLogError::OutboxBehindLog {
            tenant: A,
            applied: 1,
            ..
        })
    ));
    n.set_applied(A, head);
    let (id, _) = n.control.accept_log().unwrap();
    n.control.set_restore_marker(head + 1, id.unwrap()).unwrap();
    assert!(matches!(
        n.open(),
        Err(AcceptLogError::LogBehindRestore { head: h, restored_at_pos }) if h == head && restored_at_pos == head + 1
    ));
    n.control.set_restore_marker(head, id.unwrap()).unwrap();
    n.open().unwrap().close().unwrap();
}

/// A tenant that does not exist or is deleted is refused before the log.
#[test]
fn acceptlog_unknown_tenant() {
    let d = TempDir::new().unwrap();
    let n = Node::new(d.path(), &[A, C]);
    let a = n.open().unwrap();
    put(&a, A, "a", 1).unwrap();
    n.control.delete_tenant(C).unwrap();
    let head = a.log().unwrap().acked();
    for t in [B, C] {
        assert!(
            matches!(put(&a, t, "k", 1), Err(AcceptLogError::UnknownTenant { tenant, pos: 0 }) if tenant == t)
        );
    }
    assert_eq!(put(&a, A, "b", 1).unwrap(), (Pos(head.0 + 1), true));
    a.close().unwrap();
}

/// Plan 3.4: records of a tombstoned tenant are skipped and do not hold back
/// their segment; the tombstone goes with the segment. Without it the same
/// records are an unknown tenant.
#[test]
fn acceptlog_tombstone() {
    let d = TempDir::new().unwrap();
    let n = Node::new(d.path(), &[A, B]);
    let a = n.open().unwrap();
    let (b1, _) = put(&a, B, "b1", 1).unwrap();
    applied(&a);
    // B is deleted while its record is the only one in the log.
    n.control.delete_tenant(B).unwrap();
    std::fs::remove_dir_all(n.dir.join("tenants").join(B.to_string())).unwrap();
    a.close().unwrap();
    assert_eq!(n.segments(), [b1.0]);
    assert_eq!(n.control.tombstones().unwrap(), [B]);

    // The same disk state without the tombstone: B is unknown.
    let copy = TempDir::new().unwrap();
    copy_dir(d.path(), copy.path());
    let m = Node::new(copy.path(), &[]);
    m.control.drop_tombstone(B).unwrap();
    assert!(matches!(
        m.open(),
        Err(AcceptLogError::UnknownTenant { tenant: B, pos }) if pos == b1.0
    ));

    // With it, B's record is skipped (its outbox is gone), the segment and then the tombstone go.
    let a = n.open().unwrap();
    assert_eq!(n.segments(), [b1.0 + 1]);
    assert!(n.control.tombstones().unwrap().is_empty());
    put(&a, A, "a1", 1).unwrap();
    a.close().unwrap();
    n.control.insert_tenant(B).unwrap();
}

/// Plan 3.5: a log with accepts of A, B and (after the backup) C, outbox A
/// back at the backup. Without the marker the start stops; with it, records
/// up to `R` are neither checked nor replayed, segments below `R` go although
/// the restored control.db does not know C, a key lost in the restore answers
/// `LostInRestore`, the next accept is above `R`, and two restarts pass.
#[test]
fn acceptlog_restore() {
    let d = TempDir::new().unwrap();
    let mut live = Node::new(&d.path().join("live"), &[A, B, C]);
    let a = live.open().unwrap();
    put(&a, A, "a1", 1).unwrap();
    put(&a, B, "b1", 1).unwrap();
    applied(&a);
    // The backup: control.db with A and B, their outboxes now.
    let backup = d.path().join("backup");
    for t in [A, B] {
        copy_dir(
            &live.dir.join("tenants").join(t.to_string()),
            &backup.join(t.to_string()),
        );
    }
    let backup_log_head = a.log().unwrap().acked().0;
    a.close().unwrap();
    // After the backup one big segment: a2 and c1 stay in the log, the segments before them go.
    live.segment_bytes = u64::MAX;
    let a = live.open().unwrap();
    let (a2, _) = put(&a, A, "a2", 1).unwrap();
    let (c1, _) = put(&a, C, "c1", 1).unwrap();
    a.close().unwrap();
    assert_eq!(live.segments(), [a2.0]);

    // Outbox A back at the backup, no marker: the start stops.
    let stale = TempDir::new().unwrap();
    copy_dir(&live.dir, stale.path());
    std::fs::remove_dir_all(stale.path().join("tenants").join(A.to_string())).unwrap();
    copy_dir(
        &backup.join(A.to_string()),
        &stale.path().join("tenants").join(A.to_string()),
    );
    assert!(Node::new(stale.path(), &[]).open().is_err());

    // The restore into a new data directory, the log kept where it is.
    let r = restore_into(
        &d.path().join("restored"),
        &backup,
        &live.log,
        backup_log_head,
        false,
        true,
    )
    .unwrap();
    let n = r.node;
    let marker = r.r;
    assert_eq!(marker, c1.0, "R is the head of the kept log");
    for t in [A, B] {
        let m = n.meta(t);
        assert_eq!(
            (m.applied, m.durable, m.restored_at_pos),
            (marker, marker, marker)
        );
    }
    assert!(n.meta(A).restored_from < a2.0);
    // A's lost position is lost for A; C's position in the window is not A's.
    let outbox = Outbox::open_reader(&n.outbox(A)).unwrap();
    assert!(outbox.lost_in_restore(a2).unwrap());
    assert!(!outbox.lost_in_restore(c1).unwrap());
    drop(outbox);
    for i in 0..2 {
        let acc = n.open().unwrap();
        assert!(
            n.segments()[0] > marker,
            "segments up to R deleted, C unknown or not"
        );
        assert!(matches!(
            put(&acc, A, "a2", 1),
            Err(AcceptLogError::LostInRestore { pos }) if pos == a2
        ));
        let (p, new) = put(&acc, A, &format!("a3-{i}"), 1).unwrap();
        assert!(new && p.0 > marker);
        acc.close().unwrap();
    }
}

/// Plan 3.5 without a log: `R` = max(backup_log_head, applied) + 2^40 and the
/// first accept is `R + 1`; a phase-2 backup (no outbox) gets an empty marked one.
#[test]
fn acceptlog_restore_without_a_log() {
    let d = TempDir::new().unwrap();
    let backup = d.path().join("backup");
    std::fs::create_dir_all(backup.join(A.to_string())).unwrap();
    let r = restore_into(
        &d.path().join("restored"),
        &backup,
        &d.path().join("restored/accept-log"),
        0,
        false,
        false,
    )
    .unwrap();
    assert_eq!(r.r, RESTORE_GAP);
    let m = r.node.meta(A);
    assert_eq!(
        (m.restored_from, m.applied, m.restored_at_pos),
        (0, RESTORE_GAP, RESTORE_GAP)
    );
    // Without a log whose a position was is not known: all of the window is lost.
    let outbox = Outbox::open_reader(&r.node.outbox(A)).unwrap();
    assert!(outbox.lost_in_restore(Pos(1)).unwrap());
    assert!(!outbox.lost_in_restore(Pos(RESTORE_GAP + 1)).unwrap());
    drop(outbox);
    let acc = r.node.open().unwrap();
    assert_eq!(put(&acc, A, "k", 1).unwrap(), (Pos(RESTORE_GAP + 1), true));
    acc.close().unwrap();
}

/// Plan 3.5: a log behind the backup fails the restore with nothing written;
/// `discard_log` sets it aside and restores as without a log.
#[test]
fn acceptlog_restore_log_behind_backup() {
    let d = TempDir::new().unwrap();
    let old = Node::new(&d.path().join("old"), &[A]);
    let a = old.open().unwrap();
    put(&a, A, "k", 1).unwrap();
    let head = a.log().unwrap().acked().0;
    a.close().unwrap();
    let backup = d.path().join("backup");
    std::fs::create_dir_all(backup.join(A.to_string())).unwrap();
    let before = old.log_files();
    let target = d.path().join("restored");
    assert!(matches!(
        restore_into(&target, &backup, &old.log, head + 5, false, false),
        Err(AcceptLogError::LogBehindBackup { head: h, needed }) if h == head && needed == head + 5
    ));
    assert!(!target.join("tenants").exists(), "nothing written");
    assert!(old.log_files() == before, "the kept log is not touched");

    let r = restore_into(&target, &backup, &old.log, head + 5, true, false).unwrap();
    assert_eq!(r.r, head + 5 + RESTORE_GAP);
    let aside: Vec<_> = std::fs::read_dir(old.dir.as_path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("accept-log.discarded-"))
        .collect();
    assert_eq!(aside.len(), 1, "the old log is kept aside");
    let acc = r.node.open().unwrap();
    assert_eq!(put(&acc, A, "k", 1).unwrap(), (Pos(r.r + 1), true));
    acc.close().unwrap();
}

/// A log damaged beyond the crash model fails the restore untouched, and
/// `--discard-log` sets it aside (plan 3.5).
#[test]
fn acceptlog_restore_damaged_log() {
    let d = TempDir::new().unwrap();
    let old = Node::new(&d.path().join("old"), &[A]);
    let a = old.open().unwrap();
    for k in ["k1", "k2", "k3"] {
        put(&a, A, k, 1).unwrap();
    }
    a.close().unwrap();
    let first = old.log.join(format!("seg-{:020}.log", old.segments()[0]));
    // A header bit flip on a segment with records: no crash tears it.
    let mut b = std::fs::read(&first).unwrap();
    b[12] ^= 0xFF;
    std::fs::write(&first, b).unwrap();
    let backup = d.path().join("backup");
    std::fs::create_dir_all(backup.join(A.to_string())).unwrap();
    let before = old.log_files();
    let target = d.path().join("restored");
    let e = restore_into(&target, &backup, &old.log, 0, false, false).err();
    assert!(
        matches!(e, Some(AcceptLogError::DamagedSegment { .. })),
        "{e:?}"
    );
    assert!(old.log_files() == before, "the damaged log is not touched");
    let r = restore_into(&target, &backup, &old.log, 0, true, false).unwrap();
    assert_eq!(r.r, RESTORE_GAP);
    r.node.open().unwrap().close().unwrap();
}

/// A torn header on the only segment is a crash while recovery started that
/// segment: restore reads it as recovery does, the head from its name.
#[test]
fn acceptlog_restore_torn_only_header() {
    let d = TempDir::new().unwrap();
    let old = Node::new(&d.path().join("old"), &[A]);
    let a = old.open().unwrap();
    let (p, _) = put(&a, A, "k", 1).unwrap();
    a.close().unwrap();
    old.open().unwrap().close().unwrap();
    assert_eq!(old.segments(), [p.0 + 1]);
    let only = old.log.join(format!("seg-{:020}.log", p.0 + 1));
    std::fs::File::options()
        .write(true)
        .open(&only)
        .unwrap()
        .set_len(5)
        .unwrap();
    let backup = d.path().join("backup");
    std::fs::create_dir_all(backup.join(A.to_string())).unwrap();
    let target = d.path().join("restored");
    let r = restore_into(&target, &backup, &old.log, 0, false, false).unwrap();
    assert_eq!(r.r, p.0);
    let acc = r.node.open().unwrap();
    assert_eq!(put(&acc, A, "k2", 1).unwrap(), (Pos(p.0 + 1), true));
    acc.close().unwrap();
}

struct Restored {
    node: Node,
    r: u64,
}

/// What `musubi-syncd restore` does (admin.rs): the marker from the log, then
/// the tenants of `backup` with marked outboxes, then control.db with the
/// marker. Nothing is written before the marker is known.
fn restore_into(
    data: &Path,
    backup: &Path,
    log_dir: &Path,
    backup_log_head: u64,
    discard_log: bool,
    lose_keys: bool,
) -> Result<Restored, AcceptLogError> {
    let mut tenants: Vec<TenantId> = std::fs::read_dir(backup)
        .unwrap()
        .map(|e| {
            e.unwrap()
                .file_name()
                .into_string()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    tenants.sort();
    let applied = tenants
        .iter()
        .map(|&t| {
            (
                t,
                Outbox::read_meta(&backup.join(t.to_string()).join("outbox.db"))
                    .unwrap()
                    .applied,
            )
        })
        .collect();
    let m = restore_log(&Restore {
        dir: log_dir.to_owned(),
        backup_log_head,
        applied,
        discard_log,
        now: Timestamp::now(),
    })?;
    assert_eq!(m.lost.is_empty(), !lose_keys);
    let node = Node::new(data, &tenants);
    for &t in &tenants {
        let dst = data.join("tenants").join(t.to_string());
        copy_dir(&backup.join(t.to_string()), &dst);
        let lost = m.lost.get(&t).map_or(&[][..], Vec::as_slice);
        Outbox::mark_restored(
            &dst.join("outbox.db"),
            m.r,
            lost,
            m.known_from,
            Timestamp::now(),
        )
        .unwrap();
    }
    node.control.set_restore_marker(m.r.0, m.log_id).unwrap();
    // A kept log may lie outside the data directory (R13).
    let node = Node {
        log: log_dir.to_owned(),
        ..node
    };
    Ok(Restored { node, r: m.r.0 })
}

#[cfg(feature = "crash-points")]
mod held {
    use std::sync::mpsc;

    use musubi_store_sqlite::acceptlog::{Hold, HoldAt};

    use super::*;

    /// Plan 3.3: the applier held between outbox commit and dropping the key
    /// from the pending set, and before the commit. The repeat always gets the
    /// original position, also on a node that crashed at that moment.
    /// An unsettled key is taken after 25 h; settled and pruned it is new,
    /// and the next start passes.
    #[test]
    fn acceptlog_idem_handoff() {
        for at in [HoldAt::BeforeCommit, HoldAt::AfterCommit] {
            let d = TempDir::new().unwrap();
            let n = Node::new(d.path(), &[A]);
            let (reached_tx, reached) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let mut o = n.options();
            o.hold = Some(Hold {
                at,
                reached: reached_tx,
                release: release_rx,
            });
            let a = Acceptor::open(n.control.clone(), o).unwrap();
            let (k, _) = put(&a, A, "K", 1).unwrap();
            assert_eq!(reached.recv().unwrap(), k, "{at:?}");
            assert_eq!(put(&a, A, "K", 1).unwrap(), (k, false), "{at:?}: pending");
            assert!(
                matches!(put(&a, A, "K", 2), Err(AcceptLogError::IdemKeyReused { pos }) if pos == k)
            );

            let crashed = TempDir::new().unwrap();
            copy_dir(d.path(), crashed.path());
            release.send(()).unwrap();
            applied(&a);
            assert_eq!(put(&a, A, "K", 1).unwrap(), (k, false), "{at:?}: outbox");
            n.advance(SignedDuration::from_hours(25));
            applied(&a);
            assert_eq!(
                put(&a, A, "K", 1).unwrap(),
                (k, false),
                "{at:?}: unsettled after 25 h"
            );
            n.settle(A, k);
            assert_eq!(applied(&a), 1);
            let (k2, new) = put(&a, A, "K", 1).unwrap();
            assert!(new && k2 > k, "{at:?}: settled and pruned, K is new");
            a.close().unwrap();
            n.open().unwrap().close().unwrap();

            // The node that crashed while the applier was held.
            let c = Node::new(crashed.path(), &[]);
            let a = c.open().unwrap();
            assert_eq!(
                put(&a, A, "K", 1).unwrap(),
                (k, false),
                "{at:?}: after the crash"
            );
            a.close().unwrap();
        }
    }

    /// Plan 3.3: a tenant whose barrier fails, with records only in the
    /// oldest segment, holds back deletion of that segment and every newer
    /// one (no gap); a tombstoned tenant there neither counts nor loses its
    /// tombstone while the segment stays.
    #[test]
    fn acceptlog_segments_lagging_tenant_holds_back_deletion() {
        let d = TempDir::new().unwrap();
        let n = Node::new(d.path(), &[A, B, C]);
        let mut o = n.options();
        o.fail_barrier = Some(A);
        let a = Acceptor::open(n.control.clone(), o).unwrap();
        let (p1, _) = put(&a, A, "a", 1).unwrap();
        put(&a, C, "c", 1).unwrap();
        n.control.delete_tenant(C).unwrap();
        put(&a, B, "b1", 1).unwrap();
        let (p4, _) = put(&a, B, "b2", 1).unwrap();
        applied(&a);
        assert_eq!(n.segments(), [p1.0, p1.0 + 1, p1.0 + 2, p4.0]);
        assert_eq!(n.control.tombstones().unwrap(), [C]);
        a.close().unwrap();
        // Without the failure everything but the newest segment goes, and C's tombstone with it.
        let a = n.open().unwrap();
        assert_eq!(n.segments(), [p4.0 + 1]);
        assert!(n.control.tombstones().unwrap().is_empty());
        a.close().unwrap();
    }

    /// A round with a failed barrier deletes no segment, also the ones
    /// without records of the failing tenant: its `applied` must pass every
    /// deleted segment or the next start finds it behind the log.
    #[test]
    fn acceptlog_segments_failed_barrier_deletes_nothing() {
        let d = TempDir::new().unwrap();
        let n = Node::new(d.path(), &[A, B]);
        let a = n.open().unwrap();
        put(&a, A, "a", 1).unwrap();
        a.close().unwrap();
        // A's segment goes: no segment holds a record of A.
        n.open().unwrap().close().unwrap();
        assert_eq!(n.segments().len(), 1);
        let mut o = n.options();
        o.fail_barrier = Some(A);
        let a = Acceptor::open(n.control.clone(), o).unwrap();
        let start = n.segments();
        put(&a, B, "b1", 1).unwrap();
        put(&a, B, "b2", 1).unwrap();
        let (p3, _) = put(&a, B, "b3", 1).unwrap();
        applied(&a);
        assert_eq!(n.segments().len(), start.len() + 2);
        assert!(n.segments().starts_with(&start));
        a.close().unwrap();
        let a = n.open().unwrap();
        assert_eq!(n.segments(), [p3.0 + 1]);
        a.close().unwrap();
    }
}

/// An applier that stops on an error says why to everyone who feeds it next.
#[test]
fn acceptlog_applier_stop_names_its_cause() {
    let d = TempDir::new().unwrap();
    let n = Node::new(d.path(), &[A]);
    let a = n.open().unwrap();
    // The tenant's directory vanishes without a tombstone: its outbox cannot be created.
    std::fs::remove_dir(n.dir.join("tenants").join(A.to_string())).unwrap();
    put(&a, A, "K", 1).unwrap();
    let e = a.prune().unwrap_err().to_string();
    assert!(
        e.contains("the applier stopped: ") && e.contains("unable to open"),
        "{e}"
    );
    assert!(a.close().is_err());
}
