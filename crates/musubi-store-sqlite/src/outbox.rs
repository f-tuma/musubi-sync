//! A tenant's `outbox.db` (docs/plan/phase3.md 4.2): `OUTBOX_V1`, the Accept
//! applier, the durability barrier, the idempotency lookup, pruning and the
//! restore marker, and the reads and step 1 of the projection. WAL with
//! `synchronous=NORMAL`. The accept log's applier is its one writer: it
//! applies the records and runs projection step 1 for the tenant writer
//! ([`OutboxWriter`]); everyone else reads.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::error::StoreError;
use musubi_model::id::{CollectionId, EntityId, PlacementId, TenantId};
use musubi_model::kind::EntityKind;
use musubi_model::remote::RemoteKey;
use musubi_model::store::{
    AcceptBody, Cmd, CmdKind, DeliveryState, DeliveryWrite, DueDelivery, Mutation, MutationOp,
    OutcomeBody, Pos, REVIVABLE, SentBody, created_placement, reserved_key,
};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
use serde_json::value::RawValue;

use crate::schema::{OUTBOX_MIGRATIONS, main_version, migrate, open_probe};
use crate::{
    Result, checkpoint_close, connect, connect_new, corrupt, enum_text, parse_enum, sync_dir, us,
};

/// The WAL a barrier and the applier's closing leave beside the file, in bytes.
/// Folding one in costs two syncs, so a tenant that writes little keeps its own.
pub(crate) const WAL_KEPT: u64 = 256 << 10;

/// The positions an outbox records (plan 3.5 and 4.2); a missing key is 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxMeta {
    /// Every record of the tenant up to here is applied.
    pub applied: u64,
    /// `applied` as of the last durability barrier.
    pub durable: u64,
    /// `applied` of the backup this outbox was restored from.
    pub restored_from: u64,
    /// The node's restore marker `R` when this outbox was restored.
    pub restored_at_pos: u64,
}

/// Where an idempotency key is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdemHit {
    /// By the mutation at `pos`, accepted for a request with this hash.
    Mutation {
        /// The mutation's position.
        pos: Pos,
        /// SHA-256 of the request that carried it.
        request_hash: [u8; 32],
    },
    /// By a mutation a restore lost (plan 3.5): `410 lost_in_restore`.
    Lost {
        /// The lost mutation's position.
        pos: Pos,
    },
}

/// What the tenant writer has the outbox's one writer do.
#[derive(Debug, Clone)]
pub enum OutboxStep {
    /// Projection step 1 (plan 4.3): [`Outbox::insert_deliveries`].
    Deliveries {
        /// The mutations projected.
        recomputed: Vec<Pos>,
        /// Their deliveries.
        deliveries: Vec<DeliveryWrite>,
        /// The mutations that lost a conflict.
        stale: Vec<Pos>,
    },
    /// [`Outbox::prune_ended`].
    PruneEnded {
        /// What is older goes.
        before: Timestamp,
        /// Mutations at most.
        limit: usize,
    },
}

/// Runs an [`OutboxStep`] of a tenant on its outbox ([`Outbox::step`]).
/// [`crate::acceptlog::Acceptor::outbox_writer`] makes one; a
/// [`crate::SqliteStorage`] gets it from
/// [`crate::SqliteStorage::set_outbox_writer`].
pub type OutboxWriter = Arc<dyn Fn(TenantId, OutboxStep) -> Result<(), StoreError> + Send + Sync>;

/// An open `outbox.db`.
pub struct Outbox {
    c: Connection,
}

/// `p` as an SQLite integer; `Corrupt` above `i64::MAX`.
pub(crate) fn pos_sql(p: u64) -> Result<i64> {
    i64::try_from(p).map_err(|_| corrupt(format!("position {p} over i64")))
}

fn meta_of(c: &Connection) -> Result<OutboxMeta> {
    let mut m = OutboxMeta::default();
    let mut st = c.prepare_cached("SELECT k, v FROM meta")?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (k, v): (String, i64) = (r.get(0)?, r.get(1)?);
        let v = u64::try_from(v).map_err(|_| corrupt(format!("outbox meta.{k} = {v}")))?;
        match k.as_str() {
            "applied" => m.applied = v,
            "durable" => m.durable = v,
            "restored_from" => m.restored_from = v,
            "restored_at_pos" => m.restored_at_pos = v,
            _ => {}
        }
    }
    Ok(m)
}

fn set(c: &Connection, k: &str, v: u64) -> Result<()> {
    c.execute(
        "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = ?2",
        params![k, pos_sql(v)?],
    )?;
    Ok(())
}

fn accept(
    tx: &Connection,
    tenant: TenantId,
    pos: Pos,
    idem_key: &str,
    request_hash: &[u8; 32],
    body: &[u8],
) -> Result<()> {
    let b = AcceptBody::decode(body)?;
    let p = pos_sql(pos.0)?;
    let (op, collection) = match b.op {
        MutationOp::Create { collection } => ("create", Some(collection.to_bytes())),
        MutationOp::Update => ("update", None),
        MutationOp::Delete => ("delete", None),
    };
    let edits = b.edits.as_ref().map(serde_json::to_string).transpose();
    let edits = edits.map_err(corrupt)?;
    let n = tx.execute(
        "INSERT INTO mutations(pos, entity, kind, op, collection, base_rev, patch, idem_key,
           request_hash, accepted_at, edits)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            p,
            b.entity.to_bytes(),
            b.kind.as_str(),
            op,
            collection,
            b.base_rev.map(|r| r as i64),
            b.patch.get().as_bytes(),
            idem_key,
            &request_hash[..],
            us(b.at),
            edits
        ],
    );
    match n {
        Ok(_) => {}
        // The accept path checked the key: a taken key here is a broken invariant, not a retry.
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
            return Err(corrupt(format!(
                "position {}: idempotency key {idem_key:?} already taken",
                pos.0
            )));
        }
        Err(e) => return Err(e.into()),
    }
    let deliveries: Vec<(PlacementId, Option<String>)> = match b.op {
        MutationOp::Create { collection } if b.placements.is_empty() => {
            let placement = created_placement(tenant, pos, collection);
            vec![(placement, Some(reserved_key(placement).0))]
        }
        MutationOp::Create { .. } => {
            return Err(corrupt(format!(
                "position {}: a create lists placements",
                pos.0
            )));
        }
        MutationOp::Update | MutationOp::Delete => {
            b.placements.iter().map(|&pl| (pl, None)).collect()
        }
    };
    let mut st = tx.prepare_cached(
        "INSERT INTO deliveries(mutation, placement, remote_key, state) VALUES (?1, ?2, ?3, 'pending')",
    )?;
    for (placement, key) in deliveries {
        st.execute(params![p, placement.to_bytes(), key])?;
    }
    Ok(())
}

