//! [`TenantStore::prune`](musubi_model::store::TenantStore::prune) on `main.db`,
//! one bounded transaction at a time.

use jiff::Timestamp;
use musubi_model::id::{EntityId, Seq};
use musubi_model::store::{Pos, PruneClock, PruneInfo, PruneStage, PruneStep};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::outbox::pos_sql;
use crate::tenant::meta;
use crate::{Result, corrupt, opt_ts, us};

/// Rows one step looks at, and journal entries or mutations it removes at
/// most: the writer is held for a fraction of the time a request waits for
/// its projection.
pub(crate) const BATCH: i64 = 2_000;

/// What the outbox may still send, read ahead of the transaction: a mutation
/// accepted later is of an entity live until now, whose tombstone is younger
/// than any cut.
pub(crate) struct Unsettled {
    /// Upper-case hex ids, a JSON array.
    entities: String,
    /// Positions, a JSON array.
    mutations: String,
}

impl Unsettled {
    pub(crate) fn new(rows: &[(EntityId, Pos)]) -> Result<Self> {
        let hex =
            |e: &EntityId| -> String { e.to_bytes().iter().map(|b| format!("{b:02X}")).collect() };
        let entities: Vec<String> = rows.iter().map(|(e, _)| hex(e)).collect();
        let mutations = rows
            .iter()
            .map(|(_, p)| pos_sql(p.0))
            .collect::<Result<Vec<i64>>>()?;
        Ok(Self {
            entities: serde_json::to_string(&entities).map_err(corrupt)?,
            mutations: serde_json::to_string(&mutations).map_err(corrupt)?,
        })
    }
}

/// [`TenantStore::prune_clock`](musubi_model::store::TenantStore::prune_clock);
/// `meta` keeps the last run (`prune_seen`) and whether it was skipped
/// (`prune_skipped`).
pub(crate) fn clock(
    c: &Transaction<'_>,
    now: Timestamp,
    older_than: Timestamp,
) -> Result<PruneClock> {
    let get = |k: &str| -> Result<Option<i64>> {
        Ok(
            c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0))
                .optional()?,
        )
    };
    let seen = get("prune_seen")?;
    let skipped = get("prune_skipped")?.is_some_and(|v| v != 0);
    let entry: Option<i64> = c
        .query_row(
            "SELECT at FROM changes ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let at = us(now);
    let forgiven = skipped && seen.is_some_and(|s| s <= at);
    let found = if forgiven {
        PruneClock::Steady
    } else if let Some(newest) = opt_ts(seen.max(entry).filter(|n| at < *n))? {
        PruneClock::Behind { newest }
    } else if let Some(last) = opt_ts(seen.or(entry).filter(|l| *l < us(older_than)))? {
        PruneClock::Ahead { last }
    } else {
        PruneClock::Steady
    };
    let mut set = c.prepare_cached("INSERT OR REPLACE INTO meta VALUES (?1, ?2)")?;
    set.execute(params!["prune_seen", at])?;
    set.execute(params!["prune_skipped", found != PruneClock::Steady])?;
    Ok(found)
}

/// One step of a prune of everything before `cut` (µs since the epoch).
///
/// A tombstone stays, whatever its age, while something still needs it:
/// - its entity is `unsettled`: the deliveries read the entity, item and
///   placement to finish or to fail visibly;
/// - a row that stays refers to it: a local delete tombstones the entity at
///   once, its item and placement only when the provider confirmed it.
///
/// [`PruneStage::Mutations`] is the outbox's.
pub(crate) fn step(
    c: &Transaction<'_>,
    cut: i64,
    unsettled: &Unsettled,
    step: PruneStep,
) -> Result<PruneInfo> {
    let mut info = PruneInfo::default();
    let after = step.after;
    let (table, then) = match step.stage {
        PruneStage::Journal => ("changes", PruneStage::Items),
        PruneStage::Items => ("items", PruneStage::Entities),
        PruneStage::Entities => ("entities", PruneStage::Raw),
        PruneStage::Raw => ("raw", PruneStage::Conflicts),
        PruneStage::Conflicts => ("conflicts", PruneStage::Mutations),
        PruneStage::Mutations => {
            return Err(corrupt("a prune of mutations in main.db"));
        }
    };
    let end: Option<i64> = c.query_row(
        &format!(
            "SELECT max(n) FROM (SELECT rowid AS n FROM {table} WHERE rowid > ?1
                                 ORDER BY rowid LIMIT ?2)"
        ),
        params![after, BATCH],
        |r| r.get(0),
    )?;
    let mut resume = end;
    if let Some(end) = end {
        match step.stage {
            PruneStage::Journal => resume = journal(c, cut, after, end, &mut info)?,
            PruneStage::Items => items(c, cut, unsettled, after, end, &mut info)?,
            PruneStage::Entities => {
                info.tombstones = c.execute(
                    "DELETE FROM entities WHERE rowid > ?3 AND rowid <= ?4
                       AND tombstone = 1 AND deleted_at < ?1
                       AND hex(id) NOT IN (SELECT value FROM json_each(?2))
                       AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.entity = entities.id)
                       AND NOT EXISTS (SELECT 1 FROM items i WHERE i.entity = entities.id)",
                    params![cut, unsettled.entities, after, end],
                )? as u64;
            }
            PruneStage::Raw => {
                info.raw = c.execute(
                    "DELETE FROM raw WHERE rowid > ?1 AND rowid <= ?2
                       AND NOT EXISTS (SELECT 1 FROM items WHERE raw_hash = raw.hash)",
                    [after, end],
                )? as u64;
            }
            PruneStage::Conflicts => conflicts(c, cut, unsettled, after, end, &mut info)?,
            PruneStage::Mutations => {}
        }
    }
    info.oldest = Seq(meta(c, "oldest")? as u64);
    info.next = Some(match resume {
        Some(after) => PruneStep {
            stage: step.stage,
            after,
        },
        None => PruneStep {
            stage: then,
            after: 0,
        },
    });
    // The step is written but not committed.
    #[cfg(feature = "crash-points")]
    crate::crash::point("prune", true);
    Ok(info)
}

