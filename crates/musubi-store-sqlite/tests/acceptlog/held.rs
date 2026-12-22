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

/// Plan 3.4: B deleted while the applier has an acknowledged record of B
/// in hand. `release` returns only after that apply, so its files are
/// there for it; a delete seen before the outbox is opened skips the
/// record. The log goes on for A.
#[test]
fn acceptlog_delete_races_an_apply() {
    for at in [HoldAt::BeforeCommit, HoldAt::BeforeOpen] {
        let d = TempDir::new().unwrap();
        let n = Node::new(d.path(), &[A, B]);
        let (reached_tx, reached) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let mut o = n.options();
        o.hold = Some(Hold {
            at,
            reached: reached_tx,
            release: release_rx,
        });
        let a = Acceptor::open(n.control.clone(), o).unwrap();
        let (b1, _) = put(&a, B, "b1", 1).unwrap();
        assert_eq!(reached.recv().unwrap(), b1);
        n.control.delete_tenant(B).unwrap();
        std::thread::scope(|s| {
            let deleting = s.spawn(|| {
                a.release(B);
                let applied = n.meta(B).applied;
                std::fs::remove_dir_all(n.tenant_dir(B)).unwrap();
                applied
            });
            release.send(()).unwrap();
            let want = if at == HoldAt::BeforeOpen { b1.0 } else { 0 };
            assert_eq!(deleting.join().unwrap(), want, "{at:?}");
        });
        put(&a, A, "a1", 1).unwrap();
        applied(&a);
        a.close().unwrap();
        assert!(!n.tenant_dir(B).exists());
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