/// The state of the delivery of `mutation` to `placement`; `Corrupt` if a
/// record names one the outbox does not have.
fn delivery_state(
    tx: &Connection,
    pos: Pos,
    mutation: Pos,
    placement: PlacementId,
) -> Result<DeliveryState> {
    let s: Option<String> = tx
        .prepare_cached("SELECT state FROM deliveries WHERE mutation = ?1 AND placement = ?2")?
        .query_row(params![pos_sql(mutation.0)?, placement.to_bytes()], |r| {
            r.get(0)
        })
        .optional()?;
    let s = s.ok_or_else(|| {
        corrupt(format!(
            "position {}: no delivery of mutation {} to {placement}",
            pos.0, mutation.0
        ))
    })?;
    parse_enum(s)
}

/// [`Outbox::sent_deliveries`]. The list of states is the condition of the
/// index `deliveries_due`, which SQLite does not infer from `= 'sent'`.
fn sent_of_kind() -> String {
    format!(
        "d.state IN ('pending','sent','uncertain') AND d.state = 'sent' AND NOT {CONFIRMED}
           AND m.kind = ?2 ORDER BY d.mutation, d.id"
    )
}

fn deliveries_sql(filter: &str) -> String {
    format!(
        "SELECT d.id, d.mutation, d.placement, d.remote_key,
           CASE WHEN NOT {CONFIRMED} THEN d.state
                WHEN {REFUSAL} IS NULL THEN 'synced' ELSE 'failed' END,
           d.attempts, d.sent_at, m.entity, m.kind,
           COALESCE(json_extract(CAST(d.outcome AS TEXT), '$.stale'), 0),
           CAST(d.sent AS TEXT),
           COALESCE(CASE WHEN {CONFIRMED} THEN {REFUSAL} END, CAST(d.outcome AS TEXT))
         FROM deliveries d JOIN mutations m ON m.pos = d.mutation WHERE {filter}"
    )
}

/// SQL: `main.db` ends the delivery `d` ([`Confirmed`], parameter `?1`): it has
/// the provider's answer to its last `Sent`, or its refusal, also of one that
/// was never sent or was revived.
const CONFIRMED: &str = "EXISTS (SELECT 1 FROM json_each(?1) c
     WHERE json_extract(c.value, '$[0]') = d.mutation
       AND json_extract(c.value, '$[1]') = hex(d.placement)
       AND (d.state = 'sent' AND json_extract(c.value, '$[2]') = d.sent_at
            OR d.state IN ('pending', 'sent', 'uncertain', 'failed')
               AND json_extract(c.value, '$[3]') IS NOT NULL))";

/// SQL: the outcome `main.db` refuses the delivery `d` with, NULL without one.
const REFUSAL: &str = "(SELECT json_extract(c.value, '$[3]') FROM json_each(?1) c
     WHERE json_extract(c.value, '$[0]') = d.mutation
       AND json_extract(c.value, '$[1]') = hex(d.placement)
       AND json_extract(c.value, '$[3]') IS NOT NULL)";

/// The rows of `settled_deliveries` and `refused_deliveries` in `main.db`, for
/// [`CONFIRMED`]: a JSON list of `[mutation, hex of the placement, sent_at,
/// outcome]`, with one of the last two. Read before the outbox that is asked
/// about them: a row is removed only once the outbox has the outcome.
#[derive(Debug, Clone)]
pub struct Confirmed(String);

impl Confirmed {
    pub(crate) fn read(c: &Connection) -> Result<Confirmed> {
        let json = c
            .prepare_cached(
                "SELECT json_group_array(json_array(mutation, hex(placement), sent_at, outcome))
                 FROM (SELECT mutation, placement, sent_at, NULL AS outcome FROM settled_deliveries
                       UNION ALL
                       SELECT mutation, placement, NULL, outcome FROM refused_deliveries)",
            )?
            .query_row([], |r| r.get(0))?;
        Ok(Confirmed(json))
    }
}

/// SQL: the delivery `d` failed for a reason in [`REVIVABLE`], whose JSON
/// list is parameter `?n` ([`revivable_json`]).
fn revived(n: usize) -> String {
    format!(
        "(d.state = 'failed' AND json_extract(CAST(d.outcome AS TEXT), '$.reason')
           IN (SELECT value FROM json_each(?{n})))"
    )
}

