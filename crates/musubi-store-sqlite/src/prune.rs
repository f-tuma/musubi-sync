//! [`TenantStore::prune`](musubi_model::store::TenantStore::prune) on `main.db`.

use musubi_model::id::{EntityId, Seq};
use musubi_model::store::PruneInfo;
use rusqlite::{OptionalExtension, Transaction, params};

use crate::tenant::meta;
use crate::{Result, corrupt};

/// Removes journal entries and tombstones from before `cut` (µs since the
/// epoch), and raw bodies no item refers to.
///
/// A tombstone stays, whatever its age, while something still needs it:
/// - its entity is one of `unsettled`, whose deliveries read the entity, item
///   and placement to finish or to fail visibly;
/// - a row that stays refers to it: a local delete tombstones the entity at
///   once, its item and placement only when the provider confirmed it.
pub(crate) fn prune(c: &Transaction<'_>, cut: i64, unsettled: &[EntityId]) -> Result<PruneInfo> {
    // Walks seq order up to the first young entry: cost follows what is
    // pruned, not the journal size. Entries after a young one stay.
    let first_kept: Option<i64> = c
        .query_row(
            "SELECT seq FROM changes WHERE at >= ?1 ORDER BY seq LIMIT 1",
            [cut],
            |r| r.get(0),
        )
        .optional()?;
    let last: Option<i64> = match first_kept {
        Some(k) => Some(k - 1).filter(|l| *l > 0),
        None => c.query_row("SELECT max(seq) FROM changes", [], |r| r.get(0))?,
    };
    let mut info = PruneInfo::default();
    if let Some(last) = last {
        info.changes = c.execute("DELETE FROM changes WHERE seq <= ?1", [last])? as u64;
        c.execute("UPDATE meta SET v = max(v, ?1) WHERE k = 'oldest'", [last])?;
    }
    let unsettled: Vec<String> = unsettled
        .iter()
        .map(|e| e.to_bytes().iter().map(|b| format!("{b:02X}")).collect())
        .collect();
    let unsettled = serde_json::to_string(&unsettled).map_err(corrupt)?;
    // In this order: each table refers to the ones after it.
    for (table, entity, unreferenced) in [
        ("placements", "entity", ""),
        (
            "items",
            "entity",
            "AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.item = items.id)",
        ),
        (
            "entities",
            "id",
            "AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.entity = entities.id)
             AND NOT EXISTS (SELECT 1 FROM items i WHERE i.entity = entities.id)",
        ),
    ] {
        info.tombstones += c.execute(
            &format!(
                "DELETE FROM {table} WHERE tombstone = 1 AND deleted_at < ?1
                   AND hex({entity}) NOT IN (SELECT value FROM json_each(?2)) {unreferenced}"
            ),
            params![cut, unsettled],
        )? as u64;
    }
    // Bodies no item refers to any more (replaced content, pruned items).
    info.raw = c.execute(
        "DELETE FROM raw WHERE NOT EXISTS (SELECT 1 FROM items WHERE raw_hash = raw.hash)",
        [],
    )? as u64;
    info.oldest = Seq(meta(c, "oldest")? as u64);
    // Everything deleted, nothing committed.
    #[cfg(feature = "crash-points")]
    crate::crash::point("prune", true);
    Ok(info)
}
