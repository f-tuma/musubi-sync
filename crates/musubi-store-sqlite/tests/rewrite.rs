//! A commit leaves alone the rows its write does not change. Random writes over
//! a few keys, with a fixed seed: after each, the tables hold what it wrote.

mod common;

use common::*;
use musubi_model::journal::ChangeTarget;
use musubi_model::store::{Correlation, ItemWrite, OccurrenceRow, Occurrences, SeriesSpan};
use musubi_model::{EntityId, EntityKind, Seq, Storage, TenantStore};
use musubi_store_sqlite::SqliteTenant;
use rusqlite::Connection;

const STEPS: u32 = 400;
/// `occurrences.rid` of a row without a recurrence id.
const NO_RID: i64 = i64::MIN;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n) as i64
    }

    fn flag(&mut self) -> bool {
        self.below(2) == 0
    }
}

/// Values from small sets, so that writes often differ in one column only.
fn random_write(rng: &mut Rng, key: &str, version: &str) -> ItemWrite {
    let rows = (0..rng.below(5))
        .map(|_| {
            let h = rng.below(4);
            OccurrenceRow {
                start: t(h),
                end: t(h + rng.below(3)),
                recurrence_id: (rng.below(3) > 0).then(|| t(h)),
                floating: rng.flag(),
                done: rng.flag(),
            }
        })
        .collect();
    let series = match rng.below(3) {
        0 => None,
        n => Some(SeriesSpan {
            first: t(0),
            last: (n == 1).then(|| t(5)),
            indexed_until: t(4),
        }),
    };
    let mut w = item(key, version, Occurrences { rows, series });
    w.correlation = match rng.below(4) {
        0 => None,
        1 => Some(("", None)),
        2 => Some((key, Some(t(1)))),
        _ => Some((key, None)),
    }
    .map(|(uid, recurrence_id)| Correlation {
        uid: uid.into(),
        recurrence_id,
    });
    if rng.below(4) == 0 {
        w.kind = EntityKind::Task;
    }
    w
}

/// Compares every column the write sets with the tables and returns the entity.
fn assert_stored(raw: &Connection, w: &ItemWrite, step: u32) -> EntityId {
    let us = |t: jiff::Timestamp| t.as_microsecond();
    let kind = w.kind.as_str();
    let (entity, uid, rid, item_kind, entity_kind, tombstone) = raw
        .query_row(
            "SELECT i.entity, i.uid, i.recurrence_id, i.kind, e.kind, e.tombstone
             FROM items i JOIN entities e ON e.id = i.entity WHERE i.key = ?1",
            [&w.key.0],
            |r| {
                Ok((
                    r.get::<_, [u8; 16]>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            },
        )
        .unwrap();
    let correlation = w.correlation.as_ref();
    assert_eq!(
        (uid, rid),
        (
            correlation.map(|c| c.uid.clone()),
            correlation.and_then(|c| c.recurrence_id).map(us)
        ),
        "step {step}: correlation"
    );
    assert_eq!(
        (&*item_kind, &*entity_kind, tombstone),
        (kind, kind, false),
        "step {step}: kind and tombstone"
    );

    let series: (Option<i64>, Option<i64>, Option<i64>) = raw
        .query_row(
            "SELECT series_first, series_last, indexed_until FROM entities WHERE id = ?1",
            [entity],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let want = w.occurrences.series;
    assert_eq!(
        series,
        (
            want.map(|s| us(s.first)),
            want.and_then(|s| s.last).map(us),
            want.map(|s| us(s.indexed_until))
        ),
        "step {step}: series"
    );

    type Row = (i64, i64, i64, bool, bool, String);
    let mut got: Vec<Row> = raw
        .prepare("SELECT start, end, rid, floating, done, kind FROM occurrences WHERE entity = ?1")
        .unwrap()
        .query_map([entity], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut want: Vec<Row> = w
        .occurrences
        .rows
        .iter()
        .map(|r| {
            (
                us(r.start),
                us(r.end),
                r.recurrence_id.map_or(NO_RID, us),
                r.floating,
                r.done,
                kind.to_owned(),
            )
        })
        .collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "step {step}: occurrences");
    EntityId::from_bytes(entity)
}

/// The journal went past `head` with a change of `entity`.
fn assert_journaled(tn: &SqliteTenant, head: &mut Seq, entity: EntityId, step: u32) {
    let new = journal(tn, *head);
    assert!(
        new.iter().any(|c| c.target == ChangeTarget::Entity(entity)),
        "step {step}: journal {new:?}"
    );
    *head = tn.head().unwrap();
}

#[test]
fn the_tables_hold_the_last_write() {
    let d = TempDir::new();
    let s = storage(d.path());
    let mut tn = s.open(TENANT).unwrap();
    let col = collection(&mut tn, "a");
    let raw = Connection::open(d.path().join(format!("tenants/{TENANT}/main.db"))).unwrap();
    let mut rng = Rng(12345);
    let mut head = tn.head().unwrap();
    for step in 0..STEPS {
        let key = ["k0", "k1", "k2"][rng.below(3) as usize];
        let w = random_write(&mut rng, key, &format!("v{step}"));
        tn.apply_page(&page(col, vec![w.clone()])).unwrap();
        let entity = assert_stored(&raw, &w, step);
        assert_journaled(&tn, &mut head, entity, step);

        // Removed, so that the next write of the key revives it.
        if step % 37 == 36 {
            let mut p = page(col, Vec::new());
            p.removals = keys(&[key]);
            tn.apply_page(&p).unwrap();
            let rows: u32 = raw
                .query_row(
                    "SELECT count(*) FROM occurrences WHERE entity = ?1",
                    [entity.to_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "step {step}: rows of a removed item");
            assert_journaled(&tn, &mut head, entity, step);
        }
    }
}