/// [`Outbox::ended`]. A state not named here is not ended, nor is a delivery
/// without the time it ended.
fn ended(c: &Connection, before: Timestamp, limit: usize) -> Result<Vec<Pos>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT pos FROM mutations m WHERE accepted_at < ?1
           AND EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = m.pos
                         AND d.state IN ('conflict', 'failed'))
           AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = m.pos
                         AND (d.state NOT IN ('synced', 'cancelled', 'conflict', 'failed')
                              OR d.ended_at IS NULL OR d.ended_at >= ?1 OR {}))
         ORDER BY pos LIMIT ?3",
        revived(2)
    ))?;
    let rows = st.query_map(params![us(before), revivable_json()?, limit as i64], |r| {
        Ok(Pos(r.get::<_, i64>(0)? as u64))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn revivable_json() -> Result<String> {
    serde_json::to_string(REVIVABLE).map_err(corrupt)
}

/// A record that moves a delivery.
#[derive(Debug, Clone, Copy)]
enum Move {
    Sent,
    Outcome(DeliveryState),
}

/// The delivery state machine (docs/plan/phase3.md 4.2): where a durable
/// `Sent` or `Outcome` moves a delivery in state `from`.
///
/// - `Sent` from `pending`, `sent` (a resend after `Conflict` or a 'nothing
///   there' from `locate`), `uncertain` (a resend the app chose) and `failed`
///   (revived by a new login or consent: its discovery, plan 5.2).
/// - An outcome from `sent` and `uncertain`; from `pending` only `failed`
///   (refused before anything was sent: `reauth_required`, `missing_scope`,
///   a gone collection). Any other outcome of a `pending` delivery needs a
///   `Sent` before it, which the log orders first: it cannot be of this log.
/// - A `failed` delivery takes the reason of a later failure: a revival that
///   finds its placement or collection gone is final, sent or not.
/// - Nothing moves `synced`, `conflict` or `cancelled`: a record that reaches
///   one was overtaken (by a cancel in step 1 or an earlier outcome).
fn transition(from: DeliveryState, m: Move) -> Step {
    use DeliveryState::*;
    match (from, m) {
        (Pending | Sent | Uncertain | Failed, Move::Sent) => Step::To(Sent),
        (Sent | Uncertain, Move::Outcome(to)) => Step::To(to),
        (Pending | Failed, Move::Outcome(Failed)) => Step::To(Failed),
        (Pending, Move::Outcome(_)) => Step::Impossible,
        _ => Step::Overtaken,
    }
}

/// What a record does to a delivery ([`transition`]).
#[derive(Debug, PartialEq, Eq)]
enum Step {
    To(DeliveryState),
    Overtaken,
    Impossible,
}

/// Moves the delivery a `Sent` or `Outcome` names. A delivery the outbox
/// does not have, or a move no history of this log makes, is `Corrupt`.
fn move_delivery(
    tx: &Connection,
    pos: Pos,
    mutation: Pos,
    placement: PlacementId,
    m: Move,
    set: impl FnOnce(DeliveryState) -> Result<()>,
) -> Result<()> {
    let from = delivery_state(tx, pos, mutation, placement)?;
    match transition(from, m) {
        Step::To(to) => set(to),
        Step::Impossible => Err(corrupt(format!(
            "position {}: {m:?} of mutation {} to {placement} in state {from:?}",
            pos.0, mutation.0
        ))),
        Step::Overtaken => {
            tracing::warn!(
                "position {}: {m:?} of mutation {} to {placement} overtaken in state {from:?}",
                pos.0,
                mutation.0
            );
            Ok(())
        }
    }
}

fn sent(tx: &Connection, pos: Pos, b: &SentBody) -> Result<()> {
    move_delivery(tx, pos, b.mutation, b.placement, Move::Sent, |_| {
        tx.prepare_cached(
            "UPDATE deliveries SET state = 'sent', attempts = attempts + 1, sent_at = ?3, sent = ?4
             WHERE mutation = ?1 AND placement = ?2",
        )?
        .execute(params![
            pos_sql(b.mutation.0)?,
            b.placement.to_bytes(),
            us(b.at),
            b.write.as_deref().map(str::as_bytes)
        ])?;
        Ok(())
    })
}

fn outcome(tx: &Connection, pos: Pos, b: &OutcomeBody) -> Result<()> {
    match b.state {
        DeliveryState::Synced
        | DeliveryState::Conflict
        | DeliveryState::Failed
        | DeliveryState::Uncertain => {}
        s => {
            return Err(corrupt(format!("position {}: outcome state {s:?}", pos.0)));
        }
    }
    let m = Move::Outcome(b.state);
    move_delivery(tx, pos, b.mutation, b.placement, m, |to| {
        // An uncertain delivery keeps the `stale` flag until it is resolved.
        tx.prepare_cached(
            "UPDATE deliveries SET state = ?3, outcome = CASE
               WHEN ?3 = 'uncertain' AND json_extract(CAST(outcome AS TEXT), '$.stale')
                 THEN CAST(json_set(COALESCE(CAST(?4 AS TEXT), '{}'), '$.stale', json('true')) AS BLOB)
               ELSE ?4 END,
               ended_at = CASE WHEN ?3 = 'uncertain' THEN NULL ELSE ?5 END
             WHERE mutation = ?1 AND placement = ?2",
        )?
        .execute(params![
            pos_sql(b.mutation.0)?,
            b.placement.to_bytes(),
            enum_text(&to)?,
            b.outcome.as_ref().map(|o| o.get().as_bytes()),
            us(Timestamp::now())
        ])?;
        Ok(())
    })
}

/// Removes the outboxes in tenant directory `dir` that a crash left unfinished
/// (see [`Outbox::create`]); no creation may run in it.
pub(crate) fn remove_unfinished(dir: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        // With SQLite's `-wal` and `-shm` of one.
        if name.starts_with("outbox.db.") && name.contains(".new") {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

impl Outbox {
    /// Creates an empty outbox at `path`, synced, unless one is there: only
    /// for a tenant that never had one.
    pub fn create(path: &Path) -> Result<(), StoreError> {
        Outbox::create_with(path, |_| Ok(()))
    }

    /// [`Outbox::create`] with `finish` run on the file before it appears at
    /// `path`: built aside, then linked into place, so the file only ever
    /// appears complete and in WAL mode. `PRAGMA journal_mode=WAL` on a new
    /// file that another connection has open fails with `SQLITE_BUSY` at once,
    /// without the busy timeout. If another creator links first, its file is
    /// kept. The storage clears what a crash leaves aside when it starts.
    /// `Corrupt` when the `-wal` or `-shm` of a lost file is at `path`.
    pub(crate) fn create_with(
        path: &Path,
        finish: impl FnOnce(&Path) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        crate::refuse_left_behind(path)?;
        let mut name = path.file_name().unwrap_or_default().to_owned();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}.{n}.new", std::process::id()));
        let tmp = path.with_file_name(name);
        let built = (|| -> Result<()> {
            let mut c = connect_new(&tmp, "NORMAL", 1000)?;
            migrate(&mut c, OUTBOX_MIGRATIONS)?;
            checkpoint_close(c)?;
            finish(&tmp)?;
            match std::fs::hard_link(&tmp, path) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
            let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
            sync_dir(dir.unwrap_or(Path::new(".")))?;
            Ok(())
        })();
        if let Err(e) = std::fs::remove_file(&tmp)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("removing {}: {e}", tmp.display());
        }
        Ok(built?)
    }

    /// Opens and migrates the outbox at `path`. A missing file is an error,
    /// never created: its mutations would be gone unseen. A newer file is
    /// `SchemaTooNew` before any pragma or write touches it.
    ///
    /// Closing it writes and syncs nothing: the `-wal` stays beside the file,
    /// a part of it, with commits as durable as they were. At its close SQLite
    /// would checkpoint and remove it (three syncs with the next one's header),
    /// for each applied record once more tenants write than stay open. Nothing
    /// bounds that `-wal` while each commit has its own connection (SQLite
    /// starts it anew only on the one that checkpointed it), so whoever closes
    /// a writer calls [`Outbox::fold_wal`] first.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        std::fs::metadata(path).map_err(StoreError::Io)?;
        let found = crate::schema::probe_version(path)?;
        let supported = OUTBOX_MIGRATIONS.len() as u32;
        if found > supported {
            return Err(StoreError::SchemaTooNew { found, supported });
        }
        let mut c = connect(path, "NORMAL", 1000)?;
        c.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(crate::Error::from)?;
        migrate(&mut c, OUTBOX_MIGRATIONS)?;
        Ok(Outbox { c })
    }

    /// Opens the outbox at `path` like [`Outbox::open`] for reading only
    /// (`query_only`): a write through it fails.
    pub fn open_reader(path: &Path) -> Result<Self, StoreError> {
        let o = Outbox::open(path)?;
        o.c.pragma_update(None, "query_only", true)
            .map_err(crate::Error::from)?;
        Ok(o)
    }

    /// The meta of the outbox at `path` without changing the file (startup
    /// checks, plan 3.2 point 6); a missing file has none.
    pub fn read_meta(path: &Path) -> Result<OutboxMeta, StoreError> {
        let Some(c) = open_probe(path)? else {
            return Ok(OutboxMeta::default());
        };
        let (found, supported) = (main_version(&c)?, OUTBOX_MIGRATIONS.len() as u32);
        if found > supported {
            return Err(StoreError::SchemaTooNew { found, supported });
        }
        if found == 0 {
            return Ok(OutboxMeta::default());
        }
        Ok(meta_of(&c)?)
    }

    /// This outbox's meta.
    pub fn meta(&self) -> Result<OutboxMeta, StoreError> {
        Ok(meta_of(&self.c)?)
    }

    /// Applies accept-log records of `tenant`, in position order, with
    /// `meta.applied` in one transaction (plan 4.3 `apply_log`): an `Accept`
    /// inserts its mutation with its idempotency key and deliveries, a `Sent`
    /// or `Outcome` moves its delivery. Records at or below `meta.applied`
    /// are already in (replay) and are skipped. Returns how many were applied.
    pub fn apply(
        &mut self,
        tenant: TenantId,
        records: &[(Pos, &Cmd)],
    ) -> Result<usize, StoreError> {
        let tx = self
            .c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(crate::Error::from)?;
        let mut applied = meta_of(&tx)?.applied;
        let mut n = 0;
        for &(pos, cmd) in records {
            if pos.0 <= applied {
                continue;
            }
            match &cmd.kind {
                CmdKind::Accept {
                    idem_key,
                    request_hash,
                } => accept(&tx, tenant, pos, idem_key, request_hash, &cmd.body)?,
                CmdKind::Sent => sent(&tx, pos, &SentBody::decode(&cmd.body)?)?,
                CmdKind::Outcome => outcome(&tx, pos, &OutcomeBody::decode(&cmd.body)?)?,
            }
            applied = pos.0;
            n += 1;
        }
        if n > 0 {
            set(&tx, "applied", applied)?;
        }
        // The records are in `outbox.db` but not committed.
        #[cfg(feature = "crash-points")]
        crate::crash::point("outbox-apply", true);
        tx.commit().map_err(crate::Error::from)?;
        Ok(n)
    }

    /// Mutations above `after`, at most `limit` ([`TenantStore::unprojected`]).
    ///
    /// [`TenantStore::unprojected`]: musubi_model::store::TenantStore::unprojected
    pub fn unprojected(&self, after: Pos, limit: u32) -> Result<Vec<Mutation>, StoreError> {
        Ok(self.mutations(
            "WHERE pos > ?1 ORDER BY pos LIMIT ?2",
            params![pos_sql(after.0)?, limit],
        )?)
    }

    /// Mutations of `entity` with a delivery still due ([`TenantStore::outstanding`]).
    ///
    /// [`TenantStore::outstanding`]: musubi_model::store::TenantStore::outstanding
    pub fn outstanding(
        &self,
        confirmed: &Confirmed,
        entity: EntityId,
    ) -> Result<Vec<Mutation>, StoreError> {
        Ok(self.mutations(
            &format!(
                "WHERE entity = ?2 AND EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = pos
                   AND (d.state IN ('pending', 'sent', 'uncertain') OR {}) AND NOT {CONFIRMED})
                 ORDER BY pos",
                revived(3)
            ),
            params![confirmed.0, entity.to_bytes(), revivable_json()?],
        )?)
    }

    /// Every [`outstanding`](Self::outstanding) mutation with its entity, also
    /// one only `main.db` has the end of: what it needs is pruned once its
    /// outcome is here.
    pub fn unsettled(&self) -> Result<Vec<(EntityId, Pos)>, StoreError> {
        let r = (|| -> Result<Vec<(EntityId, Pos)>> {
            let mut st = self.c.prepare_cached(&format!(
                "SELECT DISTINCT m.entity, m.pos FROM deliveries d JOIN mutations m ON m.pos = d.mutation
                 WHERE d.state IN ('pending', 'sent', 'uncertain') OR {}",
                revived(1)
            ))?;
            let rows = st.query_map(params![revivable_json()?], |r| {
                Ok((
                    EntityId::from_bytes(r.get(0)?),
                    Pos(r.get::<_, i64>(1)? as u64),
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })();
        Ok(r?)
    }

    /// The mutation at `pos` ([`TenantStore::mutation`]).
    ///
    /// [`TenantStore::mutation`]: musubi_model::store::TenantStore::mutation
    pub fn mutation(&self, pos: Pos) -> Result<Option<Mutation>, StoreError> {
        let mut m = self.mutations("WHERE pos = ?1", params![pos_sql(pos.0)?])?;
        Ok(m.pop())
    }

    fn mutations(&self, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Mutation>> {
        let mut st = self.c.prepare_cached(&format!(
            "SELECT pos, entity, kind, op, collection, base_rev, patch, accepted_at, edits
             FROM mutations {filter}"
        ))?;
        let rows = st
            .query_map(p, |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, [u8; 16]>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<[u8; 16]>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(pos, entity, kind, op, collection, base_rev, patch, at, edits)| {
                    let patch = String::from_utf8(patch).map_err(corrupt)?;
                    let op = match (op.as_str(), collection) {
                        ("create", Some(c)) => MutationOp::Create {
                            collection: CollectionId::from_bytes(c),
                        },
                        ("update", None) => MutationOp::Update,
                        ("delete", None) => MutationOp::Delete,
                        (op, c) => {
                            return Err(corrupt(format!("mutation {pos}: op {op} with {c:?}")));
                        }
                    };
                    Ok(Mutation {
                        pos: Pos(pos as u64),
                        entity: EntityId::from_bytes(entity),
                        kind: parse_enum(kind)?,
                        op,
                        base_rev: base_rev.map(|r| r as u64),
                        patch: RawValue::from_string(patch).map_err(corrupt)?,
                        edits: edits
                            .map(|e| serde_json::from_str(&e))
                            .transpose()
                            .map_err(|e| corrupt(format!("mutation {pos}: edits: {e}")))?,
                        accepted_at: crate::ts(at)?,
                    })
                },
            )
            .collect()
    }

    /// Due deliveries of mutations at or below `projected`, at most `limit`
    /// ([`TenantStore::due_deliveries`]).
    ///
    /// [`TenantStore::due_deliveries`]: musubi_model::store::TenantStore::due_deliveries
    pub fn due_deliveries(
        &self,
        confirmed: &Confirmed,
        projected: Pos,
        limit: u32,
    ) -> Result<Vec<DueDelivery>, StoreError> {
        self.deliveries(
            &format!(
                "d.state IN ('pending', 'sent', 'uncertain') AND NOT {CONFIRMED}
                   AND d.mutation <= ?2 ORDER BY d.mutation, d.id LIMIT ?3"
            ),
            params![confirmed.0, pos_sql(projected.0)?, limit],
        )
    }

    /// The deliveries `confirmed` ends whose outcome is not here yet
    /// ([`TenantStore::unrecorded`]).
    ///
    /// [`TenantStore::unrecorded`]: musubi_model::store::TenantStore::unrecorded
    pub fn unrecorded(&self, confirmed: &Confirmed) -> Result<Vec<DueDelivery>, StoreError> {
        self.deliveries(
            &format!(
                "d.mutation IN (SELECT json_extract(value, '$[0]') FROM json_each(?1))
                   AND (d.state IN ('pending', 'sent', 'uncertain') OR {}) AND {CONFIRMED}
                 ORDER BY d.mutation, d.id",
                revived(2)
            ),
            params![confirmed.0, revivable_json()?],
        )
    }

    /// The rows of `confirmed` nothing needs any more, as `(mutation, hex of
    /// the placement)`: the delivery has ended here for good or is pruned. One
    /// whose `Sent` is not applied yet is still needed.
    pub(crate) fn recorded(&self, confirmed: &Confirmed) -> Result<Vec<(i64, String)>, StoreError> {
        let r = (|| -> Result<_> {
            let mut st = self.c.prepare_cached(&format!(
                "SELECT json_extract(c.value, '$[0]') AS m, json_extract(c.value, '$[1]') AS p
                 FROM json_each(?1) c
                 WHERE NOT EXISTS (SELECT 1 FROM deliveries d
                   WHERE d.mutation = m AND hex(d.placement) = p
                     AND (d.state IN ('pending', 'sent', 'uncertain') OR {}))",
                revived(2)
            ))?;
            let p = params![confirmed.0, revivable_json()?];
            let rows = st.query_map(p, |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })();
        Ok(r?)
    }

    /// The `sent` deliveries of entities of `kind`
    /// ([`TenantStore::sent_deliveries`]).
    ///
    /// [`TenantStore::sent_deliveries`]: musubi_model::store::TenantStore::sent_deliveries
    pub fn sent_deliveries(
        &self,
        confirmed: &Confirmed,
        kind: EntityKind,
    ) -> Result<Vec<DueDelivery>, StoreError> {
        self.deliveries(&sent_of_kind(), params![confirmed.0, kind.as_str()])
    }

    /// Every delivery of `mutation`, whatever its state
    /// ([`TenantStore::deliveries_of`]).
    ///
    /// [`TenantStore::deliveries_of`]: musubi_model::store::TenantStore::deliveries_of
    pub fn deliveries_of(
        &self,
        confirmed: &Confirmed,
        mutation: Pos,
    ) -> Result<Vec<DueDelivery>, StoreError> {
        self.deliveries(
            "d.mutation = ?2 ORDER BY d.id",
            params![confirmed.0, pos_sql(mutation.0)?],
        )
    }

    /// The `failed` deliveries whose outcome `reason` is one of `reasons`
    /// ([`TenantStore::revivable`]).
    ///
    /// [`TenantStore::revivable`]: musubi_model::store::TenantStore::revivable
    pub fn revivable(&self, confirmed: &Confirmed) -> Result<Vec<DueDelivery>, StoreError> {
        self.deliveries(
            &format!(
                "{} AND NOT {CONFIRMED} ORDER BY d.mutation, d.id",
                revived(2)
            ),
            params![confirmed.0, revivable_json()?],
        )
    }

    fn deliveries(
        &self,
        filter: &str,
        p: impl rusqlite::Params,
    ) -> Result<Vec<DueDelivery>, StoreError> {
        let r = (|| -> Result<Vec<DueDelivery>> {
            let mut st = self.c.prepare_cached(&deliveries_sql(filter))?;
            let rows = st
                .query_map(p, |r| {
                    Ok((
                        (
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, [u8; 16]>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ),
                        (
                            r.get::<_, String>(4)?,
                            r.get::<_, u32>(5)?,
                            r.get::<_, Option<i64>>(6)?,
                            r.get::<_, [u8; 16]>(7)?,
                            r.get::<_, String>(8)?,
                            r.get::<_, bool>(9)?,
                            r.get::<_, Option<String>>(10)?,
                            r.get::<_, Option<String>>(11)?,
                        ),
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(
                    |(
                        (id, mutation, placement, key),
                        (state, attempts, sent_at, entity, kind, stale, sent, outcome),
                    )| {
                        Ok(DueDelivery {
                            id: id as u64,
                            mutation: Pos(mutation as u64),
                            placement: PlacementId::from_bytes(placement),
                            remote_key: key.map(RemoteKey),
                            state: parse_enum(state)?,
                            attempts,
                            sent_at: crate::opt_ts(sent_at)?,
                            entity: EntityId::from_bytes(entity),
                            kind: parse_enum(kind)?,
                            stale,
                            sent,
                            outcome,
                        })
                    },
                )
                .collect()
        })();
        Ok(r?)
    }

    /// Projection step 1 ([`TenantStore::insert_deliveries`]), run by the
    /// outbox's writer. A delivery of a mutation the outbox does not have
    /// (pruned) is skipped. A delivery apply did not create is `Corrupt`: it
    /// would be written with `synchronous=NORMAL` and lost in a power loss
    /// while a `Sent` for it survives in the log, which stops the next start
    /// (risk R10). Phase 5 must make derived deliveries durable before
    /// lifting this.
    ///
    /// A step that changes a delivery (a stale mark or a cancel) commits with
    /// `synchronous=FULL`: `main.db` (also `FULL`) then never keeps the
    /// watermark or the conflict rows of these mutations without it. Lost
    /// alone, a stale mark leaves its delivery `pending` with nothing to send;
    /// the conflict rows naming its mutation still settle it `conflict`
    /// (`TenantStore::conflicted`), as after a crash between `main.db` and
    /// the stale marks that follow it (`stale-marks`).
    ///
    /// [`TenantStore::insert_deliveries`]: musubi_model::store::TenantStore::insert_deliveries
    pub fn insert_deliveries(
        &mut self,
        recomputed: &[Pos],
        d: &[DeliveryWrite],
        stale: &[Pos],
    ) -> Result<(), StoreError> {
        let r = (|| -> Result<()> {
            // The `pending` deliveries of `recomputed` that `d` no longer
            // lists; those of `stale` become `conflict` instead. Read before
            // the transaction, whose `synchronous` they decide: this
            // connection is the outbox's one writer.
            let mut cancel = Vec::new();
            {
                let mut pending = self.c.prepare_cached(
                    "SELECT placement FROM deliveries WHERE mutation = ?1 AND state = 'pending'",
                )?;
                for &m in recomputed.iter().filter(|m| !stale.contains(m)) {
                    for pl in pending.query_map([pos_sql(m.0)?], |r| r.get::<_, [u8; 16]>(0))? {
                        let pl = PlacementId::from_bytes(pl?);
                        if !d.iter().any(|w| w.mutation == m && w.placement == pl) {
                            cancel.push((m, pl));
                        }
                    }
                }
            }
            let full = !stale.is_empty() || !cancel.is_empty();
            self.with_synchronous(full, |c| {
                let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                {
                    let mut derived = tx.prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM mutations WHERE pos = ?1)
                           AND NOT EXISTS (SELECT 1 FROM deliveries WHERE mutation = ?1 AND placement = ?2)",
                    )?;
                    for w in d {
                        let m = pos_sql(w.mutation.0)?;
                        if derived.query_row(params![m, w.placement.to_bytes()], |r| r.get(0))? {
                            return Err(corrupt(format!(
                                "projection derives a delivery of mutation {} to {} that apply did not create",
                                w.mutation.0, w.placement
                            )));
                        }
                    }
                    // Nothing of these reached the provider: lost now.
                    let mut conflict = tx.prepare_cached(&format!(
                        "UPDATE deliveries AS d SET state = 'conflict', ended_at = ?3
                         WHERE d.mutation = ?1 AND (d.state = 'pending' OR {})",
                        revived(2)
                    ))?;
                    // These may have: the worker settles them once resolved.
                    let mut flag = tx.prepare_cached(
                        "UPDATE deliveries SET outcome = CAST(json_set(
                           COALESCE(CAST(outcome AS TEXT), '{}'), '$.stale', json('true')) AS BLOB)
                         WHERE mutation = ?1 AND state IN ('sent', 'uncertain')",
                    )?;
                    let revivable = revivable_json()?;
                    let now = us(Timestamp::now());
                    for &m in stale {
                        conflict.execute(params![pos_sql(m.0)?, revivable, now])?;
                        flag.execute([pos_sql(m.0)?])?;
                    }
                    let mut cancelled = tx.prepare_cached(
                        "UPDATE deliveries SET state = 'cancelled', ended_at = ?3
                         WHERE mutation = ?1 AND placement = ?2",
                    )?;
                    for (m, pl) in &cancel {
                        cancelled.execute(params![pos_sql(m.0)?, pl.to_bytes(), now])?;
                    }
                }
                // Step 1 is written but not committed.
                #[cfg(feature = "crash-points")]
                crate::crash::point("insert-deliveries", true);
                tx.commit()?;
                Ok(())
            })
        })();
        Ok(r?)
    }

    /// Runs `f` on the connection with `synchronous=FULL` when `full`, then
    /// back on `NORMAL`.
    fn with_synchronous<T>(
        &mut self,
        full: bool,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        if !full {
            return f(&mut self.c);
        }
        self.c.pragma_update(None, "synchronous", "FULL")?;
        let r = f(&mut self.c);
        // Staying on FULL after a failure here is safe: it only syncs more.
        self.c.pragma_update(None, "synchronous", "NORMAL")?;
        r
    }

    /// The durability barrier (plan 3.3): one transaction with
    /// `synchronous=FULL` raises `meta.applied` to `through` and sets
    /// `meta.durable` = `meta.applied`, syncing the WAL with every earlier
    /// `NORMAL` commit. The applier passes the last position it was fed: every
    /// record of the tenant up to there is applied. Returns `meta.durable`.
    ///
    /// SQLite writes, and so syncs, nothing for the values that are there: a
    /// process killed before its sync left them, then the WAL is synced as it is.
    ///
    /// Then [`Outbox::fold_wal`], also for the outboxes that stay open.
    pub fn durability_barrier(&mut self, through: u64) -> Result<u64, StoreError> {
        let durable = self.raise_durable(through)?;
        self.fold_wal()?;
        Ok(durable)
    }

    fn raise_durable(&mut self, through: u64) -> Result<u64, StoreError> {
        let m = self.meta()?;
        if m.applied >= through && m.durable == m.applied {
            self.sync_wal()?;
            return Ok(m.durable);
        }
        let r = self.with_synchronous(true, |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let applied = meta_of(&tx)?.applied.max(through);
            set(&tx, "applied", applied)?;
            set(&tx, "durable", applied)?;
            tx.commit()?;
            Ok(applied)
        });
        Ok(r?)
    }

    /// The size of the WAL; `Corrupt` when the file is lost.
    pub(crate) fn wal_len(&self) -> Result<u64, StoreError> {
        let path = Path::new(self.c.path().unwrap_or_default());
        crate::refuse_left_behind(path)?;
        let wal = std::fs::metadata(crate::beside(path, "-wal")).map_err(StoreError::Io)?;
        Ok(wal.len())
    }

    /// Checkpoints and truncates a WAL over [`WAL_KEPT`]. One that a reader
    /// holds stays for the next call: the applier does not wait for it. That of
    /// a lost file stays as it is, `Corrupt`.
    pub(crate) fn fold_wal(&self) -> Result<(), StoreError> {
        if self.wal_len()? <= WAL_KEPT {
            return Ok(());
        }
        let folded = (|| -> Result<()> {
            self.c.busy_timeout(Duration::ZERO)?;
            // The row says whether a reader blocked it.
            let r = self
                .c
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            self.c.busy_timeout(crate::BUSY_TIMEOUT)?;
            Ok(r?)
        })();
        Ok(folded?)
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        let path = Path::new(self.c.path().unwrap_or_default());
        let wal = crate::beside(path, "-wal");
        let f = std::fs::File::open(&wal).map_err(StoreError::Io)?;
        // Without frames everything is in the database file, synced by the checkpoint.
        if f.metadata().map_err(StoreError::Io)?.len() == 0 {
            return Ok(());
        }
        f.sync_all().map_err(StoreError::Io)?;
        sync_dir(path.parent().unwrap_or(Path::new("."))).map_err(StoreError::Io)
    }

    /// Who holds idempotency key `key` in this outbox (plan 3.3: asked after
    /// the applier's pending set).
    pub fn idem_lookup(&self, key: &str) -> Result<Option<IdemHit>, StoreError> {
        let m = self
            .c
            .prepare_cached("SELECT pos, request_hash FROM mutations WHERE idem_key = ?1")
            .and_then(|mut st| {
                st.query_row([key], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, [u8; 32]>(1)?))
                })
                .optional()
            })
            .map_err(crate::Error::from)?;
        let pos = |v: i64| {
            u64::try_from(v)
                .map(Pos)
                .map_err(|_| corrupt(format!("outbox position {v}")))
        };
        if let Some((p, request_hash)) = m {
            return Ok(Some(IdemHit::Mutation {
                pos: pos(p)?,
                request_hash,
            }));
        }
        let lost = self
            .c
            .prepare_cached("SELECT pos FROM lost_in_restore WHERE idem_key = ?1")
            .and_then(|mut st| st.query_row([key], |r| r.get::<_, i64>(0)).optional())
            .map_err(crate::Error::from)?;
        lost.map(|p| Ok(IdemHit::Lost { pos: pos(p)? })).transpose()
    }

    /// Whether a restore lost this tenant's mutation at `pos` (plan 3.5): a
    /// position in (`restored_from`, `restored_at_pos`] that `lost_in_restore`
    /// has, or any there below `meta.restored_keys_from`, where the log no
    /// longer told whose it was. An outbox marked without that key knows no
    /// keys. The caller checks first that the outbox lacks `pos`.
    pub fn lost_in_restore(&self, pos: Pos) -> Result<bool, StoreError> {
        let m = meta_of(&self.c)?;
        if pos.0 <= m.restored_from || pos.0 > m.restored_at_pos {
            return Ok(false);
        }
        let r = (|| -> Result<bool> {
            let p = pos_sql(pos.0)?;
            let known_from: Option<i64> = self
                .c
                .prepare_cached("SELECT v FROM meta WHERE k = 'restored_keys_from'")?
                .query_row([], |r| r.get(0))
                .optional()?;
            if known_from.is_none_or(|k| p < k) {
                return Ok(true);
            }
            Ok(self
                .c
                .prepare_cached("SELECT 1 FROM lost_in_restore WHERE pos = ?1")?
                .exists([p])?)
        })();
        Ok(r?)
    }

    /// Prunes settled mutations accepted before `before` with their deliveries
    /// (their keys become free, plan 3.3), and `lost_in_restore` rows written
    /// before it. A mutation is settled once every delivery it has is `synced`
    /// or `cancelled`; one with none (an update of an entity without
    /// placements) is settled from the start. One that ended in a conflict or a
    /// failure stays, its key taken, for the retention
    /// ([`Self::prune_ended`]). Returns the mutations pruned.
    pub fn prune(&mut self, before: Timestamp) -> Result<usize, StoreError> {
        const SETTLED: &str = "accepted_at < ?1
            AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = mutations.pos
                            AND d.state NOT IN ('synced', 'cancelled'))";
        let at = us(before);
        // A freed key can be accepted again at once: the prune is durable
        // before, or a power loss brings the old mutation back beside a
        // new record with its key and the next start stops.
        let r = self.with_synchronous(true, |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let settled: Vec<i64> = tx
                .prepare(&format!("SELECT pos FROM mutations WHERE {SETTLED}"))?
                .query_map([at], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for pos in &settled {
                tx.execute("DELETE FROM deliveries WHERE mutation = ?1", [pos])?;
                tx.execute("DELETE FROM mutations WHERE pos = ?1", [pos])?;
            }
            tx.execute("DELETE FROM lost_in_restore WHERE restored_at < ?1", [at])?;
            tx.commit()?;
            Ok(settled.len())
        });
        Ok(r?)
    }

    /// At most `limit` mutations whose deliveries all ended before `before`, at
    /// least one in a conflict or a failure no new sign-in revives.
    pub fn ended(&self, before: Timestamp, limit: usize) -> Result<Vec<Pos>, StoreError> {
        Ok(ended(&self.c, before, limit)?)
    }

    /// Removes the mutations [`Self::ended`] finds with their deliveries: the
    /// user could see how they ended for the retention.
    pub fn prune_ended(&mut self, before: Timestamp, limit: usize) -> Result<usize, StoreError> {
        // Durable before the keys are free, as in `prune`.
        let r = self.with_synchronous(true, |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found = ended(&tx, before, limit)?;
            for pos in &found {
                let pos = pos_sql(pos.0)?;
                tx.execute("DELETE FROM deliveries WHERE mutation = ?1", [pos])?;
                tx.execute("DELETE FROM mutations WHERE pos = ?1", [pos])?;
            }
            tx.commit()?;
            Ok(found.len())
        });
        Ok(r?)
    }

    /// Runs `step`, as the outbox's writer.
    pub fn step(&mut self, step: OutboxStep) -> Result<(), StoreError> {
        match step {
            OutboxStep::Deliveries {
                recomputed,
                deliveries,
                stale,
            } => self.insert_deliveries(&recomputed, &deliveries, &stale),
            OutboxStep::PruneEnded { before, limit } => self.prune_ended(before, limit).map(drop),
        }
    }

    /// Writes the restore marker into the existing outbox at `path` (plan 3.5):
    /// `restored_from` = its `applied`, `restored_at_pos` = `applied` =
    /// `durable` = `r`, the keys the restore lost and `restored_keys_from` =
    /// `known_from`, the first position `lost` covers. The file is
    /// checkpointed and synced. Returns the meta before the marker.
    pub fn mark_restored(
        path: &Path,
        r: Pos,
        lost: &[(String, Pos)],
        known_from: Pos,
        at: Timestamp,
    ) -> Result<OutboxMeta, StoreError> {
        let mut o = Outbox::open(path)?;
        let before = (|| -> Result<OutboxMeta> {
            o.c.pragma_update(None, "synchronous", "FULL")?;
            let tx =
                o.c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let before = meta_of(&tx)?;
            set(&tx, "restored_from", before.applied)?;
            for k in ["restored_at_pos", "applied", "durable"] {
                set(&tx, k, r.0)?;
            }
            set(&tx, "restored_keys_from", known_from.0)?;
            for (key, pos) in lost {
                tx.execute(
                    "INSERT INTO lost_in_restore VALUES (?1, ?2, ?3)
                     ON CONFLICT(idem_key) DO UPDATE SET pos = max(pos, ?2)",
                    params![key, pos_sql(pos.0)?, us(at)],
                )?;
            }
            tx.commit()?;
            checkpoint_close(o.c)?;
            Ok(before)
        })()?;
        std::fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(StoreError::Io)?;
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It reads the `sent` rows only, however many are pending.
    #[test]
    fn sent_deliveries_are_looked_up_by_state() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&OUTBOX_MIGRATIONS.concat()).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {}", deliveries_sql(&sent_of_kind()));
        let plan: Vec<String> = c
            .prepare(&sql)
            .unwrap()
            .query_map(params!["[]", "task"], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan[0].contains("SEARCH d USING INDEX deliveries_due (state=?"),
            "{plan:?}"
        );
        // The list of confirmed deliveries is the one thing read whole.
        let scans = |l: &&String| l.contains("SCAN") && !l.contains("SCAN c VIRTUAL TABLE");
        assert_eq!(plan.iter().find(scans), None, "{plan:?}");
    }
}