/// Removes the entries up to the last old one before the first young one, so
/// the cost follows what is pruned, not the journal's size. Entries stamped in
/// the future (by a clock that was ahead) are neither: they are passed over
/// and go with an old entry after them, which proves them old. Returns where
/// to go on, `None` when done.
fn journal(
    c: &Connection,
    cut: i64,
    after: i64,
    end: i64,
    info: &mut PruneInfo,
) -> Result<Option<i64>> {
    let now = us(Timestamp::now());
    let young: Option<i64> = c.query_row(
        "SELECT min(seq) FROM changes WHERE seq > ?1 AND seq <= ?2 AND at >= ?3 AND at <= ?4",
        [after, end, cut, now],
        |r| r.get(0),
    )?;
    let old: Option<i64> = c.query_row(
        "SELECT max(seq) FROM changes WHERE seq > ?1 AND seq <= ?2 AND at < ?3",
        [after, young.map_or(end, |y| y - 1), cut],
        |r| r.get(0),
    )?;
    if let Some(old) = old {
        // Passed-over entries may make it more than one batch.
        let full: i64 = c.query_row(
            "SELECT max(seq) FROM (SELECT seq FROM changes ORDER BY seq LIMIT ?1)",
            [BATCH],
            |r| r.get(0),
        )?;
        let last = old.min(full);
        info.changes = c.execute("DELETE FROM changes WHERE seq <= ?1", [last])? as u64;
        c.execute("UPDATE meta SET v = max(v, ?1) WHERE k = 'oldest'", [last])?;
        if last < old {
            return Ok(Some(after));
        }
    }
    Ok(young.is_none().then_some(end))
}

/// Removes tombstoned items together with their placements: an item seen again
/// at its key takes its placement up with it.
fn items(
    c: &Connection,
    cut: i64,
    unsettled: &Unsettled,
    after: i64,
    end: i64,
    info: &mut PruneInfo,
) -> Result<()> {
    const OLD: &str = "tombstone = 1 AND deleted_at < ?1
        AND hex(entity) NOT IN (SELECT value FROM json_each(?2))";
    for sql in [
        format!(
            "DELETE FROM placements WHERE {OLD} AND item IN (
               SELECT id FROM items WHERE rowid > ?3 AND rowid <= ?4 AND {OLD})"
        ),
        format!(
            "DELETE FROM items WHERE rowid > ?3 AND rowid <= ?4 AND {OLD}
               AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.item = items.id)"
        ),
    ] {
        info.tombstones += c.execute(&sql, params![cut, unsettled.entities, after, end])? as u64;
    }
    // Nothing is left to hand an occurrence over from.
    c.execute(
        "DELETE FROM pending_exceptions WHERE placement NOT IN (SELECT id FROM placements)",
        [],
    )?;
    Ok(())
}

/// Removes conflicts resolved before `cut` with their links, unless one of
/// their mutations is unsettled: until its delivery ends, the link is what
/// tells that it lost ([`TenantStore::conflicted`]).
///
/// [`TenantStore::conflicted`]: musubi_model::store::TenantStore::conflicted
fn conflicts(
    c: &Connection,
    cut: i64,
    unsettled: &Unsettled,
    after: i64,
    end: i64,
    info: &mut PruneInfo,
) -> Result<()> {
    info.conflicts = c.execute(
        "DELETE FROM conflicts WHERE id > ?3 AND id <= ?4 AND resolved < ?1
           AND NOT EXISTS (SELECT 1 FROM conflict_mutations m WHERE m.conflict = conflicts.id
                             AND m.pos IN (SELECT value FROM json_each(?2)))",
        params![cut, unsettled.mutations, after, end],
    )? as u64;
    c.execute(
        "DELETE FROM conflict_mutations WHERE conflict > ?1 AND conflict <= ?2
           AND NOT EXISTS (SELECT 1 FROM conflicts c WHERE c.id = conflict_mutations.conflict)",
        [after, end],
    )?;
    Ok(())
}
