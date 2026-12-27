//! The pending exceptions of a series (docs/plan/s3b.md): alone, with a page,
//! after a reopen, and pruned with their placement.

mod common;

use common::{TENANT, TempDir, all, collection, event, keys, page, prune, storage};
use musubi_model::store::{
    ExceptionState, ExceptionWrite, Include, ItemWrite, PendingException, Pos,
};
use musubi_model::{CollectionId, PlacementId, RemoteKey, Storage, StoreError, TenantStore};
use musubi_store_sqlite::SqliteTenant;
use serde_json::value::RawValue;

const RID: &str = "2026-11-09T09:00:00";

fn row(t: &SqliteTenant, col: CollectionId, key: &str, state: ExceptionState) -> PendingException {
    let st = t.items_by_remote(col, &keys(&[key])).unwrap().remove(0);
    let inc = Include {
        placements: true,
        raw: false,
    };
    let e = t.entity(st.entity, inc).unwrap().unwrap();
    PendingException {
        placement: e.placements[0].id,
        entity: e.id,
        mutation: Pos(7),
        occurrence: RID.into(),
        key: RemoteKey(format!("{key}_20261109T080000Z")),
        wanted: RawValue::from_string(r#"{"title":"Demo"}"#.into()).unwrap(),
        state,
    }
}

fn shown(t: &SqliteTenant, col: CollectionId) -> Vec<(PlacementId, String, ExceptionState)> {
    t.pending_exceptions(col)
        .unwrap()
        .into_iter()
        .map(|x| (x.placement, x.occurrence, x.state))
        .collect()
}

#[test]
fn a_pending_exception_is_kept_over_a_reopen_until_removed() {
    let d = TempDir::new();
    let (a, b, first) = {
        let s = storage(d.path());
        let mut t = s.open(TENANT).unwrap();
        let (a, b) = (collection(&mut t, "a"), collection(&mut t, "b"));
        t.apply_page(&page(a, vec![event("e", "1", 1)])).unwrap();
        let x = row(&t, a, "e", ExceptionState::Sent);
        t.write_exceptions(&[ExceptionWrite::Put(x.clone())])
            .unwrap();
        (a, b, x)
    };
    let s = musubi_store_sqlite::SqliteStorage::new(d.path(), 4).unwrap();
    let mut t = s.open(TENANT).unwrap();
    let got = t.pending_exceptions(a).unwrap().remove(0);
    assert_eq!(got.entity, first.entity);
    assert_eq!(got.mutation, first.mutation);
    assert_eq!(got.key, first.key);
    assert_eq!(got.wanted.get(), first.wanted.get());
    assert!(shown(&t, b).is_empty(), "only of its collection");

    let written = PendingException {
        state: ExceptionState::Written,
        ..first.clone()
    };
    t.write_exceptions(&[ExceptionWrite::Put(written)]).unwrap();
    assert_eq!(
        shown(&t, a),
        [(first.placement, RID.to_owned(), ExceptionState::Written)],
        "one row of an occurrence"
    );
    let gone = ExceptionWrite::Remove {
        placement: first.placement,
        occurrence: RID.into(),
    };
    t.write_exceptions(&[gone.clone(), gone]).unwrap();
    assert!(shown(&t, a).is_empty());
}

/// The exception and the state of its row are one transaction: a page that
/// fails leaves both as they were.
#[test]
fn a_page_writes_the_exceptions_it_settles_or_nothing() {
    let d = TempDir::new();
    let s = storage(d.path());
    let mut t = s.open(TENANT).unwrap();
    let col = collection(&mut t, "a");
    t.apply_page(&page(col, vec![event("e", "1", 1)])).unwrap();
    let x = row(&t, col, "e", ExceptionState::Sent);
    t.write_exceptions(&[ExceptionWrite::Put(x.clone())])
        .unwrap();

    let handed = |mutation| {
        let items: Vec<ItemWrite> = vec![event("e_20261109T080000Z", "1", 2)];
        let mut p = page(col, items);
        p.exceptions = vec![ExceptionWrite::Put(PendingException {
            mutation,
            state: ExceptionState::Handed,
            ..x.clone()
        })];
        p
    };
    let count = |t: &SqliteTenant| t.stats().unwrap().items;
    t.apply_page(&handed(Pos(u64::MAX))).unwrap_err();
    assert_eq!(count(&t), 1);
    assert_eq!(shown(&t, col)[0].2, ExceptionState::Sent);
    t.apply_page(&handed(Pos(7))).unwrap();
    assert_eq!(count(&t), 2);
    assert_eq!(shown(&t, col)[0].2, ExceptionState::Handed);
}

#[test]
fn a_pruned_placement_takes_its_pending_exceptions_along() {
    let d = TempDir::new();
    let s = storage(d.path());
    let mut t = s.open(TENANT).unwrap();
    let col = collection(&mut t, "a");
    t.apply_page(&page(col, vec![event("e", "1", 1), event("f", "1", 1)]))
        .unwrap();
    for k in ["e", "f"] {
        let x = row(&t, col, k, ExceptionState::Written);
        t.write_exceptions(&[ExceptionWrite::Put(x)]).unwrap();
    }
    let mut p = page(col, Vec::new());
    p.removals = keys(&["e"]);
    t.apply_page(&p).unwrap();
    assert_eq!(count_rows(&d), 2, "a tombstone keeps them");
    prune(&mut t, all());
    assert_eq!(count_rows(&d), 1);
    assert_eq!(shown(&t, col).len(), 1);
}

#[test]
fn a_state_of_a_newer_version_is_an_error() {
    let d = TempDir::new();
    let s = storage(d.path());
    let mut t = s.open(TENANT).unwrap();
    let col = collection(&mut t, "a");
    t.apply_page(&page(col, vec![event("e", "1", 1)])).unwrap();
    let x = row(&t, col, "e", ExceptionState::Sent);
    t.write_exceptions(&[ExceptionWrite::Put(x)]).unwrap();
    db(&d)
        .execute("UPDATE pending_exceptions SET state = 'later'", [])
        .unwrap();
    assert!(matches!(
        t.pending_exceptions(col),
        Err(StoreError::Corrupt(_))
    ));
}

fn db(d: &TempDir) -> rusqlite::Connection {
    let dir = d.path().join("tenants").join(TENANT.to_string());
    rusqlite::Connection::open(dir.join("main.db")).unwrap()
}

fn count_rows(d: &TempDir) -> i64 {
    db(d)
        .query_row("SELECT count(*) FROM pending_exceptions", [], |r| r.get(0))
        .unwrap()
}
