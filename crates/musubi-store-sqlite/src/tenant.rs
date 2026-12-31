//! [`TenantStore`] over `main.db`.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use musubi_model::capability::ProviderId;
use musubi_model::error::StoreError;
use musubi_model::id::{AccountId, CollectionId, EntityId, ItemId, PlacementId, ReadId, Seq};
use musubi_model::journal::{Change, ChangeOp, ChangeTarget, ChangesPage};
use musubi_model::kind::EntityKind;
use musubi_model::placement::{Delivery, Direction, Origin, Projection, Role};
use musubi_model::remote::{Cursor, MediaType, Raw, RawHash, RemoteKey, Validator};
use musubi_model::store::{
    Answer, CanonicalJson, CollectionError, CollectionState, CollectionStatus, ConflictRow,
    Correlation, Coverage, DeliveryWrite, DiscoveryWrite, DueDelivery, EntityProjection,
    EntityView, ExceptionWrite, Include, ItemState, ItemView, ItemWrite, Mutation,
    OCCURRENCE_KINDS, OccurrenceRow, OccurrenceView, OccurrenceWrite, PageWrite, PendingException,
    PlacementView, PlacementWrite, Pos, ProjectionState, ProjectionWrite, PruneClock, PruneInfo,
    PruneStage, PruneStep, RangeCursor, RangePage, RangeQuery, SeriesRef, SeriesSpan, StoreStats,
    TenantStore, Versions,
};
use musubi_model::time::TimeWindow;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use serde_json::value::RawValue;

use crate::faults::Place;
use crate::outbox::{Confirmed, OutboxStep, pos_sql};
use crate::schema::LONG_SPAN;
use crate::storage::SqliteTenant;
use crate::{Result, corrupt, enum_text, opt_ts, parse_enum, ts, us};
use crate::{exceptions, prune};

/// `occurrences.rid` of an occurrence without a recurrence id; sorts first, as `None` does.
const NO_RID: i64 = i64::MIN;

/// Floating and all-day occurrences are stored in wall time; real offsets lie
/// within ±14 hours of it.
const FLOAT_WIDEN: i64 = 14 * 3600 * 1_000_000;

/// Last committed journal position.
pub(crate) fn head(c: &Connection) -> Result<Seq> {
    let v: Option<i64> = c
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'changes'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Seq(v.unwrap_or(0) as u64))
}

pub(crate) fn meta(c: &Connection, k: &str) -> Result<i64> {
    Ok(c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))?)
}

/// `meta` keys of the re-decode versions of `kind` items of `provider`
/// (docs/plan/phase2.md 4.1).
fn redecode_keys(provider: &ProviderId, kind: EntityKind) -> (String, String) {
    let base = format!("mapping:{}:{}", provider.0, kind.as_str());
    (format!("{base}:schema"), format!("{base}:mapping"))
}

fn canonical(s: Option<String>) -> Result<Option<CanonicalJson>> {
    s.map(|s| RawValue::from_string(s).map_err(corrupt))
        .transpose()
}

fn read_id(v: Option<i64>) -> Option<ReadId> {
    v.map(|v| ReadId(v as u64))
}

/// Journal entries of one write transaction: one per changed target, numbered
/// from the head at the start of the transaction (`AUTOINCREMENT` never hands
/// out a lower number, so explicit numbers never collide or repeat).
struct Journal {
    base: u64,
    entries: Vec<(ChangeTarget, ChangeOp)>,
    index: HashMap<ChangeTarget, usize>,
}

impl Journal {
    fn new(c: &Connection) -> Result<Self> {
        Ok(Self {
            base: head(c)?.0,
            entries: Vec::new(),
            index: HashMap::new(),
        })
    }

    /// Records a change and returns its journal position.
    fn record(&mut self, target: ChangeTarget, op: ChangeOp) -> u64 {
        if let Some(&i) = self.index.get(&target) {
            let old = &mut self.entries[i].1;
            *old = match (*old, op) {
                (_, ChangeOp::Deleted) => ChangeOp::Deleted,
                (ChangeOp::Deleted, _) => ChangeOp::Updated,
                (old, _) => old,
            };
            return self.base + i as u64 + 1;
        }
        self.index.insert(target, self.entries.len());
        self.entries.push((target, op));
        self.base + self.entries.len() as u64
    }

    fn flush(self, c: &Connection, now: Timestamp) -> Result<Seq> {
        let mut st = c.prepare_cached(
            "INSERT INTO changes(seq, kind, target, op, at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (i, (target, op)) in self.entries.iter().enumerate() {
            let (kind, id) = match *target {
                ChangeTarget::Entity(id) => (0, id.to_bytes()),
                ChangeTarget::Placement(id) => (1, id.to_bytes()),
                ChangeTarget::Collection(id) => (2, id.to_bytes()),
            };
            let op = match op {
                ChangeOp::Created => 0,
                ChangeOp::Updated => 1,
                ChangeOp::Deleted => 2,
            };
            st.execute(params![
                (self.base + i as u64 + 1) as i64,
                kind,
                id,
                op,
                us(now)
            ])?;
        }
        Ok(Seq(self.base + self.entries.len() as u64))
    }
}

fn random_id(c: &Connection) -> Result<[u8; 16]> {
    Ok(c.prepare_cached("SELECT randomblob(16)")?
        .query_row([], |r| r.get(0))?)
}

/// What identifies an occurrence row of an entity besides the entity:
/// start, end, rid, floating, done, collection, item and kind.
type StoredOccurrence = (i64, i64, i64, bool, bool, [u8; 16], [u8; 16], String);

