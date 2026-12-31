//! `TenantStore::drop_cursor`: the next sync of the collection is a full
//! read, and a full read under way keeps its resume position.

mod common;

use common::{TempDir, collection, event, page, storage};
use musubi_model::{CollectionId, Cursor, ReadId, Storage, StoreError, TenantStore};

#[test]
fn dropping_the_cursor_leaves_a_full_read_under_way() {
    let dir = TempDir::new();
    let s = storage(dir.path());
    let mut t = s.open(common::TENANT).unwrap();
    let col = collection(&mut t, "cal");
    let cursor = |t: &musubi_store_sqlite::SqliteTenant| t.collections().unwrap()[0].cursor.clone();

    let mut p = page(col, vec![event("a", "1", 0)]);
    p.cursor = Some(Cursor(b"delta".to_vec()));
    t.apply_page(&p).unwrap();
    assert!(t.drop_cursor(col).unwrap());
    assert_eq!(cursor(&t), None);
    assert_eq!(
        t.items_by_remote(col, &common::keys(&["a"])).unwrap().len(),
        1
    );

    // Mid-read, the cursor is where the read resumes: kept.
    let mut p = page(col, vec![event("b", "1", 0)]);
    p.read = Some(ReadId(1));
    p.cursor = Some(Cursor(b"page-2".to_vec()));
    t.apply_page(&p).unwrap();
    assert!(!t.drop_cursor(col).unwrap());
    assert_eq!(cursor(&t), Some(Cursor(b"page-2".to_vec())));

    assert!(matches!(
        t.drop_cursor(CollectionId::from_u128(99)),
        Err(StoreError::NotFound)
    ));
}
