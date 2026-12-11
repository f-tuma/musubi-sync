//! The checks after each power loss.

use std::collections::HashMap;
use std::path::Path;

use musubi_model::store::Pos;
use musubi_model::{Storage, TenantId, TenantStore};
use musubi_store_sqlite::acceptlog::{Event, TailState};
use musubi_store_sqlite::outbox::Outbox;
use musubi_store_sqlite::{SqliteControl, SqliteStorage};

use super::{Acked, PL1, TENANTS, mutations, open, outbox, project_all, put, tenant};

/// After a finished restore and the power loss: control.db's marker and
/// every outbox's is `r`. Returns them.
pub fn check_markers(node: &Path, what: &str, r: u64) -> Vec<u64> {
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
    assert!(
        now.iter().all(|&m| m == r),
        "{what}: markers {now:?}, R {r}"
    );
    now
}

/// Starts the node on what the power loss left and checks it: the start does
/// not stop, every acknowledged command is in, once, and everything projects.
/// Returns the log head and the tail recovery found.
pub fn verify(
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
                [1],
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
            .query_map([PL1.to_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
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