/// Makes `rows` the occurrences of `entity`. A row that is there already stays
/// as it is: each one written changes a page of the table and of every index.
fn replace_occurrences(
    c: &Connection,
    entity: [u8; 16],
    item: [u8; 16],
    col: [u8; 16],
    rows: &[OccurrenceRow],
) -> Result<()> {
    let stored: Vec<(i64, StoredOccurrence)> = c
        .prepare_cached(
            "SELECT rowid, start, end, rid, floating, done, collection, item, kind
             FROM occurrences WHERE entity = ?1",
        )?
        .query_map([entity], |r| {
            let row = (
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            );
            Ok((r.get(0)?, row))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if stored.is_empty() {
        return insert_occurrences(c, entity, item, col, rows);
    }
    let kind = item_kind(c, item)?;
    let mut there: HashMap<StoredOccurrence, Vec<i64>> = HashMap::new();
    for (rowid, row) in stored {
        there.entry(row).or_default().push(rowid);
    }
    let mut missing = Vec::new();
    for r in rows {
        let row = (
            us(r.start),
            us(r.end),
            r.recurrence_id.map_or(NO_RID, us),
            r.floating,
            r.done,
            col,
            item,
            kind.clone(),
        );
        if there.get_mut(&row).and_then(Vec::pop).is_none() {
            missing.push(*r);
        }
    }
    let mut drop = c.prepare_cached("DELETE FROM occurrences WHERE rowid = ?1")?;
    for rowid in there.into_values().flatten() {
        drop.execute([rowid])?;
    }
    insert_occurrences(c, entity, item, col, &missing)
}

fn item_kind(c: &Connection, item: [u8; 16]) -> Result<String> {
    Ok(c.prepare_cached("SELECT kind FROM items WHERE id = ?1")?
        .query_row([item], |r| r.get(0))?)
}

/// Writes the series columns of `entity` if they change.
fn set_series(c: &Connection, entity: [u8; 16], s: Option<SeriesSpan>) -> Result<()> {
    c.prepare_cached(
        "UPDATE entities SET series_first = ?2, series_last = ?3, indexed_until = ?4
         WHERE id = ?1 AND (series_first, series_last, indexed_until) IS NOT (?2, ?3, ?4)",
    )?
    .execute(params![
        entity,
        s.map(|s| us(s.first)),
        s.and_then(|s| s.last).map(us),
        s.map(|s| us(s.indexed_until))
    ])?;
    Ok(())
}

/// Adds occurrence rows of `item`; their `kind` is the item's.
fn insert_occurrences(
    c: &Connection,
    entity: [u8; 16],
    item: [u8; 16],
    col: [u8; 16],
    rows: &[OccurrenceRow],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let kind = item_kind(c, item)?;
    // `range` over every kind relies on it: no other kind has rows to leak.
    debug_assert!(
        OCCURRENCE_KINDS.iter().any(|k| k.as_str() == kind),
        "occurrences of a {kind} item"
    );
    let mut st = c.prepare_cached(
        "INSERT INTO occurrences(start, end, entity, rid, floating, collection, item, done, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for r in rows {
        st.execute(params![
            us(r.start),
            us(r.end),
            entity,
            r.recurrence_id.map_or(NO_RID, us),
            r.floating,
            col,
            item,
            r.done,
            kind
        ])?;
    }
    Ok(())
}

/// Tombstones a live item with its entity and placement and drops its occurrences.
fn tombstone(
    c: &Connection,
    j: &mut Journal,
    item: [u8; 16],
    entity: [u8; 16],
    now: Timestamp,
) -> Result<()> {
    let now = us(now);
    c.prepare_cached("UPDATE items SET tombstone = 1, deleted_at = ?2 WHERE id = ?1")?
        .execute(params![item, now])?;
    let seq = j.record(
        ChangeTarget::Entity(EntityId::from_bytes(entity)),
        ChangeOp::Deleted,
    );
    c.prepare_cached(
        "UPDATE entities SET tombstone = 1, deleted_at = ?2, rev = rev + 1, seq = ?3 WHERE id = ?1",
    )?
    .execute(params![entity, now, seq as i64])?;
    let placement: [u8; 16] = c
        .prepare_cached(
            "UPDATE placements SET tombstone = 1, deleted_at = ?2 WHERE item = ?1 RETURNING id",
        )?
        .query_row(params![item, now], |r| r.get(0))?;
    j.record(
        ChangeTarget::Placement(PlacementId::from_bytes(placement)),
        ChangeOp::Deleted,
    );
    c.prepare_cached("DELETE FROM occurrences WHERE entity = ?1")?
        .execute([entity])?;
    Ok(())
}

/// Live items of a collection matching `filter` (an SQL condition on `items`).
fn live_items(
    c: &Connection,
    col: [u8; 16],
    filter: &str,
    read: Option<i64>,
) -> Result<Vec<([u8; 16], [u8; 16])>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT id, entity FROM items WHERE collection = ?1 AND tombstone = 0 AND {filter}"
    ))?;
    let rows = if filter.contains("?2") {
        st.query_map(params![col, read], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    } else {
        st.query_map(params![col], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    Ok(rows)
}

/// Items the current full read has not seen. A provisional item (a projected
/// create the provider has not echoed yet) is never unseen: a full read must
/// not tombstone an acknowledged create.
const UNSEEN: &str = "(seen IS NULL OR seen <> ?2) AND provisional = 0";

struct ReadState {
    active: Option<i64>,
    complete: bool,
    last: Option<i64>,
}

fn read_state(c: &Connection, col: [u8; 16]) -> Result<ReadState> {
    c.prepare_cached("SELECT active_read, read_complete, last_read FROM collections WHERE id = ?1")?
        .query_row([col], |r| {
            Ok(ReadState {
                active: r.get(0)?,
                complete: r.get(1)?,
                last: r.get(2)?,
            })
        })
        .optional()?
        .ok_or_else(|| StoreError::NotFound.into())
}

/// The stored row an [`ItemWrite`] replaces.
struct Existing {
    id: [u8; 16],
    entity: [u8; 16],
    validator: String,
    raw_hash: [u8; 32],
    schema_version: u32,
    mapping_version: u32,
    tombstone: bool,
}

fn upsert(
    c: &Connection,
    j: &mut Journal,
    col: [u8; 16],
    w: &ItemWrite,
    mark: Option<i64>,
) -> Result<()> {
    let existing = c
        .prepare_cached(
            "SELECT id, entity, validator, raw_hash, schema_version, mapping_version, tombstone
             FROM items WHERE collection = ?1 AND key = ?2",
        )?
        .query_row(params![col, w.key.0], |r| {
            Ok(Existing {
                id: r.get(0)?,
                entity: r.get(1)?,
                validator: r.get(2)?,
                raw_hash: r.get(3)?,
                schema_version: r.get(4)?,
                mapping_version: r.get(5)?,
                tombstone: r.get(6)?,
            })
        })
        .optional()?;
    if let Some(e) = &existing
        && !e.tombstone
        && e.validator == w.validator.0
        && e.raw_hash == w.raw_hash.0
        && e.schema_version == w.schema_version
        && e.mapping_version == w.mapping_version
    {
        // Same content as stored (invariant 2): only the seen-mark.
        if mark.is_some() {
            c.prepare_cached("UPDATE items SET seen = ?2 WHERE id = ?1")?
                .execute(params![e.id, mark])?;
        }
        return Ok(());
    }
    c.prepare_cached("INSERT OR IGNORE INTO raw(hash, media_type, body) VALUES (?1, ?2, ?3)")?
        .execute(params![
            w.raw_hash.0,
            enum_text(&w.raw.media_type)?,
            w.raw.body
        ])?;
    let (item, entity) = match existing {
        Some(e) => (e.id, update_item(c, j, &e, w, mark)?),
        None => insert_item(c, j, col, w, mark)?,
    };
    set_series(c, entity, w.occurrences.series)?;
    replace_occurrences(c, entity, item, col, &w.occurrences.rows)
}

/// The correlation columns `uid` and `recurrence_id` of `w`.
fn correlation(w: &ItemWrite) -> (Option<&str>, Option<i64>) {
    match &w.correlation {
        Some(k) => (Some(k.uid.as_str()), k.recurrence_id.map(us)),
        None => (None, None),
    }
}

/// Writes the correlation columns of `item` if they change: naming a column in
/// an `UPDATE` rewrites the page of its index even for an equal value.
fn set_correlation(c: &Connection, item: [u8; 16], w: &ItemWrite) -> Result<()> {
    let (uid, rid) = correlation(w);
    c.prepare_cached(
        "UPDATE items SET uid = ?2, recurrence_id = ?3
         WHERE id = ?1 AND (uid, recurrence_id) IS NOT (?2, ?3)",
    )?
    .execute(params![item, uid, rid])?;
    Ok(())
}

/// Writes that `entity` lives as a `kind`, if that changes; else as
/// [`set_correlation`].
fn set_live(c: &Connection, entity: [u8; 16], kind: &str) -> Result<()> {
    c.prepare_cached(
        "UPDATE entities SET kind = ?2, tombstone = 0, deleted_at = NULL
         WHERE id = ?1 AND (kind, tombstone) IS NOT (?2, 0)",
    )?
    .execute(params![entity, kind])?;
    Ok(())
}

/// Writes `w` over the stored item `e`, reviving it when it was deleted.
/// Returns its entity.
fn update_item(
    c: &Connection,
    j: &mut Journal,
    e: &Existing,
    w: &ItemWrite,
    mark: Option<i64>,
) -> Result<[u8; 16]> {
    let (kind, observed) = (w.kind.as_str(), w.canonical.as_deref().map(RawValue::get));
    c.prepare_cached(
        "UPDATE items SET kind = ?2, validator = ?3, raw_hash = ?4, schema_version = ?5,
           mapping_version = ?6, observed = ?7,
           tombstone = 0, deleted_at = NULL, seen = coalesce(?8, seen), provisional = 0
         WHERE id = ?1",
    )?
    .execute(params![
        e.id,
        kind,
        w.validator.0,
        w.raw_hash.0,
        w.schema_version,
        w.mapping_version,
        observed,
        mark
    ])?;
    set_correlation(c, e.id, w)?;
    let op = if e.tombstone {
        ChangeOp::Created
    } else {
        ChangeOp::Updated
    };
    let seq = j.record(ChangeTarget::Entity(EntityId::from_bytes(e.entity)), op);
    c.prepare_cached("UPDATE entities SET rev = rev + 1, seq = ?2 WHERE id = ?1")?
        .execute(params![e.entity, seq as i64])?;
    set_live(c, e.entity, kind)?;
    if e.tombstone {
        let p: [u8; 16] = c
            .prepare_cached(
                "UPDATE placements SET tombstone = 0, deleted_at = NULL WHERE item = ?1
                 RETURNING id",
            )?
            .query_row([e.id], |r| r.get(0))?;
        j.record(
            ChangeTarget::Placement(PlacementId::from_bytes(p)),
            ChangeOp::Created,
        );
    }
    Ok(e.entity)
}

/// Stores `w` as a new item with its entity and its placement. Returns the
/// item and the entity.
fn insert_item(
    c: &Connection,
    j: &mut Journal,
    col: [u8; 16],
    w: &ItemWrite,
    mark: Option<i64>,
) -> Result<([u8; 16], [u8; 16])> {
    let (uid, rid) = correlation(w);
    let (kind, observed) = (w.kind.as_str(), w.canonical.as_deref().map(RawValue::get));
    let (item, entity, placement) = (random_id(c)?, random_id(c)?, random_id(c)?);
    let seq = j.record(
        ChangeTarget::Entity(EntityId::from_bytes(entity)),
        ChangeOp::Created,
    );
    c.prepare_cached("INSERT INTO entities(id, kind, rev, seq) VALUES (?1, ?2, 1, ?3)")?
        .execute(params![entity, kind, seq as i64])?;
    c.prepare_cached(
        "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
           schema_version, mapping_version, observed, uid, recurrence_id, seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?
    .execute(params![
        item,
        col,
        w.key.0,
        entity,
        kind,
        w.validator.0,
        w.raw_hash.0,
        w.schema_version,
        w.mapping_version,
        observed,
        uid,
        rid,
        mark
    ])?;
    // Phase 1: every placement is the primary, synced, both-way, full one.
    c.prepare_cached(
        "INSERT INTO placements(id, entity, item, collection, role, direction, projection,
           origin, delivery)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        placement,
        entity,
        item,
        col,
        enum_text(&Role::Primary)?,
        enum_text(&Direction::Both)?,
        enum_text(&Projection::Full)?,
        enum_text(&Origin::Manual)?,
        enum_text(&Delivery::Synced)?
    ])?;
    j.record(
        ChangeTarget::Placement(PlacementId::from_bytes(placement)),
        ChangeOp::Created,
    );
    Ok((item, entity))
}

fn apply_page(c: &Connection, p: &PageWrite) -> Result<Seq> {
    let col = p.collection.to_bytes();
    let mut st = read_state(c, col)?;
    if let Some(r) = p.read {
        let r = r.0 as i64;
        let replaced = st.active != Some(r);
        match st.active {
            Some(a) if r == a => {}
            // A newer read replaces the active one; marks of `a` no longer count.
            Some(a) if r > a => st.active = Some(r),
            None if st.last.is_none_or(|l| r > l) => st.active = Some(r),
            _ => return Err(StoreError::StaleRead.into()),
        }
        // A new read starts incomplete; the read in progress only ever completes.
        if replaced {
            st.complete = p.last;
        } else if p.last {
            st.complete = true;
        }
    }
    let mark = st.active;
    let now = Timestamp::now();
    let before = c.total_changes();
    let mut j = Journal::new(c)?;
    for w in &p.upserts {
        upsert(c, &mut j, col, w, mark)?;
    }
    if let Some(m) = mark {
        let mut seen =
            c.prepare_cached("UPDATE items SET seen = ?3 WHERE collection = ?1 AND key = ?2")?;
        for k in p.unchanged.iter().chain(&p.removals) {
            seen.execute(params![col, k.0, m])?;
        }
    }
    for k in &p.removals {
        let live: Option<([u8; 16], [u8; 16])> = c
            .prepare_cached(
                "SELECT id, entity FROM items WHERE collection = ?1 AND key = ?2 AND tombstone = 0",
            )?
            .query_row(params![col, k.0], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((item, entity)) = live {
            tombstone(c, &mut j, item, entity, now)?;
        }
    }
    for (k, v) in &p.versions {
        c.prepare_cached(
            "UPDATE items SET versions = ?3, check_at = ?4 WHERE collection = ?1 AND key = ?2",
        )?
        .execute(params![
            col,
            k.0,
            serde_json::to_string(v)?,
            v.check_at.map(us)
        ])?;
    }
    for e in &p.merged {
        project_entity(c, &mut j, e, false, now)?;
    }
    conflict_rows(c, &mut j, &p.conflicts)?;
    exceptions::write(c, &p.exceptions)?;
    let seq = j.flush(c, now)?;
    let wrote = c.total_changes() != before;
    c.prepare_cached(
        "UPDATE collections SET cursor = coalesce(?2, cursor), active_read = ?3,
           read_complete = ?4, synced_at = coalesce(?5, synced_at),
           err_message = iif(?5 IS NULL, err_message, NULL),
           err_at = iif(?5 IS NULL, err_at, NULL),
           err_permanent = iif(?5 IS NULL, err_permanent, NULL)
         WHERE id = ?1 AND (?6 OR active_read IS NOT ?3 OR read_complete <> ?4
           OR (?2 IS NOT NULL AND cursor IS NOT ?2)
           OR (?5 IS NOT NULL AND err_message IS NOT NULL))",
    )?
    .execute(params![
        col,
        p.cursor.as_ref().map(|c| &c.0),
        st.active,
        st.complete,
        p.synced_at.map(us),
        wrote
    ])?;
    // Everything of the page is written but not committed.
    #[cfg(feature = "crash-points")]
    crate::crash::point("apply-page", true);
    Ok(seq)
}

fn collection_state(r: &Row<'_>) -> rusqlite::Result<Result<CollectionState>> {
    let meta: String = r.get(2)?;
    let coverage: i64 = r.get(8)?;
    let (cov_start, cov_end): (Option<i64>, Option<i64>) = (r.get(9)?, r.get(10)?);
    let (err_message, err_at, err_permanent): (Option<String>, Option<i64>, Option<bool>) =
        (r.get(11)?, r.get(12)?, r.get(13)?);
    let (synced_at, full_read_at): (Option<i64>, Option<i64>) = (r.get(14)?, r.get(15)?);
    let id = CollectionId::from_bytes(r.get(0)?);
    let account = AccountId::from_bytes(r.get(1)?);
    let cursor: Option<Vec<u8>> = r.get(4)?;
    let (active, complete, last): (Option<i64>, bool, Option<i64>) =
        (r.get(5)?, r.get(6)?, r.get(7)?);
    let gone: bool = r.get(16)?;
    let push_resource: Option<String> = r.get(17)?;
    Ok((|| {
        let coverage = match (coverage, cov_start, cov_end) {
            (0, _, _) => Coverage::None,
            (1, Some(s), Some(e)) => Coverage::Window(
                TimeWindow::new(ts(s)?, ts(e)?).ok_or_else(|| corrupt("empty coverage window"))?,
            ),
            (2, _, _) => Coverage::Full,
            _ => return Err(corrupt("bad coverage")),
        };
        let error = match (err_message, err_at) {
            (Some(message), Some(at)) => Some(CollectionError {
                message,
                at: ts(at)?,
                permanent: err_permanent.unwrap_or(false),
            }),
            _ => None,
        };
        Ok(CollectionState {
            id,
            account,
            remote: serde_json::from_str(&meta)?,
            cursor: cursor.map(Cursor),
            active_read: read_id(active),
            read_complete: complete,
            last_read: read_id(last),
            status: CollectionStatus {
                coverage,
                error,
                synced_at: opt_ts(synced_at)?,
                full_read_at: opt_ts(full_read_at)?,
            },
            gone,
            push_resource,
        })
    })())
}

fn entity(c: &Connection, id: EntityId, inc: Include) -> Result<Option<EntityView>> {
    let e = c
        .prepare_cached(
            "SELECT kind, rev, seq, tombstone,
               (SELECT observed FROM items WHERE entity = e.id LIMIT 1)
             FROM entities e WHERE id = ?1",
        )?
        .query_row([id.to_bytes()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .optional()?;
    let Some((kind, rev, seq, tombstone, doc)) = e else {
        return Ok(None);
    };
    let mut placements = Vec::new();
    if inc.placements {
        let mut st = c.prepare_cached(
            "SELECT id, item, collection, role, direction, projection, origin, delivery
             FROM placements WHERE entity = ?1 AND tombstone = 0 ORDER BY id",
        )?;
        let mut rows = st.query([id.to_bytes()])?;
        while let Some(r) = rows.next()? {
            placements.push(PlacementView {
                id: PlacementId::from_bytes(r.get(0)?),
                item: ItemId::from_bytes(r.get(1)?),
                collection: CollectionId::from_bytes(r.get(2)?),
                role: parse_enum(r.get(3)?)?,
                direction: parse_enum(r.get(4)?)?,
                projection: parse_enum(r.get(5)?)?,
                origin: parse_enum(r.get(6)?)?,
                delivery: parse_enum(r.get(7)?)?,
            });
        }
    }
    Ok(Some(EntityView {
        id,
        kind: parse_enum(kind)?,
        rev: rev as u64,
        seq: Seq(seq as u64),
        tombstone,
        canonical: canonical(doc)?,
        placements,
    }))
}

fn item(c: &Connection, id: ItemId, inc: Include) -> Result<Option<ItemView>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT i.entity, i.collection, i.kind, i.key, i.validator, i.raw_hash,
           i.schema_version, i.mapping_version, i.observed, i.tombstone, i.uid,
           i.recurrence_id, {}
         FROM items i LEFT JOIN raw r ON r.hash = i.raw_hash WHERE i.id = ?1",
        if inc.raw {
            "r.media_type, r.body"
        } else {
            "NULL, NULL"
        }
    ))?;
    let mut rows = st.query([id.to_bytes()])?;
    let Some(r) = rows.next()? else {
        return Ok(None);
    };
    let media: Option<String> = r.get(12)?;
    let raw = match media {
        Some(m) => Some(Raw {
            media_type: parse_enum::<MediaType>(m)?,
            body: r.get(13)?,
        }),
        None => None,
    };
    Ok(Some(ItemView {
        id,
        entity: EntityId::from_bytes(r.get(0)?),
        collection: CollectionId::from_bytes(r.get(1)?),
        kind: parse_enum(r.get(2)?)?,
        key: RemoteKey(r.get(3)?),
        validator: Validator(r.get(4)?),
        raw_hash: RawHash(r.get(5)?),
        schema_version: r.get(6)?,
        mapping_version: r.get(7)?,
        observed: canonical(r.get(8)?)?,
        tombstone: r.get(9)?,
        raw,
        correlation: match r.get::<_, Option<String>>(10)? {
            Some(uid) => Some(Correlation {
                uid,
                recurrence_id: opt_ts(r.get(11)?)?,
            }),
            None => None,
        },
    }))
}

/// The ids `sql` selects: `args` bind `?1..`, and `{cols}` in `sql` becomes the
/// placeholders of `cols`, bound after them.
fn ids_page(
    c: &Connection,
    sql: &str,
    args: Vec<rusqlite::types::Value>,
    cols: &[CollectionId],
) -> Result<Vec<[u8; 16]>> {
    let sql = sql.replace(
        "{cols}",
        &(args.len() + 1..=args.len() + cols.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    let mut args = args;
    args.extend(cols.iter().map(|c| c.to_bytes().to_vec().into()));
    let mut st = c.prepare_cached(&sql)?;
    let ids = st
        .query_map(params_from_iter(&args), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Re-decodes one item from its stored raw content (see [`TenantStore::redecode`]).
fn redecode(c: &Connection, j: &mut Journal, col: [u8; 16], w: &ItemWrite) -> Result<()> {
    // A changed raw body means the item changed since it was read: skipped.
    let live: Option<([u8; 16], [u8; 16], Option<String>)> = c
        .prepare_cached(
            "SELECT id, entity, observed FROM items
             WHERE collection = ?1 AND key = ?2 AND raw_hash = ?3 AND tombstone = 0",
        )?
        .query_row(params![col, w.key.0, w.raw_hash.0], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((item, entity, old)) = live else {
        return Ok(());
    };
    let observed = w.canonical.as_deref().map(RawValue::get);
    c.prepare_cached(
        "UPDATE items SET schema_version = ?2, mapping_version = ?3, observed = ?4 WHERE id = ?1",
    )?
    .execute(params![item, w.schema_version, w.mapping_version, observed])?;
    set_correlation(c, item, w)?;
    if old.as_deref() != observed {
        let seq = j.record(
            ChangeTarget::Entity(EntityId::from_bytes(entity)),
            ChangeOp::Updated,
        );
        c.prepare_cached("UPDATE entities SET rev = rev + 1, seq = ?2 WHERE id = ?1")?
            .execute(params![entity, seq as i64])?;
    }
    set_series(c, entity, w.occurrences.series)?;
    replace_occurrences(c, entity, item, col, &w.occurrences.rows)
}

/// Wall time read as UTC, placed in `zone`.
fn place(t: Timestamp, zone: &TimeZone) -> Result<Timestamp> {
    let wall = t.to_zoned(TimeZone::UTC).datetime();
    zone.to_ambiguous_timestamp(wall)
        .compatible()
        .map_err(corrupt)
}

fn range(c: &Connection, q: &RangeQuery) -> Result<RangePage> {
    debug_assert!(
        q.kinds.iter().all(|k| OCCURRENCE_KINDS.contains(k)),
        "range over kinds without occurrences: {:?}",
        q.kinds
    );
    // `IN ()` folds the query to nothing, which `INDEXED BY` below refuses to plan.
    if q.kinds.is_empty() || q.collections.as_ref().is_some_and(Vec::is_empty) {
        return Ok(RangePage {
            occurrences: Vec::new(),
            next: None,
            unindexed: Vec::new(),
        });
    }
    let (ws, we) = (us(q.window.start()), us(q.window.end()));
    let filters = Filters::new(q);
    let after = q.after.map(|a| {
        (
            us(a.start),
            a.entity.to_bytes(),
            a.recurrence_id.map_or(NO_RID, us),
        )
    });
    let floor = after.map_or(i64::MIN, |a| a.0);
    let (lo, hi) = (
        ws.saturating_sub(FLOAT_WIDEN),
        we.saturating_add(FLOAT_WIDEN),
    );
    let sql = candidates_sql(q, &filters);
    let mut args: Vec<rusqlite::types::Value> = vec![lo.into(), hi.into(), floor.into()];
    // ?4..?6 are the keyset; unused (and NULL) on the first page.
    match after {
        Some((s, e, r)) => args.extend([s.into(), e.to_vec().into(), r.into()]),
        None => args.extend(std::iter::repeat_n(rusqlite::types::Value::Null, 3)),
    }
    args.extend(filters.args());
    let limit = q.limit.max(1) as usize;
    let mut st = c.prepare_cached(&sql)?;
    // Without collections the statement ends at the last parameter it uses.
    args.truncate(st.parameter_count());
    let mut rows = st.query(params_from_iter(&args))?;
    let mut occurrences = Vec::new();
    let mut more = false;
    while let Some(r) = rows.next()? {
        let (start, end, floating): (Timestamp, Timestamp, bool) =
            (ts(r.get(0)?)?, ts(r.get(1)?)?, r.get(4)?);
        let (s, e) = if floating {
            (place(start, &q.zone)?, place(end, &q.zone)?)
        } else {
            (start, end)
        };
        if !q.window.overlaps(s, e) {
            continue;
        }
        if occurrences.len() == limit {
            more = true;
            break;
        }
        let rid: i64 = r.get(3)?;
        occurrences.push(OccurrenceView {
            entity: EntityId::from_bytes(r.get(2)?),
            kind: parse_enum(r.get(6)?)?,
            recurrence_id: if rid == NO_RID { None } else { Some(ts(rid)?) },
            start,
            end,
            floating,
            done: r.get(7)?,
            canonical: canonical(r.get(5)?)?,
        });
    }
    let next = more.then(|| {
        let l = occurrences.last().expect("limit is at least 1");
        RangeCursor {
            start: l.start,
            entity: l.entity,
            recurrence_id: l.recurrence_id,
        }
    });
    let unindexed = match q.after {
        None => unindexed(c, &filters, lo, hi)?,
        Some(_) => Vec::new(),
    };
    Ok(RangePage {
        occurrences,
        next,
        unindexed,
    })
}

/// The kind and collection filters of one [`RangeQuery`].
struct Filters {
    /// The kinds as an SQL list.
    kinds: String,
    /// `None`: every collection.
    cols: Option<Vec<[u8; 16]>>,
}

impl Filters {
    fn new(q: &RangeQuery) -> Self {
        // Kinds are literals of `EntityKind::as_str`, never caller text. Sorted
        // and deduplicated, so one kind set is one cached statement.
        let mut kinds: Vec<&str> = q.kinds.iter().map(|k| k.as_str()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        let kinds: Vec<_> = kinds.iter().map(|k| format!("'{k}'")).collect();
        Self {
            kinds: kinds.join(","),
            cols: q
                .collections
                .as_ref()
                .map(|v| v.iter().map(|c| c.to_bytes()).collect()),
        }
    }

    fn kind(&self, alias: &str) -> String {
        format!("AND {alias}.kind IN ({})", self.kinds)
    }

    /// Collections bind as ?first, ?first+1, … (numbered: the range query uses them twice).
    fn col(&self, alias: &str, first: usize) -> String {
        let Some(cols) = &self.cols else {
            return String::new();
        };
        let binds: Vec<_> = (first..first + cols.len())
            .map(|i| format!("?{i}"))
            .collect();
        format!("AND {alias}.collection IN ({})", binds.join(","))
    }

    /// The arguments of [`Filters::col`].
    fn args(&self) -> impl Iterator<Item = rusqlite::types::Value> {
        self.cols.iter().flatten().map(|c| c.to_vec().into())
    }
}

/// The statement of [`range`]: candidates by index (widened for floating
/// rows), the exact overlap is the caller's. The day of a series that an item
/// of its own has is left out; so is one whose item was deleted here, until the
/// provider shows that it keeps none ([`Versions::confirmed`]).
/// Binds ?1 and ?2 the widened window, ?3 the least start, ?4 to ?6 the
/// keyset, from ?7 the collections.
fn candidates_sql(q: &RangeQuery, filters: &Filters) -> String {
    // Every kind with occurrences needs no filter: the merge walks
    // `occurrences_time` and `occurrences_long` in page order. Fewer kinds walk
    // their kind-first twins, which hold no row of another kind (risk R1).
    let every = OCCURRENCE_KINDS.iter().all(|k| q.kinds.contains(k));
    let (short, long, occ_kinds) = if every {
        ("", "occurrences_long", String::new())
    } else {
        (
            "INDEXED BY occurrences_kind_time",
            "occurrences_kind_long",
            filters.kind("o"),
        )
    };
    // Short occurrences by start, which an overlap bounds to [lo - LONG_SPAN, hi);
    // long ones by end through their partial index (forced: for the merge's order
    // the planner would rather walk the time index from ?3). Both halves share the
    // arguments.
    let rest = format!(
        "{keyset} {occ_kinds} {done} {cols}
           AND NOT (o.rid <> {NO_RID} AND i.uid IS NOT NULL AND EXISTS (
             SELECT 1 FROM items x WHERE x.collection = i.collection AND x.uid = i.uid
               AND x.recurrence_id = o.rid AND x.id <> i.id
               AND (x.tombstone = 0 OR json_extract(x.versions, '$.confirmed') = 0)))",
        keyset = if q.after.is_some() {
            "AND (o.start, o.entity, o.rid) > (?4, ?5, ?6)"
        } else {
            ""
        },
        done = match q.done {
            None => "",
            Some(true) => "AND o.done = 1",
            Some(false) => "AND o.done = 0",
        },
        cols = filters.col("o", 7),
    );
    format!(
        "SELECT o.start, o.end, o.entity, o.rid, o.floating, {doc}, o.kind, o.done
         FROM occurrences o {short} JOIN items i ON i.id = o.item
         WHERE o.start >= max(?1 - {LONG_SPAN}, ?3) AND o.start < ?2 AND o.end >= ?1
           AND o.end - o.start <= {LONG_SPAN} {rest}
         UNION ALL
         SELECT o.start, o.end, o.entity, o.rid, o.floating, {doc}, o.kind, o.done
         FROM occurrences o INDEXED BY {long} JOIN items i ON i.id = o.item
         WHERE o.end - o.start > {LONG_SPAN} AND o.end >= ?1 AND o.start < ?2 AND o.start >= ?3
           {rest}
         ORDER BY 1, 3, 4",
        doc = if q.ids_only { "NULL" } else { "i.observed" },
    )
}

/// Series with occurrences in `[lo, hi)`, widened like the occurrences, that
/// are not indexed up to `hi`: the caller expands from `indexed_until` on.
fn unindexed(c: &Connection, filters: &Filters, lo: i64, hi: i64) -> Result<Vec<SeriesRef>> {
    // Driven by `entities_horizon`; a join from `items` would scan the collection.
    let sql = format!(
        "SELECT e.id, e.indexed_until FROM entities e
         WHERE e.indexed_until IS NOT NULL AND e.tombstone = 0 AND e.indexed_until < ?1
           AND e.series_first < ?1 AND (e.series_last IS NULL OR e.series_last >= ?2)
           AND (e.series_last IS NULL OR e.series_last > e.indexed_until)
           AND EXISTS (SELECT 1 FROM items i WHERE i.entity = e.id {} {})
         ORDER BY e.indexed_until, e.id LIMIT {UNINDEXED_MAX}",
        filters.kind("i"),
        filters.col("i", 3)
    );
    let mut args: Vec<rusqlite::types::Value> = vec![hi.into(), lo.into()];
    args.extend(filters.args());
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(params_from_iter(&args))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(SeriesRef {
            entity: EntityId::from_bytes(r.get(0)?),
            indexed_until: ts(r.get(1)?)?,
        });
    }
    Ok(out)
}

/// Most series in `RangePage::unindexed`.
/// shortcut: series past this are left out until `extend_index` catches up;
/// signal truncation if the model grows a field for it.
const UNINDEXED_MAX: u32 = 10_000;
/// Most entries in one `changes` page, whatever the caller asks.
const CHANGES_MAX: u32 = 10_000;

fn changes(c: &Connection, since: Seq, limit: u32) -> Result<ChangesPage> {
    let limit = limit.min(CHANGES_MAX);
    let oldest = meta(c, "oldest")? as u64;
    if since.0 < oldest {
        return Err(StoreError::CursorTooOld {
            oldest: Seq(oldest),
        }
        .into());
    }
    let mut st = c.prepare_cached(
        "SELECT seq, kind, target, op FROM changes WHERE seq > ?1 ORDER BY seq LIMIT ?2",
    )?;
    let mut rows = st.query(params![since.0 as i64, i64::from(limit) + 1])?;
    let mut changes = Vec::new();
    let mut more = false;
    while let Some(r) = rows.next()? {
        if changes.len() == limit as usize {
            more = true;
            break;
        }
        let (seq, kind, id, op): (i64, i64, [u8; 16], i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let target = match kind {
            0 => ChangeTarget::Entity(EntityId::from_bytes(id)),
            1 => ChangeTarget::Placement(PlacementId::from_bytes(id)),
            2 => ChangeTarget::Collection(CollectionId::from_bytes(id)),
            k => return Err(corrupt(format!("change kind {k}"))),
        };
        let op = match op {
            0 => ChangeOp::Created,
            1 => ChangeOp::Updated,
            2 => ChangeOp::Deleted,
            o => return Err(corrupt(format!("change op {o}"))),
        };
        changes.push(Change {
            seq: Seq(seq as u64),
            target,
            op,
        });
    }
    let next = changes.last().map_or(since, |c| c.seq);
    Ok(ChangesPage {
        changes,
        next,
        more,
    })
}

impl SqliteTenant {
    /// Has the outbox's writer run `step`.
    fn outbox_step(&self, step: OutboxStep) -> Result<(), StoreError> {
        // Read now, not at open: a writer set after this handle opened counts.
        let w = self
            .outbox_writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| StoreError::Backend("an outbox step without its writer".into()))?;
        let r = w(self.tenant, step);
        self.shared
            .note(Place::Outbox(self.tenant), r.as_ref(), true);
        r
    }
}

impl TenantStore for SqliteTenant {
    fn head(&self) -> Result<Seq, StoreError> {
        Ok(self.shared.read(|c| head(c))?)
    }

    fn collections(&self) -> Result<Vec<CollectionState>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT id, account, meta, remote, cursor, active_read, read_complete, last_read,
                   coverage, cov_start, cov_end, err_message, err_at, err_permanent,
                   synced_at, full_read_at, gone, push_resource
                 FROM collections ORDER BY id",
            )?;
            st.query_map([], collection_state)?.map(|r| r?).collect()
        })?)
    }

    fn entity(&self, id: EntityId, inc: Include) -> Result<Option<EntityView>, StoreError> {
        Ok(self.shared.read(|c| entity(c, id, inc))?)
    }

    fn item(&self, id: ItemId, inc: Include) -> Result<Option<ItemView>, StoreError> {
        Ok(self.shared.read(|c| item(c, id, inc))?)
    }

    fn items_by_remote(
        &self,
        col: CollectionId,
        keys: &[RemoteKey],
    ) -> Result<Vec<ItemState>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT i.id, i.entity, i.validator, i.raw_hash, i.schema_version,
                        i.mapping_version, i.tombstone, e.indexed_until,
                        i.versions, i.check_at
                 FROM items i LEFT JOIN entities e ON e.id = i.entity
                 WHERE i.collection = ?1 AND i.key = ?2",
            )?;
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                let s = st
                    .query_row(params![col.to_bytes(), k.0], |r| {
                        Ok((
                            ItemState {
                                key: k.clone(),
                                item: ItemId::from_bytes(r.get(0)?),
                                entity: EntityId::from_bytes(r.get(1)?),
                                validator: Validator(r.get(2)?),
                                raw_hash: RawHash(r.get(3)?),
                                schema_version: r.get(4)?,
                                mapping_version: r.get(5)?,
                                tombstone: r.get(6)?,
                                indexed_until: None,
                                versions: None,
                            },
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, Option<i64>>(9)?,
                        ))
                    })
                    .optional()?;
                if let Some((mut s, until, versions, check_at)) = s {
                    s.indexed_until = opt_ts(until)?;
                    s.versions = match (versions, check_at) {
                        (Some(json), at) => Some(Versions {
                            check_at: opt_ts(at)?,
                            ..serde_json::from_str(&json)
                                .map_err(|e| corrupt(format!("versions of {}: {e}", s.item)))?
                        }),
                        (None, None) => None,
                        (None, Some(_)) => {
                            return Err(corrupt(format!("a check of {} without versions", s.item)));
                        }
                    };
                    out.push(s);
                }
            }
            Ok(out)
        })?)
    }

    fn checks_due(
        &self,
        col: CollectionId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<RemoteKey>, StoreError> {
        Ok(self.shared.read(|c| {
            c.prepare_cached(
                "SELECT key FROM items WHERE collection = ?1 AND check_at <= ?2
                 ORDER BY check_at, key LIMIT ?3",
            )?
            .query_map(params![col.to_bytes(), us(now), limit], |r| {
                Ok(RemoteKey(r.get(0)?))
            })?
            .collect::<rusqlite::Result<_>>()
            .map_err(Into::into)
        })?)
    }

    fn next_check(&self, col: CollectionId) -> Result<Option<Timestamp>, StoreError> {
        Ok(self.shared.read(|c| {
            let at = c
                .prepare_cached(
                    "SELECT min(check_at) FROM items
                     WHERE collection = ?1 AND check_at IS NOT NULL",
                )?
                .query_row([col.to_bytes()], |r| r.get(0))?;
            opt_ts(at)
        })?)
    }

    fn collection_gone(&self, p: PlacementId) -> Result<bool, StoreError> {
        Ok(self.shared.read(|c| {
            Ok(c.prepare_cached(
                "SELECT NOT EXISTS (SELECT 1 FROM collections c
                                    WHERE c.id = p.collection AND c.gone = 0)
                 FROM placements p WHERE p.id = ?1",
            )?
            .query_row([p.to_bytes()], |r| r.get(0))
            .optional()?
            .unwrap_or(false))
        })?)
    }

    fn exceptions_of(
        &self,
        col: CollectionId,
        masters: &[RemoteKey],
    ) -> Result<Vec<(RemoteKey, RemoteKey)>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT key FROM items
                 WHERE collection = ?1 AND uid = ?2 AND key <> ?2 AND tombstone = 0",
            )?;
            let mut out = Vec::new();
            for m in masters {
                for k in st.query_map(params![col.to_bytes(), m.0], |r| r.get(0))? {
                    out.push((RemoteKey(k?), m.clone()));
                }
            }
            Ok(out)
        })?)
    }

    fn exception_at(
        &self,
        col: CollectionId,
        master: &RemoteKey,
        at: Timestamp,
    ) -> Result<Option<RemoteKey>, StoreError> {
        Ok(self.shared.read(|c| {
            Ok(c.prepare_cached(
                "SELECT key FROM items
                     WHERE collection = ?1 AND uid = ?2 AND recurrence_id = ?3 AND key <> ?2
                     ORDER BY tombstone, deleted_at DESC LIMIT 1",
            )?
            .query_row(params![col.to_bytes(), master.0, us(at)], |r| r.get(0))
            .optional()?
            .map(RemoteKey))
        })?)
    }

    fn pending_exceptions(&self, col: CollectionId) -> Result<Vec<PendingException>, StoreError> {
        Ok(self.shared.read(|c| exceptions::of(c, col))?)
    }

    fn write_exceptions(&mut self, w: &[ExceptionWrite]) -> Result<(), StoreError> {
        self.shared.write(|c| exceptions::write(c, w))?;
        // The rows are committed; the caller has not seen it yet.
        #[cfg(feature = "crash-points")]
        crate::crash::point("exceptions-written", true);
        Ok(())
    }

    fn stray_exceptions(&self, col: CollectionId) -> Result<Vec<ItemView>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT e.id FROM items e
                 WHERE e.collection = ?1 AND e.uid IS NOT NULL AND e.uid <> e.key
                   AND e.tombstone = 0 AND e.provisional = 0
                   AND NOT EXISTS (SELECT 1 FROM items m
                                   WHERE m.collection = ?1 AND m.key = e.uid AND m.tombstone = 0)
                 ORDER BY e.key",
            )?;
            let ids = st
                .query_map([col.to_bytes()], |r| r.get::<_, [u8; 16]>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.into_iter()
                .map(|id| {
                    item(c, ItemId::from_bytes(id), Include::default())?
                        .ok_or_else(|| corrupt("listed item vanished"))
                })
                .collect()
        })?)
    }

    fn range(&self, q: &RangeQuery) -> Result<RangePage, StoreError> {
        Ok(self.shared.read(|c| range(c, q))?)
    }

    fn changes(&self, since: Seq, limit: u32) -> Result<ChangesPage, StoreError> {
        Ok(self.shared.read(|c| changes(c, since, limit))?)
    }

    fn unseen_count(&self, col: CollectionId, read: ReadId) -> Result<u64, StoreError> {
        Ok(self.shared.read(|c| {
            let n: i64 = c
                .prepare_cached(&format!(
                    "SELECT count(*) FROM items WHERE collection = ?1 AND tombstone = 0 AND {UNSEEN}"
                ))?
                .query_row(params![col.to_bytes(), read.0 as i64], |r| r.get(0))?;
            Ok(n as u64)
        })?)
    }

    fn unseen(
        &self,
        col: CollectionId,
        read: ReadId,
        after: Option<&RemoteKey>,
        limit: u32,
    ) -> Result<Vec<RemoteKey>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT key FROM items WHERE collection = ?1 AND tombstone = 0 AND {UNSEEN}
                   AND key > ?3 ORDER BY key LIMIT ?4"
            ))?;
            st.query_map(
                params![
                    col.to_bytes(),
                    read.0 as i64,
                    after.map_or("", |k| k.0.as_str()),
                    limit
                ],
                |r| Ok(RemoteKey(r.get(0)?)),
            )?
            .collect::<rusqlite::Result<_>>()
            .map_err(Into::into)
        })?)
    }

    fn items(
        &self,
        col: CollectionId,
        after: Option<&RemoteKey>,
        limit: u32,
    ) -> Result<Option<Vec<ItemView>>, StoreError> {
        Ok(self.shared.read(|c| {
            let exists: bool = c
                .prepare_cached("SELECT EXISTS (SELECT 1 FROM collections WHERE id = ?1)")?
                .query_row([col.to_bytes()], |r| r.get(0))?;
            if !exists {
                return Ok(None);
            }
            // Driven by UNIQUE(collection, key).
            let mut st = c.prepare_cached(
                "SELECT id FROM items WHERE collection = ?1 AND (?2 IS NULL OR key > ?2)
                 ORDER BY key LIMIT ?3",
            )?;
            let ids = st
                .query_map(
                    params![col.to_bytes(), after.map(|k| k.0.as_str()), limit],
                    |r| r.get::<_, [u8; 16]>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.into_iter()
                .map(|id| {
                    item(c, ItemId::from_bytes(id), Include::default())?
                        .ok_or_else(|| corrupt("listed item vanished"))
                })
                .collect::<Result<Vec<_>>>()
                .map(Some)
        })?)
    }

    fn series_to_extend(&self, until: Timestamp, limit: u32) -> Result<Vec<SeriesRef>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT id, indexed_until FROM entities
                 WHERE indexed_until IS NOT NULL AND tombstone = 0 AND indexed_until < ?1
                   AND (series_last IS NULL OR series_last > indexed_until)
                 ORDER BY indexed_until, id LIMIT ?2",
            )?;
            let mut rows = st.query(params![us(until), limit])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(SeriesRef {
                    entity: EntityId::from_bytes(r.get(0)?),
                    indexed_until: ts(r.get(1)?)?,
                });
            }
            Ok(out)
        })?)
    }

    fn list_entities(
        &self,
        kind: EntityKind,
        collections: &[CollectionId],
        after: Option<EntityId>,
        limit: u32,
        inc: Include,
    ) -> Result<Vec<EntityView>, StoreError> {
        if collections.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.shared.read(|c| {
            // Driven by `entities_kind`; an empty blob sorts before every id.
            let ids = ids_page(
                c,
                "SELECT e.id FROM entities e
                 WHERE e.kind = ?1 AND e.tombstone = 0 AND e.id > ?2
                   AND EXISTS (SELECT 1 FROM placements p WHERE p.entity = e.id
                     AND p.tombstone = 0 AND p.collection IN ({cols}))
                 ORDER BY e.id LIMIT ?3",
                vec![
                    kind.as_str().to_owned().into(),
                    after.map_or(Vec::new(), |a| a.to_bytes().to_vec()).into(),
                    i64::from(limit).into(),
                ],
                collections,
            )?;
            let inc = Include { raw: false, ..inc };
            ids.into_iter()
                .map(|id| {
                    entity(c, EntityId::from_bytes(id), inc)?
                        .ok_or_else(|| corrupt("listed entity vanished"))
                })
                .collect()
        })?)
    }

    fn stale_items(
        &self,
        kind: EntityKind,
        collections: &[CollectionId],
        schema_version: u32,
        mapping_version: u32,
        after: Option<ItemId>,
        limit: u32,
    ) -> Result<Vec<ItemView>, StoreError> {
        if collections.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.shared.read(|c| {
            let ids = ids_page(
                c,
                "SELECT i.id FROM items i
                 WHERE i.kind = ?1 AND i.tombstone = 0 AND i.provisional = 0 AND i.id > ?2
                   AND (i.schema_version <> ?4 OR i.mapping_version <> ?5)
                   AND i.collection IN ({cols})
                 ORDER BY i.id LIMIT ?3",
                vec![
                    kind.as_str().to_owned().into(),
                    after.map_or(Vec::new(), |a| a.to_bytes().to_vec()).into(),
                    i64::from(limit).into(),
                    i64::from(schema_version).into(),
                    i64::from(mapping_version).into(),
                ],
                collections,
            )?;
            let inc = Include {
                placements: false,
                raw: true,
            };
            ids.into_iter()
                .map(|id| {
                    item(c, ItemId::from_bytes(id), inc)?
                        .ok_or_else(|| corrupt("listed item vanished"))
                })
                .collect()
        })?)
    }

    fn redecoded(
        &self,
        provider: &ProviderId,
        kind: EntityKind,
    ) -> Result<Option<(u32, u32)>, StoreError> {
        let (schema, mapping) = redecode_keys(provider, kind);
        Ok(self.shared.read(|c| {
            let get = |k: &str| -> Result<Option<u32>> {
                let v: Option<i64> = c
                    .query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))
                    .optional()?;
                v.map(|v| u32::try_from(v).map_err(corrupt)).transpose()
            };
            Ok(get(&schema)?.zip(get(&mapping)?))
        })?)
    }

    fn set_redecoded(
        &mut self,
        provider: &ProviderId,
        kind: EntityKind,
        schema: u32,
        mapping: u32,
    ) -> Result<(), StoreError> {
        let keys = redecode_keys(provider, kind);
        Ok(self.shared.write(|c| {
            for (k, v) in [(keys.0, schema), (keys.1, mapping)] {
                c.prepare_cached(
                    "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = ?2",
                )?
                .execute(params![k, i64::from(v)])?;
            }
            Ok(())
        })?)
    }

    fn stats(&self) -> Result<StoreStats, StoreError> {
        let s = &self.shared;
        let (head, items, entities) = s.read(|c| {
            let count = |sql: &str| -> Result<u64> {
                Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
            };
            Ok((
                head(c)?,
                count("SELECT count(*) FROM items WHERE tombstone = 0")?,
                count("SELECT count(*) FROM entities WHERE tombstone = 0")?,
            ))
        })?;
        let wal_bytes = s.wal_size();
        Ok(StoreStats {
            head,
            main_bytes: s.main_size(),
            wal_bytes,
            wal_max_bytes: s.stats.wal_max.load(Ordering::Relaxed),
            truncates: s.stats.truncates.load(Ordering::Relaxed),
            truncate_max: Duration::from_micros(s.stats.truncate_max_us.load(Ordering::Relaxed)),
            reset_failures: s.stats.reset_failures.load(Ordering::Relaxed),
            items,
            entities,
        })
    }

    fn apply_discovery(&mut self, d: &DiscoveryWrite) -> Result<(), StoreError> {
        // Durable (as every `write`): a collection's id is made up here and
        // handed to clients, whose acknowledged creates name it; a power loss
        // taking the collection back would orphan them (K2, tests/powerloss.rs
        // of musubi-syncd).
        Ok(self.shared.write(|c| {
            let account = d.account.to_bytes();
            let mut stored: HashMap<String, ([u8; 16], String, bool)> = c
                .prepare_cached("SELECT remote, id, meta, gone FROM collections WHERE account = ?1")?
                .query_map([account], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?
                .collect::<rusqlite::Result<_>>()?;
            let mut j = Journal::new(c)?;
            let mut listed = Vec::new();
            for rc in &d.collections {
                let meta = serde_json::to_string(rc)?;
                let remote = rc.remote.0.clone();
                match stored.get(&remote) {
                    Some((id, old, gone)) => {
                        if *old != meta || *gone {
                            c.prepare_cached("UPDATE collections SET meta = ?2, gone = 0 WHERE id = ?1")?
                                .execute(params![id, meta])?;
                            j.record(
                                ChangeTarget::Collection(CollectionId::from_bytes(*id)),
                                ChangeOp::Updated,
                            );
                        }
                    }
                    None => {
                        let id = random_id(c)?;
                        c.prepare_cached(
                            "INSERT INTO collections(id, account, remote, meta) VALUES (?1, ?2, ?3, ?4)",
                        )?
                        .execute(params![id, account, remote, meta])?;
                        j.record(
                            ChangeTarget::Collection(CollectionId::from_bytes(id)),
                            ChangeOp::Created,
                        );
                    }
                }
                let id = c.query_row(
                    "SELECT id FROM collections WHERE account = ?1 AND remote = ?2",
                    params![account, remote],
                    |r| r.get(0),
                )?;
                stored.insert(remote.clone(), (id, meta, false));
                listed.push(remote);
            }
            if d.complete {
                for (remote, (id, _, gone)) in &stored {
                    if !gone && !listed.contains(remote) {
                        c.prepare_cached("UPDATE collections SET gone = 1 WHERE id = ?1")?
                            .execute([id])?;
                        j.record(
                            ChangeTarget::Collection(CollectionId::from_bytes(*id)),
                            ChangeOp::Updated,
                        );
                    }
                }
            }
            j.flush(c, Timestamp::now()).map(drop)
        })?)
    }

    fn apply_page(&mut self, p: &PageWrite) -> Result<Seq, StoreError> {
        let seq = self.shared.write(|c| apply_page(c, p))?;
        // `main.db` has the occurrences the page took over from their series.
        #[cfg(feature = "crash-points")]
        if !p.exceptions.is_empty() {
            crate::crash::point("exceptions-handed", true);
        }
        Ok(seq)
    }

    fn redecode(&mut self, col: CollectionId, items: &[ItemWrite]) -> Result<Seq, StoreError> {
        Ok(self.shared.write(|c| {
            let id = col.to_bytes();
            read_state(c, id)?;
            let mut j = Journal::new(c)?;
            for w in items {
                redecode(c, &mut j, id, w)?;
            }
            j.flush(c, Timestamp::now())
        })?)
    }

    fn finish_full_read(&mut self, col: CollectionId, read: ReadId) -> Result<Seq, StoreError> {
        Ok(self.shared.write(|c| {
            let id = col.to_bytes();
            let st = read_state(c, id)?;
            let r = read.0 as i64;
            if st.active != Some(r) || !st.complete {
                return Err(StoreError::StaleRead.into());
            }
            let now = Timestamp::now();
            let mut j = Journal::new(c)?;
            for (item, entity) in live_items(c, id, UNSEEN, Some(r))? {
                tombstone(c, &mut j, item, entity, now)?;
            }
            c.prepare_cached(
                "UPDATE collections SET active_read = NULL, read_complete = 0, last_read = ?2
                 WHERE id = ?1",
            )?
            .execute(params![id, r])?;
            j.flush(c, now)
        })?)
    }

    fn purge_collection(&mut self, col: CollectionId) -> Result<Seq, StoreError> {
        #[cfg(feature = "crash-points")]
        crate::crash::point("purge", true);
        let head = self.shared.write(|c| {
            let id = col.to_bytes();
            read_state(c, id)?;
            let now = Timestamp::now();
            let mut j = Journal::new(c)?;
            for (item, entity) in live_items(c, id, "1", None)? {
                tombstone(c, &mut j, item, entity, now)?;
            }
            c.prepare_cached("DELETE FROM collections WHERE id = ?1")?
                .execute([id])?;
            j.record(ChangeTarget::Collection(col), ChangeOp::Deleted);
            j.flush(c, now)
        })?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("purge-committed", true);
        Ok(head)
    }

    fn drop_cursor(&mut self, col: CollectionId) -> Result<bool, StoreError> {
        #[cfg(feature = "crash-points")]
        crate::crash::point("cursor-drop", true);
        let dropped = self.shared.write(|c| {
            let n = c
                .prepare_cached(
                    "UPDATE collections SET cursor = NULL WHERE id = ?1 AND active_read IS NULL",
                )?
                .execute([col.to_bytes()])?;
            if n == 0 {
                let known: Option<i64> = c
                    .prepare_cached("SELECT 1 FROM collections WHERE id = ?1")?
                    .query_row([col.to_bytes()], |r| r.get(0))
                    .optional()?;
                known.ok_or(StoreError::NotFound)?;
            }
            Ok(n > 0)
        })?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("cursor-dropped", true);
        Ok(dropped)
    }

    fn set_push_resource(&mut self, col: CollectionId, resource: &str) -> Result<(), StoreError> {
        Ok(self.shared.write(|c| {
            let n = c
                .prepare_cached("UPDATE collections SET push_resource = ?2 WHERE id = ?1")?
                .execute(params![col.to_bytes(), resource])?;
            if n == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(())
        })?)
    }

    fn set_collection_state(
        &mut self,
        col: CollectionId,
        s: &CollectionStatus,
    ) -> Result<(), StoreError> {
        Ok(self.shared.write(|c| {
            let (coverage, cov) = match s.coverage {
                Coverage::None => (0, None),
                Coverage::Window(w) => (1, Some(w)),
                Coverage::Full => (2, None),
            };
            let n = c
                .prepare_cached(
                    "UPDATE collections SET coverage = ?2, cov_start = ?3, cov_end = ?4,
                       err_message = ?5, err_at = ?6, err_permanent = ?7,
                       synced_at = ?8, full_read_at = ?9
                     WHERE id = ?1",
                )?
                .execute(params![
                    col.to_bytes(),
                    coverage,
                    cov.map(|w| us(w.start())),
                    cov.map(|w| us(w.end())),
                    s.error.as_ref().map(|e| &e.message),
                    s.error.as_ref().map(|e| us(e.at)),
                    s.error.as_ref().map(|e| e.permanent),
                    s.synced_at.map(us),
                    s.full_read_at.map(us)
                ])?;
            if n == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(())
        })?)
    }

    fn set_collection_errors(
        &mut self,
        cols: &[CollectionId],
        e: &CollectionError,
    ) -> Result<(), StoreError> {
        Ok(self.shared.write(|c| {
            let mut st = c.prepare_cached(
                "UPDATE collections SET err_message = ?2, err_at = ?3, err_permanent = ?4
                 WHERE id = ?1",
            )?;
            for col in cols {
                if st.execute(params![col.to_bytes(), e.message, us(e.at), e.permanent])? == 0 {
                    return Err(StoreError::NotFound.into());
                }
            }
            Ok(())
        })?)
    }

    fn extend_occurrences(&mut self, w: &OccurrenceWrite) -> Result<(), StoreError> {
        Ok(self.shared.write(|c| {
            for ext in &w.extensions {
                let entity = ext.entity.to_bytes();
                let found: Option<(i64, [u8; 16], [u8; 16])> = c
                    .prepare_cached(
                        "SELECT e.indexed_until, i.id, i.collection
                         FROM entities e JOIN items i ON i.entity = e.id
                         WHERE e.id = ?1 AND e.tombstone = 0 AND e.indexed_until IS NOT NULL",
                    )?
                    .query_row([entity], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                // Re-indexed meanwhile (or gone): the rows were computed from a stale horizon.
                let Some((_, item, col)) = found.filter(|f| f.0 == us(ext.from)) else {
                    continue;
                };
                insert_occurrences(c, entity, item, col, &ext.rows)?;
                c.prepare_cached(
                    "UPDATE entities SET indexed_until = ?2, series_last = ?3 WHERE id = ?1",
                )?
                .execute(params![
                    entity,
                    us(ext.indexed_until),
                    ext.last.map(us)
                ])?;
            }
            Ok(())
        })?)
    }

    fn prune_clock(
        &mut self,
        now: Timestamp,
        older_than: Timestamp,
    ) -> Result<PruneClock, StoreError> {
        Ok(self.shared.write(|c| prune::clock(c, now, older_than))?)
    }

    fn prune(&mut self, older_than: Timestamp, step: PruneStep) -> Result<PruneInfo, StoreError> {
        if step.stage == PruneStage::Mutations {
            let limit = prune::BATCH as usize;
            let ended = self.shared.outbox(|o| o.ended(older_than, limit))?.len();
            if ended > 0 {
                self.outbox_step(OutboxStep::PruneEnded {
                    before: older_than,
                    limit,
                })?;
            }
            return Ok(PruneInfo {
                mutations: ended as u64,
                oldest: Seq(self.shared.read(|c| meta(c, "oldest"))? as u64),
                next: (ended == limit).then_some(step),
                ..PruneInfo::default()
            });
        }
        let unsettled = prune::Unsettled::new(&self.shared.outbox(|o| o.unsettled())?)?;
        Ok(self
            .shared
            .write(|c| prune::step(c, us(older_than), &unsettled, step))?)
    }

    fn projection(&self) -> Result<ProjectionState, StoreError> {
        let projected = Pos(self.shared.read(|c| meta(c, "projected"))? as u64);
        let m = self.shared.outbox(|o| o.meta())?;
        Ok(ProjectionState {
            projected,
            applied: Pos(m.applied),
            restored_at_pos: Pos(m.restored_at_pos),
        })
    }

    fn unprojected(&self, after: Pos, limit: u32) -> Result<Vec<Mutation>, StoreError> {
        self.shared.outbox(|o| o.unprojected(after, limit))
    }

    fn outstanding(&self, entity: EntityId) -> Result<Vec<Mutation>, StoreError> {
        let confirmed = self.shared.read(|c| Confirmed::read(c))?;
        self.shared.outbox(|o| o.outstanding(&confirmed, entity))
    }

    fn insert_deliveries(
        &mut self,
        recomputed: &[Pos],
        d: &[DeliveryWrite],
        stale: &[Pos],
    ) -> Result<(), StoreError> {
        self.outbox_step(OutboxStep::Deliveries {
            recomputed: recomputed.to_vec(),
            deliveries: d.to_vec(),
            stale: stale.to_vec(),
        })?;
        // Step 1 is committed in `outbox.db`, step 2 has not started.
        #[cfg(feature = "crash-points")]
        crate::crash::point("deliveries-committed", true);
        Ok(())
    }

    fn mark_stale(&mut self, stale: &[Pos]) -> Result<(), StoreError> {
        // `main.db` has the conflict rows; the marks are not written yet.
        #[cfg(feature = "crash-points")]
        crate::crash::point("stale-marks", true);
        self.insert_deliveries(&[], &[], stale)
    }

    fn project(&mut self, w: &ProjectionWrite) -> Result<Seq, StoreError> {
        let recorded = if w.placements.iter().any(|p| !p.settled.is_empty()) {
            let confirmed = self.shared.read(|c| Confirmed::read(c))?;
            self.shared.outbox(|o| o.recorded(&confirmed))?
        } else {
            Vec::new()
        };
        let seq = self.shared.write(|c| project(c, w, &recorded))?;
        // `main.db` has the projection; the caller has not seen it yet.
        #[cfg(feature = "crash-points")]
        {
            crate::crash::point("project-committed", true);
            let refused =
                |s: &musubi_model::store::Settled| matches!(s.answer, Answer::Refused { .. });
            // The outcomes of the refusal are not recorded yet.
            if w.placements.iter().flat_map(|p| &p.settled).any(refused) {
                crate::crash::point("refused", true);
            }
        }
        Ok(seq)
    }

    fn due_deliveries(&self, limit: u32) -> Result<Vec<DueDelivery>, StoreError> {
        let (projected, confirmed) = self
            .shared
            .read(|c| Ok((Pos(meta(c, "projected")? as u64), Confirmed::read(c)?)))?;
        self.shared
            .outbox(|o| o.due_deliveries(&confirmed, projected, limit))
    }

    fn unrecorded(&self) -> Result<Vec<DueDelivery>, StoreError> {
        let confirmed = self.shared.read(|c| Confirmed::read(c))?;
        self.shared.outbox(|o| o.unrecorded(&confirmed))
    }

    fn sent_deliveries(&self, kind: EntityKind) -> Result<Vec<DueDelivery>, StoreError> {
        let confirmed = self.shared.read(|c| Confirmed::read(c))?;
        self.shared.outbox(|o| o.sent_deliveries(&confirmed, kind))
    }

    fn mutation(&self, pos: Pos) -> Result<Option<Mutation>, StoreError> {
        self.shared.outbox(|o| o.mutation(pos))
    }

    fn deliveries_of(&self, mutation: Pos) -> Result<Vec<DueDelivery>, StoreError> {
        let confirmed = self.shared.read(|c| Confirmed::read(c))?;
        self.shared
            .outbox(|o| o.deliveries_of(&confirmed, mutation))
    }

    fn lost_in_restore(&self, pos: Pos) -> Result<bool, StoreError> {
        self.shared.outbox(|o| o.lost_in_restore(pos))
    }

    fn revivable(&self) -> Result<Vec<DueDelivery>, StoreError> {
        let confirmed = self.shared.read(|c| Confirmed::read(c))?;
        self.shared.outbox(|o| o.revivable(&confirmed))
    }

    fn conflicts(&self, entity: EntityId) -> Result<Vec<(u64, ConflictRow)>, StoreError> {
        let rows = self
            .shared
            .read(|c| read_conflicts(c, "entity = ?1 AND resolved IS NULL", entity.to_bytes()))?;
        Ok(rows.into_iter().map(|(id, r, _)| (id, r)).collect())
    }

    fn conflicted(&self, positions: &[Pos]) -> Result<Vec<Pos>, StoreError> {
        Ok(self.shared.read(|c| {
            let mut st = c.prepare_cached("SELECT 1 FROM conflict_mutations WHERE pos = ?1")?;
            let mut out = Vec::new();
            for &p in positions {
                if st.exists([pos_sql(p.0)?])? {
                    out.push(p);
                }
            }
            Ok(out)
        })?)
    }

    fn conflict(&self, id: u64) -> Result<Option<(ConflictRow, bool)>, StoreError> {
        let id = i64::try_from(id).map_err(|_| StoreError::NotFound)?;
        let mut rows = self.shared.read(|c| read_conflicts(c, "id = ?1", id))?;
        Ok(rows.pop().map(|(_, r, resolved)| (r, resolved)))
    }

    fn resolve_conflict(&mut self, id: u64) -> Result<bool, StoreError> {
        let id = i64::try_from(id).map_err(|_| StoreError::NotFound)?;
        Ok(self.shared.write(|c| {
            let n = c
                .prepare_cached(
                    "UPDATE conflicts SET resolved = ?2 WHERE id = ?1 AND resolved IS NULL",
                )?
                .execute(params![id, us(Timestamp::now())])?;
            Ok(n == 1)
        })?)
    }
}

/// Validator of an item whose stored state may differ from the provider's: it
/// equals none a provider gives, so the next full read fetches the item, and
/// it is not empty, which means "never delivered".
const UNKNOWN_VALIDATOR: &str = "outbox-lost";

/// For a tenant whose outbox is gone ([`crate::outbox_loss`]), in one
/// transaction: no delivery and no conflict is left open, and every collection
/// is read again in full, item by item. Returns the placements that were not
/// `synced` and the collections.
pub(crate) fn read_again(c: &mut Connection, now: Timestamp) -> Result<(usize, usize)> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut j = Journal::new(&tx)?;
    let placements: Vec<[u8; 16]> = tx
        .prepare(
            "UPDATE placements SET delivery = ?1 WHERE delivery <> ?1 AND tombstone = 0
             RETURNING id",
        )?
        .query_map([enum_text(&Delivery::Synced)?], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for &p in &placements {
        j.record(
            ChangeTarget::Placement(PlacementId::from_bytes(p)),
            ChangeOp::Updated,
        );
    }
    tx.execute(
        "UPDATE conflicts SET resolved = ?1 WHERE resolved IS NULL",
        [us(now)],
    )?;
    // Not provisional: a created item the provider never got is then absent
    // from the full read like any other and goes with it.
    tx.execute(
        "UPDATE items SET validator = ?1, provisional = 0",
        [UNKNOWN_VALIDATOR],
    )?;
    // Without a cursor the next sync is a full read.
    let collections = tx.execute(
        "UPDATE collections SET cursor = NULL, active_read = NULL, read_complete = 0",
        [],
    )?;
    j.flush(&tx, now)?;
    tx.commit()?;
    Ok((placements.len(), collections))
}

/// [`TenantStore::project`] in the writer's transaction. `recorded` are the
/// rows of `settled_deliveries` and `refused_deliveries` the outbox no longer
/// needs ([`Outbox::recorded`]).
///
/// [`Outbox::recorded`]: crate::outbox::Outbox::recorded
fn project(c: &Connection, w: &ProjectionWrite, recorded: &[(i64, String)]) -> Result<Seq> {
    if let Some(t) = w.through
        && t.0 <= meta(c, "projected")? as u64
    {
        return head(c);
    }
    let now = Timestamp::now();
    let mut j = Journal::new(c)?;
    for e in &w.entities {
        project_entity(c, &mut j, e, w.through.is_some(), now)?;
    }
    for p in &w.placements {
        placement_write(c, &mut j, p, now)?;
        settled(c, p)?;
    }
    for (mutation, placement) in recorded {
        for table in ["settled_deliveries", "refused_deliveries"] {
            c.prepare_cached(&format!(
                "DELETE FROM {table} WHERE mutation = ?1 AND hex(placement) = ?2"
            ))?
            .execute(params![mutation, placement])?;
        }
    }
    conflict_rows(c, &mut j, &w.conflicts)?;
    if let Some(t) = w.through {
        let t = pos_sql(t.0)?;
        c.prepare_cached("UPDATE meta SET v = ?1 WHERE k = 'projected'")?
            .execute([t])?;
    }
    let seq = j.flush(c, now)?;
    // Everything of the projection is written but not committed.
    #[cfg(feature = "crash-points")]
    crate::crash::point("project", true);
    Ok(seq)
}

/// Writes [`PlacementWrite::settled`], also when the placement itself is gone:
/// the delivery has ended either way.
fn settled(c: &Connection, p: &PlacementWrite) -> Result<()> {
    let mut applied = c.prepare_cached(
        "INSERT OR REPLACE INTO settled_deliveries(mutation, placement, sent_at)
         VALUES (?1, ?2, ?3)",
    )?;
    let mut refused = c.prepare_cached(
        "INSERT OR REPLACE INTO refused_deliveries(mutation, placement, outcome)
         VALUES (?1, ?2, ?3)",
    )?;
    let id = p.placement.to_bytes();
    for s in &p.settled {
        let m = pos_sql(s.mutation.0)?;
        match &s.answer {
            Answer::Applied { sent_at } => applied.execute(params![m, id, us(*sent_at)])?,
            Answer::Refused { outcome } => refused.execute(params![m, id, outcome])?,
        };
    }
    Ok(())
}

/// Inserts `rows` into `conflicts`, with the mutations each settles into
/// `conflict_mutations`, and marks each row's placement
/// `conflict` (docs/plan/phase3.md 4.2, 5.2).
fn conflict_rows(c: &Connection, j: &mut Journal, rows: &[ConflictRow]) -> Result<()> {
    let mut ins = c.prepare_cached(
        "INSERT INTO conflicts(entity, placement, field, ours, theirs, base, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut settles =
        c.prepare_cached("INSERT INTO conflict_mutations(pos, conflict) VALUES (?1, ?2)")?;
    // A tombstoned placement too: the journal shows the loss either way.
    let mut mark =
        c.prepare_cached("UPDATE placements SET delivery = ?2 WHERE id = ?1 AND delivery <> ?2")?;
    let mut all = c.prepare_cached("SELECT id FROM placements WHERE entity = ?1 ORDER BY id")?;
    for r in rows {
        let placements: Vec<[u8; 16]> = match r.placement {
            Some(p) => vec![p.to_bytes()],
            None => all
                .query_map([r.entity.to_bytes()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        };
        for placement in placements {
            let id = conflict_row(&mut ins, &mut mark, j, r, placement)?;
            for &p in &r.mutations {
                settles.execute(params![pos_sql(p.0)?, id])?;
            }
        }
    }
    Ok(())
}

fn conflict_row(
    ins: &mut rusqlite::CachedStatement<'_>,
    mark: &mut rusqlite::CachedStatement<'_>,
    j: &mut Journal,
    r: &ConflictRow,
    placement: [u8; 16],
) -> Result<i64> {
    let json = |v: &Option<CanonicalJson>| v.as_ref().map(|v| v.get().to_owned());
    let id = ins.insert(params![
        r.entity.to_bytes(),
        placement,
        r.field,
        json(&r.ours),
        json(&r.theirs),
        json(&r.base),
        us(r.at)
    ])?;
    if mark.execute(params![placement, enum_text(&Delivery::Conflict)?])? > 0 {
        j.record(
            ChangeTarget::Placement(PlacementId::from_bytes(placement)),
            ChangeOp::Updated,
        );
    }
    Ok(id)
}

/// The provider's object at `key` is the one the delivery of `item` wrote
/// (its answer, or `locate` with our content). Where the provider names a
/// created object itself (Google Tasks, People), an ingest that saw it first
/// made another item and entity of it: that entity goes, and its item takes
/// the reserved key `item` frees, so `key` moves to `item` and the provider
/// keeps one object behind one placement (docs/plan/phase3.md 5.2, K10). The
/// engine records this only once that entity has no edit on its way. Only a create
/// (`item` provisional) absorbs: an ingested item never takes another's key.
fn absorb_echo(
    c: &Connection,
    j: &mut Journal,
    item: [u8; 16],
    key: &RemoteKey,
    now: Timestamp,
) -> Result<()> {
    let echo: Option<([u8; 16], [u8; 16], bool, String)> = c
        .prepare_cached(
            "SELECT e.id, e.entity, e.tombstone = 0, o.key FROM items o
             JOIN items e ON e.collection = o.collection AND e.key = ?2 AND e.id <> o.id
             WHERE o.id = ?1 AND o.provisional = 1",
        )?
        .query_row(params![item, key.0], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((echo, entity, live, freed)) = echo else {
        return Ok(());
    };
    if live {
        tombstone(c, j, echo, entity, now)?;
    }
    // Swapped through a key no other item has; the caller then sets `key` on `item`.
    c.prepare_cached("UPDATE items SET key = ?2 WHERE id = ?1")?
        .execute(params![item, format!("{freed}~")])?;
    c.prepare_cached("UPDATE items SET key = ?2 WHERE id = ?1")?
        .execute(params![echo, freed])?;
    Ok(())
}

/// One [`PlacementWrite`] of the delivery worker. A late one for a placement
/// or item that is gone (absorbed, deleted at the provider) changes nothing:
/// its snapshot may name a key another item holds by now.
fn placement_write(
    c: &Connection,
    j: &mut Journal,
    p: &PlacementWrite,
    now: Timestamp,
) -> Result<()> {
    let id = p.placement.to_bytes();
    let (item, entity, live, gone): ([u8; 16], [u8; 16], bool, bool) = c
        .prepare_cached(
            "SELECT p.item, p.entity, e.tombstone = 0, p.tombstone = 1 OR i.tombstone = 1
             FROM placements p JOIN entities e ON e.id = p.entity
             JOIN items i ON i.id = p.item WHERE p.id = ?1",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?
        .ok_or(StoreError::NotFound)?;
    if gone {
        return Ok(());
    }
    if let Some(o) = &p.stored {
        let hash = o.raw.hash();
        c.prepare_cached("INSERT OR IGNORE INTO raw(hash, media_type, body) VALUES (?1, ?2, ?3)")?
            .execute(params![hash.0, enum_text(&o.raw.media_type)?, o.raw.body])?;
        absorb_echo(c, j, item, &o.key, now)?;
        // The provider has the item now: the collection's active full read
        // counts it seen, so a listing taken before our write cannot tombstone it.
        c.prepare_cached(
            "UPDATE items SET validator = ?2, raw_hash = ?3, schema_version = ?4,
               mapping_version = ?5, provisional = 0,
               seen = coalesce((SELECT active_read FROM collections WHERE id = items.collection), seen)
             WHERE id = ?1",
        )?
        .execute(params![
            item,
            o.validator.0,
            hash.0,
            o.schema_version,
            o.mapping_version
        ])?;
        c.prepare_cached("UPDATE items SET key = ?2 WHERE id = ?1 AND key <> ?2")?
            .execute(params![item, o.key.0])?;
    }
    if p.gone {
        let item_live = c
            .prepare_cached("SELECT tombstone = 0 FROM items WHERE id = ?1")?
            .query_row([item], |r| r.get::<_, bool>(0))?;
        if item_live && live {
            tombstone(c, j, item, entity, now)?;
        } else if item_live {
            // Our delete: the entity is tombstoned already.
            let at = us(now);
            c.prepare_cached("UPDATE items SET tombstone = 1, deleted_at = ?2 WHERE id = ?1")?
                .execute(params![item, at])?;
            c.prepare_cached("UPDATE placements SET tombstone = 1, deleted_at = ?2 WHERE id = ?1")?
                .execute(params![id, at])?;
            j.record(ChangeTarget::Placement(p.placement), ChangeOp::Deleted);
        }
    }
    if let Some(v) = &p.versions {
        c.prepare_cached("UPDATE items SET versions = ?2, check_at = ?3 WHERE id = ?1")?
            .execute(params![item, serde_json::to_string(v)?, v.check_at.map(us)])?;
    }
    if let Some(h) = &p.delivered_hash {
        c.prepare_cached("UPDATE placements SET delivered_hash = ?2 WHERE id = ?1")?
            .execute(params![id, h.0])?;
    }
    if let Some(d) = &p.delivery
        && c.prepare_cached("UPDATE placements SET delivery = ?2 WHERE id = ?1 AND delivery <> ?2")?
            .execute(params![id, enum_text(d)?])?
            > 0
    {
        j.record(ChangeTarget::Placement(p.placement), ChangeOp::Updated);
    }
    Ok(())
}

/// The `conflicts` rows matching `filter` (one parameter, `?1`), with their
/// ids and whether they are resolved.
fn read_conflicts(
    c: &Connection,
    filter: &str,
    p: impl rusqlite::ToSql,
) -> Result<Vec<(u64, ConflictRow, bool)>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT id, entity, placement, field, ours, theirs, base, at, resolved IS NOT NULL
         FROM conflicts
         WHERE {filter} ORDER BY id"
    ))?;
    let rows = st
        .query_map([p], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, [u8; 16]>(1)?,
                r.get::<_, [u8; 16]>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, bool>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut settles =
        c.prepare_cached("SELECT pos FROM conflict_mutations WHERE conflict = ?1 ORDER BY pos")?;
    rows.into_iter()
        .map(
            |(id, entity, placement, field, ours, theirs, base, at, resolved)| {
                let mutations = settles
                    .query_map([id], |r| r.get::<_, i64>(0))?
                    .map(|p| {
                        let p = p?;
                        u64::try_from(p)
                            .map(Pos)
                            .map_err(|_| corrupt(format!("conflict {id}: mutation position {p}")))
                    })
                    .collect::<Result<_>>()?;
                let row = ConflictRow {
                    entity: EntityId::from_bytes(entity),
                    placement: Some(PlacementId::from_bytes(placement)),
                    field,
                    ours: canonical(ours)?,
                    theirs: canonical(theirs)?,
                    base: canonical(base)?,
                    at: ts(at)?,
                    mutations,
                };
                Ok((id as u64, row, resolved))
            },
        )
        .collect()
}

/// One entity of a projection. `pending` marks its placements' delivery
/// `pending` (a projection of new mutations, not a compensating one).
fn project_entity(
    c: &Connection,
    j: &mut Journal,
    e: &EntityProjection,
    pending: bool,
    now: Timestamp,
) -> Result<()> {
    let id = e.entity.to_bytes();
    let kind = e.kind.as_str();
    let rev = i64::try_from(e.rev).map_err(|_| corrupt(format!("revision {} over i64", e.rev)))?;
    if let Some(p) = &e.created {
        let doc = e
            .canonical
            .as_deref()
            .ok_or_else(|| corrupt(format!("create of {} without a document", e.entity)))?;
        let seq = j.record(ChangeTarget::Entity(e.entity), ChangeOp::Created);
        c.prepare_cached("INSERT INTO entities(id, kind, rev, seq) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![id, kind, rev, seq as i64])?;
        c.prepare_cached("INSERT OR IGNORE INTO raw(hash, media_type, body) VALUES (?1, ?2, ?3)")?
            .execute(params![
                p.raw_hash.0,
                enum_text(&p.raw.media_type)?,
                p.raw.body
            ])?;
        // An event's series key is its own remote key, as ingest sets it.
        let uid = (e.kind == EntityKind::Event).then_some(p.key.0.as_str());
        let item = p.item.to_bytes();
        c.prepare_cached(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version, observed, uid, provisional)
             VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7, ?8, ?9, ?10, 1)",
        )?
        .execute(params![
            item,
            p.collection.to_bytes(),
            p.key.0,
            id,
            kind,
            p.raw_hash.0,
            p.schema_version,
            p.mapping_version,
            doc.get(),
            uid
        ])?;
        c.prepare_cached(
            "INSERT INTO placements(id, entity, item, collection, role, direction, projection,
               origin, delivery)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(params![
            p.placement.to_bytes(),
            id,
            item,
            p.collection.to_bytes(),
            enum_text(&Role::Primary)?,
            enum_text(&Direction::Both)?,
            enum_text(&Projection::Full)?,
            enum_text(&Origin::Manual)?,
            enum_text(&Delivery::Pending)?
        ])?;
        j.record(ChangeTarget::Placement(p.placement), ChangeOp::Created);
    } else {
        let tombstone: bool = c
            .prepare_cached("SELECT tombstone FROM entities WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?
            .ok_or(StoreError::NotFound)?;
        match e.canonical.as_deref() {
            Some(doc) => {
                let op = if tombstone {
                    ChangeOp::Created
                } else {
                    ChangeOp::Updated
                };
                let seq = j.record(ChangeTarget::Entity(e.entity), op);
                c.prepare_cached("UPDATE entities SET rev = ?2, seq = ?3 WHERE id = ?1")?
                    .execute(params![id, rev, seq as i64])?;
                set_live(c, id, kind)?;
                c.prepare_cached("UPDATE items SET observed = ?2 WHERE entity = ?1")?
                    .execute(params![id, doc.get()])?;
            }
            None => {
                let seq = j.record(ChangeTarget::Entity(e.entity), ChangeOp::Deleted);
                c.prepare_cached(
                    "UPDATE entities SET rev = ?2, seq = ?3, tombstone = 1, deleted_at = ?4
                     WHERE id = ?1",
                )?
                .execute(params![id, rev, seq as i64, us(now)])?;
            }
        }
        if pending {
            let changed: Vec<[u8; 16]> = c
                .prepare_cached(
                    "UPDATE placements SET delivery = ?2
                     WHERE entity = ?1 AND tombstone = 0 AND delivery <> ?2 RETURNING id",
                )?
                .query_map(params![id, enum_text(&Delivery::Pending)?], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for p in changed {
                j.record(
                    ChangeTarget::Placement(PlacementId::from_bytes(p)),
                    ChangeOp::Updated,
                );
            }
        }
    }
    set_series(c, id, e.occurrences.series)?;
    if e.canonical.is_none() || e.occurrences.rows.is_empty() {
        c.prepare_cached("DELETE FROM occurrences WHERE entity = ?1")?
            .execute([id])?;
        return Ok(());
    }
    let (item, col): ([u8; 16], [u8; 16]) = c
        .prepare_cached(
            "SELECT item, collection FROM placements WHERE entity = ?1 AND tombstone = 0
             ORDER BY role = 'primary' DESC LIMIT 1",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or_else(|| corrupt(format!("entity {} without a placement", e.entity)))?;
    replace_occurrences(c, id, item, col, &e.occurrences.rows)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use jiff::tz::TimeZone;
    use musubi_model::TimeWindow;

    use super::*;
    use crate::schema::{MAIN_MIGRATIONS, migrate};

    const H: i64 = 3_600_000_000;

    /// VM steps and occurrences of one first-page `range` of `kinds` over `[from, to)` hours.
    fn range_steps(c: &mut Connection, kinds: &[EntityKind], from: i64, to: i64) -> (u64, usize) {
        let n = Arc::new(AtomicU64::new(0));
        let counter = n.clone();
        c.progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        let q = RangeQuery {
            window: TimeWindow::new(
                Timestamp::from_microsecond(from * H).unwrap(),
                Timestamp::from_microsecond(to * H).unwrap(),
            )
            .unwrap(),
            collections: None,
            kinds: kinds.to_vec(),
            done: None,
            zone: TimeZone::UTC,
            after: None,
            limit: 10_000,
            ids_only: true,
        };
        let p = range(c, &q).unwrap();
        c.progress_handler(0, None::<fn() -> bool>).unwrap();
        (n.load(Ordering::Relaxed), p.occurrences.len())
    }

    /// A multi-year occurrence is found without widening the scan of short
    /// ones, through the kind-first indexes and through the plain ones.
    #[test]
    fn long_occurrence_does_not_widen_the_range_scan() {
        for kinds in [&[EntityKind::Event][..], &OCCURRENCE_KINDS] {
            long_occurrence_does_not_widen_the_scan_of(kinds);
        }
    }

    fn long_occurrence_does_not_widen_the_scan_of(kinds: &[EntityKind]) {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, MAIN_MIGRATIONS).unwrap();
        c.execute_batch(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version) VALUES (x'00000000000000000000000000000001', x'00000000000000000000000000000002', 'k', x'00000000000000000000000000000003', 'event', 'v', x'00000000000000000000000000000004', 1, 1)",
        )
        .unwrap();
        let add = |c: &Connection, start: i64, end: i64| {
            c.execute(
                "INSERT INTO occurrences VALUES (?1, ?2, x'00000000000000000000000000000003', ?3, 0, x'00000000000000000000000000000002', x'00000000000000000000000000000001', 0, 'event')",
                params![start * H, end * H, NO_RID],
            )
            .unwrap();
        };
        // Two years of one-hour events every three hours before a one-day window.
        let day = 24 * 730;
        let rows = (0..day + 24)
            .step_by(3)
            .inspect(|h| add(&c, *h, h + 1))
            .count() as u64;
        let (base, found) = range_steps(&mut c, kinds, day, day + 24);
        assert_eq!(found, 8);

        add(&c, -24 * 365, day + 24 * 365);
        let (steps, found) = range_steps(&mut c, kinds, day, day + 24);
        assert_eq!(found, 9, "the long occurrence is found, {kinds:?}");
        // A scan visiting every row costs several steps per row.
        assert!(
            steps < 2 * base && steps < rows,
            "{kinds:?}: {steps} VM steps, {base} without it, {rows} rows"
        );
    }

    /// R1 (docs/plan/phase2.md 12.9): an event range walks
    /// `occurrences_kind_time`, so task rows in its window cost it no VM step;
    /// a range over both kinds pages through every row in order.
    #[test]
    fn task_rows_in_the_window_cost_an_event_range_nothing() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, MAIN_MIGRATIONS).unwrap();
        // Item `n` and its entity as 16-byte ids.
        let id = |n: u8| (n as u128).to_be_bytes();
        c.execute(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version) VALUES
               (?1, x'c0', 'e', ?3, 'event', 'v', x'00', 1, 1),
               (?2, x'c0', 't', ?4, 'task', 'v', x'00', 1, 1)",
            params![id(1), id(2), id(0xe1), id(0xe2)],
        )
        .unwrap();
        let add = |c: &Connection, item: u8, start: i64, rid: i64| {
            let kind = if item == 1 { "event" } else { "task" };
            c.execute(
                "INSERT INTO occurrences VALUES (?1, ?2, ?3, ?4, 0, x'c0', ?5, 0, ?6)",
                params![
                    start * H,
                    (start + 1) * H,
                    id(0xe0 | item),
                    rid,
                    id(item),
                    kind
                ],
            )
            .unwrap();
        };
        // A 30-day window with an event every 3 hours.
        let window = 24 * 30;
        for h in (0..window).step_by(3) {
            add(&c, 1, h, h);
        }
        // The second call: the first one also counts one-time statement setup.
        range_steps(&mut c, &[EntityKind::Event], 0, window);
        let (base, events) = range_steps(&mut c, &[EntityKind::Event], 0, window);
        assert_eq!(events, 240);
        for n in [1_500i64, 15_000] {
            let have: i64 = c
                .query_row(
                    "SELECT count(*) FROM occurrences WHERE item = ?1",
                    [id(2)],
                    |r| r.get(0),
                )
                .unwrap();
            for i in have..n {
                add(&c, 2, i * window / n, i);
            }
            let (steps, found) = range_steps(&mut c, &[EntityKind::Event], 0, window);
            assert_eq!(found, events, "task rows are filtered out");
            // A deeper index costs a step or two; per task row it costs none.
            assert!(
                steps.abs_diff(base) < 16,
                "{steps} VM steps with {n} task rows, {base} without"
            );
        }

        // Both kinds, 1 000 per page: every row once, in page order.
        let mut q = RangeQuery {
            window: TimeWindow::new(
                Timestamp::from_microsecond(0).unwrap(),
                Timestamp::from_microsecond(window * H).unwrap(),
            )
            .unwrap(),
            collections: None,
            kinds: vec![EntityKind::Task, EntityKind::Event],
            done: None,
            zone: TimeZone::UTC,
            after: None,
            limit: 1_000,
            ids_only: true,
        };
        let mut seen = Vec::new();
        loop {
            let p = range(&c, &q).unwrap();
            seen.extend(p.occurrences.iter().map(|o| {
                let rid = o.recurrence_id.map_or(NO_RID, us);
                (us(o.start), o.entity.to_bytes(), rid, o.kind)
            }));
            match p.next {
                Some(next) => q.after = Some(next),
                None => break,
            }
        }
        assert_eq!(seen.len(), 240 + 15_000);
        assert!(
            seen.windows(2)
                .all(|w| (w[0].0, w[0].1, w[0].2) < (w[1].0, w[1].1, w[1].2))
        );
        let tasks = seen.iter().filter(|o| o.3 == EntityKind::Task).count();
        assert_eq!(tasks, 15_000);
    }
}
