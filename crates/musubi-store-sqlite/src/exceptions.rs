//! The table `pending_exceptions` ([`PendingException`]).

use musubi_model::id::{CollectionId, EntityId, PlacementId};
use musubi_model::remote::RemoteKey;
use musubi_model::store::{ExceptionWrite, PendingException, Pos};
use rusqlite::{Connection, params};
use serde_json::value::RawValue;

use crate::outbox::pos_sql;
use crate::{Result, enum_text, parse_enum};

/// `TenantStore::pending_exceptions`.
pub(crate) fn of(c: &Connection, col: CollectionId) -> Result<Vec<PendingException>> {
    let mut st = c.prepare_cached(
        "SELECT x.placement, x.entity, x.mutation, x.occurrence, x.key, x.wanted, x.state
         FROM pending_exceptions x JOIN placements p ON p.id = x.placement
         WHERE p.collection = ?1 ORDER BY x.placement, x.occurrence",
    )?;
    let mut rows = st.query([col.to_bytes()])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(PendingException {
            placement: PlacementId::from_bytes(r.get(0)?),
            entity: EntityId::from_bytes(r.get(1)?),
            mutation: Pos(r.get::<_, i64>(2)? as u64),
            occurrence: r.get(3)?,
            key: RemoteKey(r.get(4)?),
            wanted: RawValue::from_string(r.get(5)?)?,
            state: parse_enum(r.get(6)?)?,
        });
    }
    Ok(out)
}

/// Writes `w`, in the caller's transaction.
pub(crate) fn write(c: &Connection, w: &[ExceptionWrite]) -> Result<()> {
    for x in w {
        match x {
            ExceptionWrite::Put(x) => c
                .prepare_cached(
                    "INSERT OR REPLACE INTO pending_exceptions
                       (placement, occurrence, key, entity, mutation, wanted, state)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?
                .execute(params![
                    x.placement.to_bytes(),
                    x.occurrence,
                    x.key.0,
                    x.entity.to_bytes(),
                    pos_sql(x.mutation.0)?,
                    x.wanted.get(),
                    enum_text(&x.state)?
                ])?,
            ExceptionWrite::Remove {
                placement,
                occurrence,
            } => c
                .prepare_cached(
                    "DELETE FROM pending_exceptions WHERE placement = ?1 AND occurrence = ?2",
                )?
                .execute(params![placement.to_bytes(), occurrence])?,
        };
    }
    Ok(())
}
