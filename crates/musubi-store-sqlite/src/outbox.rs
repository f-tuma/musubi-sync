//! A tenant's `outbox.db` (docs/plan/phase3.md 4.2): `OUTBOX_V1`, the Accept
//! applier, the durability barrier, the idempotency lookup, pruning and the
//! restore marker. WAL with `synchronous=NORMAL`; its one writer is the accept
//! log's applier (K3 adds `Sent`, `Outcome` and deliveries).

use std::path::Path;

use jiff::Timestamp;
use musubi_model::error::StoreError;
use musubi_model::store::{Cmd, CmdKind, Pos};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use crate::schema::{OUTBOX_MIGRATIONS, main_version, migrate, open_probe};
use crate::{Result, connect, corrupt, us};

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

/// An open `outbox.db`.
pub struct Outbox {
    c: Connection,
}

fn pos_sql(p: u64) -> Result<i64> {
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

impl Outbox {
    /// Opens (creating if missing) and migrates the outbox at `path`. A newer
    /// file is `SchemaTooNew` before any pragma or write touches it.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let found = crate::schema::probe_version(path)?;
        let supported = OUTBOX_MIGRATIONS.len() as u32;
        if found > supported {
            return Err(StoreError::SchemaTooNew { found, supported });
        }
        let mut c = connect(path, "NORMAL", 1000)?;
        migrate(&mut c, OUTBOX_MIGRATIONS)?;
        Ok(Outbox { c })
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

    /// Applies an accept-log record of this tenant: the mutation with its
    /// idempotency key and `meta.applied`, in one transaction. A record at or
    /// below `meta.applied` is already in (replay) and returns false.
    // shortcut: entity, kind and op stay empty and patch holds the opaque body until K3 encodes the mutation (entity, kind, op, base_rev, canonical patch: `musubi_model::store::Mutation`) in the Accept body.
    pub fn apply_accept(
        &mut self,
        pos: Pos,
        cmd: &Cmd,
        accepted_at: Timestamp,
    ) -> Result<bool, StoreError> {
        let CmdKind::Accept {
            idem_key,
            request_hash,
        } = &cmd.kind
        else {
            return Err(StoreError::Corrupt(format!(
                "position {}: only Accept records are applied before K3",
                pos.0
            )));
        };
        let tx = self
            .c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(crate::Error::from)?;
        if pos.0 <= meta_of(&tx)?.applied {
            return Ok(false);
        }
        let n = tx.execute(
            "INSERT INTO mutations(pos, entity, kind, op, patch, idem_key, request_hash, accepted_at)
             VALUES (?1, x'', '', '', ?2, ?3, ?4, ?5)",
            params![
                pos_sql(pos.0)?,
                cmd.body,
                idem_key,
                &request_hash[..],
                us(accepted_at)
            ],
        );
        match n {
            Ok(_) => {}
            // The accept path checked the key: a taken key here is a broken invariant, not a retry.
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                return Err(StoreError::Corrupt(format!(
                    "position {}: idempotency key {idem_key:?} already taken",
                    pos.0
                )));
            }
            Err(e) => return Err(crate::Error::from(e).into()),
        }
        set(&tx, "applied", pos.0)?;
        tx.commit().map_err(crate::Error::from)?;
        Ok(true)
    }

    /// The durability barrier (plan 3.3): one transaction with
    /// `synchronous=FULL` raises `meta.applied` to `through` and sets
    /// `meta.durable` = `meta.applied`, syncing the WAL with every earlier
    /// `NORMAL` commit. The applier passes the last position it was fed: every
    /// record of the tenant up to there is applied. Returns `meta.durable`.
    pub fn durability_barrier(&mut self, through: u64) -> Result<u64, StoreError> {
        self.c
            .pragma_update(None, "synchronous", "FULL")
            .map_err(crate::Error::from)?;
        let r = (|| -> Result<u64> {
            let tx = self
                .c
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let applied = meta_of(&tx)?.applied.max(through);
            set(&tx, "applied", applied)?;
            set(&tx, "durable", applied)?;
            tx.commit()?;
            Ok(applied)
        })();
        // Staying on FULL after a failure here is safe: it only syncs more.
        self.c
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(crate::Error::from)?;
        Ok(r?)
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

    /// Prunes settled mutations accepted before `before` with their deliveries
    /// (their keys become free, plan 3.3), and `lost_in_restore` rows written
    /// before it. A mutation is settled once it has deliveries and all are
    /// `synced` or `cancelled`. Returns the mutations pruned.
    // shortcut: `failed` counts as unsettled (key stays taken) until K3 tells a retryable failure from a final one.
    pub fn prune(&mut self, before: Timestamp) -> Result<usize, StoreError> {
        const SETTLED: &str = "accepted_at < ?1
            AND EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = mutations.pos)
            AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.mutation = mutations.pos
                            AND d.state NOT IN ('synced', 'cancelled'))";
        let at = us(before);
        let r = (|| -> Result<usize> {
            let tx = self
                .c
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
        })();
        Ok(r?)
    }

    /// Writes the restore marker into the outbox at `path` (plan 3.5), creating
    /// an empty `OUTBOX_V1` for a phase-2 backup: `restored_from` = its
    /// `applied`, `restored_at_pos` = `applied` = `durable` = `r`, and the keys
    /// the restore lost. The file is checkpointed and synced. Returns the meta
    /// before the marker.
    pub fn mark_restored(
        path: &Path,
        r: Pos,
        lost: &[(String, Pos)],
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
            for (key, pos) in lost {
                tx.execute(
                    "INSERT INTO lost_in_restore VALUES (?1, ?2, ?3)
                     ON CONFLICT(idem_key) DO UPDATE SET pos = max(pos, ?2)",
                    params![key, pos_sql(pos.0)?, us(at)],
                )?;
            }
            tx.commit()?;
            o.c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            Ok(before)
        })()?;
        drop(o);
        std::fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(StoreError::Io)?;
        Ok(before)
    }
}
