//! [`ControlStore`] over `control.db` (`synchronous=FULL`: a returned write is durable;
//! `lease_due` alone commits with `NORMAL`, see there).
//!
//! Job scoping:
//! - `jobs.account` is derived from the kind on enqueue (see [`crate::schema::CONTROL`]);
//!   `delete_account` deletes the jobs with that account, `ExtendIndex` and
//!   `Maintain` belong to the tenant and stay until `delete_tenant`.
//! - Dedup keys are scoped to the tenant: `(tenant, dedup)` among unleased jobs.
//!
//! Channel tokens are stored in plain text. They are not credentials: a forged
//! notification can only trigger a sync of the channel's collection, which reads
//! the provider with the account's own tokens. `PushSource::verify` needs the
//! plain value on every notification, without a vault round trip.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use jiff::Timestamp;
use musubi_model::capability::ProviderId;
use musubi_model::control::{
    AccountRecord, AccountState, ApiKeyHash, ApiKeyRecord, ControlStore, Job, JobId, JobKind,
    JobSpec, JobWaker, Lane, LeaseId, OAuthPending, OAuthStateHash, SealedTokens, TenantRecord,
    TenantReference,
};
use musubi_model::control::{ChannelRecord, ChannelState};
use musubi_model::error::StoreError;
use musubi_model::id::{AccountId, CollectionId, TenantId};
use musubi_model::kind::EntityKind;
use musubi_model::provider::{ChannelId, Endpoint, Subscription};
use musubi_model::remote::CollectionRef;
use musubi_model::store::CollectionError;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use secrecy::{ExposeSecret, SecretString};

use crate::wakers::Wakers;
use crate::{Result, connect, connect_new, enum_text, opt_ts, parse_enum, ts, us};

/// The instance's control plane (`control.db`).
pub struct SqliteControl {
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
    wakers: Arc<Wakers>,
}

fn lock(m: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A unique or primary key violation becomes `AlreadyExists`.
fn unique(e: rusqlite::Error) -> crate::Error {
    match e.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation) => StoreError::AlreadyExists.into(),
        _ => e.into(),
    }
}

fn found(n: usize) -> Result<()> {
    if n == 0 {
        Err(StoreError::NotFound.into())
    } else {
        Ok(())
    }
}

fn after(now: Timestamp, d: Duration) -> Result<Timestamp> {
    let d = jiff::SignedDuration::try_from(d).map_err(crate::corrupt)?;
    now.checked_add(d).map_err(crate::corrupt)
}

/// Tenants without a tombstone in the `control.db` open as `c`.
pub(crate) fn live_tenants(c: &Connection) -> Result<Vec<TenantId>> {
    let mut st = c.prepare_cached("SELECT id FROM tenants WHERE deleted_at IS NULL")?;
    let ids = st.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
    Ok(ids
        .map(|id| id.map(TenantId::from_bytes))
        .collect::<rusqlite::Result<_>>()?)
}

impl SqliteControl {
    /// Opens (creating if missing) and, if older, migrates the control database
    /// at `path`. A newer file is `SchemaTooNew` before any pragma or write
    /// touches it; a missing one whose `-wal` or `-shm` is there is `Corrupt`.
    pub fn open(path: &std::path::Path) -> Result<Self, StoreError> {
        let found = crate::schema::probe_version(path)?;
        let supported = crate::schema::CONTROL_MIGRATIONS.len() as u32;
        if found > supported {
            return Err(StoreError::SchemaTooNew { found, supported });
        }
        let mut writer = connect_new(path, "FULL", 1000)?;
        // A removed account's sealed credentials are overwritten, not left
        // in free pages of the file.
        writer
            .pragma_update(None, "secure_delete", "ON")
            .map_err(crate::Error::from)?;
        crate::schema::migrate_control(&mut writer)?;
        let reader = connect(path, "FULL", 1000)?;
        Ok(Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            wakers: Wakers::of(path).map_err(crate::Error::from)?,
        })
    }

    /// Releases every job lease; returns how many were held. For a node
    /// starting on its own data directory: leases left by a killed run would
    /// otherwise hold their jobs for the rest of `lease_for`. Jobs that share a
    /// dedup key merge into the oldest, keeping the earliest `due`.
    pub fn release_leases(&self) -> Result<usize, StoreError> {
        let released = self.write(|c| {
            c.execute(
                "UPDATE jobs SET due = (SELECT min(due) FROM jobs k
                   WHERE k.tenant = jobs.tenant AND k.dedup = jobs.dedup)
                 WHERE dedup IS NOT NULL",
                [],
            )?;
            c.execute(
                "DELETE FROM jobs WHERE dedup IS NOT NULL AND EXISTS (SELECT 1 FROM jobs k
                   WHERE k.tenant = jobs.tenant AND k.dedup = jobs.dedup AND k.id < jobs.id)",
                [],
            )?;
            Ok(c.execute(
                "UPDATE jobs SET lease = NULL, lease_until = NULL WHERE lease IS NOT NULL",
                [],
            )?)
        })?;
        self.wakers.wake(Lane::Sync);
        self.wakers.wake(Lane::Background);
        Ok(released)
    }

    /// Makes every job of `t` due at `now` at the latest, with no failed
    /// attempts: the retry backoff from before says nothing about the next run.
    pub(crate) fn run_now(&self, t: TenantId, now: Timestamp) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute(
                "UPDATE jobs SET due = min(due, ?2), attempts = 0 WHERE tenant = ?1",
                params![t.to_bytes(), us(now)],
            )?;
            Ok(())
        })?;
        self.wakers.wake(Lane::Sync);
        self.wakers.wake(Lane::Background);
        Ok(())
    }

    /// Tenants deleted by `delete_tenant` whose tombstone is still there (plan 3.4).
    pub fn tombstones(&self) -> Result<Vec<TenantId>, StoreError> {
        self.read(|c| {
            let mut st = c.prepare_cached("SELECT id FROM tenants WHERE deleted_at IS NOT NULL")?;
            let ids = st.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
            Ok(ids
                .map(|id| id.map(TenantId::from_bytes))
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Live tenants (without a tombstone).
    pub fn tenants(&self) -> Result<Vec<TenantId>, StoreError> {
        self.read(|c| live_tenants(c))
    }

    /// Whether `t` exists without a tombstone.
    pub fn is_live(&self, t: TenantId) -> Result<bool, StoreError> {
        self.read(|c| {
            let mut st =
                c.prepare_cached("SELECT 1 FROM tenants WHERE id = ?1 AND deleted_at IS NULL")?;
            Ok(st.exists([t.to_bytes()])?)
        })
    }

    /// Removes the tombstone of `t`, once no accept-log segment holds its
    /// records. `NotFound` unless `t` is tombstoned.
    pub fn drop_tombstone(&self, t: TenantId) -> Result<(), StoreError> {
        self.write(|c| {
            found(c.execute(
                "DELETE FROM tenants WHERE id = ?1 AND deleted_at IS NOT NULL",
                [t.to_bytes()],
            )?)
        })
    }

    /// `meta.accept_log_id` (`None` before the log exists) and
    /// `meta.restored_at_pos` (0 if this node was never restored), plan 3.1 and 3.5.
    pub fn accept_log(&self) -> Result<(Option<u64>, u64), StoreError> {
        self.read(|c| {
            let get = |k: &str| -> Result<Option<i64>> {
                Ok(c.prepare_cached("SELECT v FROM meta WHERE k = ?1")?
                    .query_row([k], |r| r.get(0))
                    .optional()?)
            };
            // The id is a random u64 stored bit for bit in SQLite's i64.
            let id = get("accept_log_id")?.map(|v| v as u64);
            Ok((id, get("restored_at_pos")?.map_or(0, |v| v as u64)))
        })
    }

    /// Sets `meta.accept_log_id`.
    pub fn set_accept_log_id(&self, id: u64) -> Result<(), StoreError> {
        self.set_meta("accept_log_id", id as i64)
    }

    /// Writes the restore marker (plan 3.5): `meta.restored_at_pos` and the id
    /// of the log the node goes on with.
    pub fn set_restore_marker(&self, restored_at_pos: u64, log_id: u64) -> Result<(), StoreError> {
        let r = i64::try_from(restored_at_pos).map_err(|_| crate::corrupt("position over i64"))?;
        self.write(|c| {
            for (k, v) in [("restored_at_pos", r), ("accept_log_id", log_id as i64)] {
                c.execute(
                    "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = ?2",
                    params![k, v],
                )?;
            }
            Ok(())
        })
    }

    /// Stores a sign-in in one transaction: the account, its `tokens`, its
    /// `endpoint` (`None` keeps the stored one) and `discovery`, the job that
    /// starts or resumes the account's reads. The account's error
    /// goes. `false`, with nothing written, while the stored account is
    /// `Removing` (its removal would delete what the sign-in stored), when
    /// `a` was read as `Removing`, and when `a` was read as an existing
    /// account (any state but `Connecting`) whose row is gone.
    #[must_use = "false means the account is being removed and nothing was stored"]
    pub fn sign_in(
        &self,
        a: &AccountRecord,
        tokens: &SealedTokens,
        endpoint: Option<&Endpoint>,
        discovery: &JobSpec,
    ) -> Result<bool, StoreError> {
        let endpoint = endpoint
            .map(serde_json::to_string)
            .transpose()
            .map_err(crate::Error::from)?;
        let removing = enum_text(&AccountState::Removing)?;
        let lane = self.write(|c| {
            let state: Option<String> = c
                .query_row(
                    "SELECT state FROM accounts WHERE id = ?1",
                    [a.id.to_bytes()],
                    |r| r.get(0),
                )
                .optional()?;
            // Read while being removed, or read before a removal that has
            // deleted it since: storing it would bring the old account back.
            let gone = state.is_none() && a.state != AccountState::Connecting;
            if state.as_deref() == Some(removing.as_str())
                || a.state == AccountState::Removing
                || gone
            {
                return Ok(None);
            }
            upsert_account(c, a)?;
            found(c.execute(
                "UPDATE accounts SET tokens = ?2, endpoint = coalesce(?3, endpoint),
                   err_message = NULL, err_at = NULL, err_permanent = NULL
                 WHERE id = ?1",
                params![a.id.to_bytes(), tokens.0, endpoint],
            )?)?;
            Ok(Some(enqueue(c, discovery)?.1))
        })?;
        let Some(lane) = lane else { return Ok(false) };
        #[cfg(feature = "crash-points")]
        crate::crash::point("sign-in-committed", true);
        self.wakers.wake(lane);
        Ok(true)
    }

    fn set_meta(&self, k: &str, v: i64) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute(
                "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = ?2",
                params![k, v],
            )?;
            Ok(())
        })
    }

    fn read<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T, StoreError> {
        let mut c = lock(&self.reader);
        let tx = c.transaction().map_err(crate::Error::from)?;
        Ok(f(&tx)?)
    }

    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T, StoreError> {
        commit(&mut lock(&self.writer), f)
    }

    /// [`Self::write`] committed with `synchronous=NORMAL`: it survives a crash
    /// of the process, not a power loss, until the next `FULL` commit syncs the
    /// WAL. The connection is back on `FULL` on every path out.
    fn write_normal<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T, StoreError> {
        let mut c = Normal::new(lock(&self.writer))?;
        commit(&mut c, f)
    }
}

fn commit<T>(
    c: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T, StoreError> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(crate::Error::from)?;
    let r = f(&tx)?;
    tx.commit().map_err(crate::Error::from)?;
    Ok(r)
}

/// The writer connection on `synchronous=NORMAL` until dropped, then `FULL`
/// again (also after an error or a panic: the transaction is dropped first).
struct Normal<'a>(MutexGuard<'a, Connection>);

impl<'a> Normal<'a> {
    fn new(c: MutexGuard<'a, Connection>) -> Result<Self, StoreError> {
        c.pragma_update(None, "synchronous", "NORMAL")
            .map_err(crate::Error::from)?;
        Ok(Self(c))
    }
}

impl std::ops::Deref for Normal<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl std::ops::DerefMut for Normal<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

impl Drop for Normal<'_> {
    fn drop(&mut self) {
        // Setting the flag does no I/O. Should it fail anyway, no later write
        // may commit with less than FULL; a panic would leave the connection
        // to the next caller (the mutex ignores poisoning), so stop instead.
        if let Err(e) = self.0.pragma_update(None, "synchronous", "FULL") {
            tracing::error!(error = %e, "restoring synchronous=FULL on control.db failed");
            std::process::abort();
        }
    }
}

fn account(r: &Row<'_>) -> rusqlite::Result<Result<AccountRecord>> {
    let (id, tenant, provider, subject, state): ([u8; 16], [u8; 16], String, String, String) =
        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
    Ok(parse_enum(state).map(|state| AccountRecord {
        id: AccountId::from_bytes(id),
        tenant: TenantId::from_bytes(tenant),
        provider: ProviderId(provider),
        subject,
        state,
    }))
}

const ACCOUNT: &str = "SELECT id, tenant, provider, subject, state FROM accounts";

fn api_key(r: &Row<'_>) -> rusqlite::Result<Result<ApiKeyRecord>> {
    let (hash, tenant): ([u8; 32], [u8; 16]) = (r.get(0)?, r.get(1)?);
    let (scope, created): (String, i64) = (r.get(2)?, r.get(3)?);
    let (revoked, used): (Option<i64>, Option<i64>) = (r.get(4)?, r.get(5)?);
    Ok((|| {
        Ok(ApiKeyRecord {
            hash: ApiKeyHash(hash),
            tenant: TenantId::from_bytes(tenant),
            scope: parse_enum(scope)?,
            created: ts(created)?,
            revoked: opt_ts(revoked)?,
            used: opt_ts(used)?,
        })
    })())
}

const CHANNEL: &str =
    "SELECT id, tenant, account, collection, remote, resource, token, expiration FROM channels";

fn channel(r: &Row<'_>) -> rusqlite::Result<Result<ChannelRecord>> {
    let (id, tenant, account, collection): (String, [u8; 16], [u8; 16], [u8; 16]) =
        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
    type Open = (Option<String>, Option<String>, Option<String>, Option<i64>);
    let (remote, resource, token, expiration): Open = (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?);
    let id = ChannelId(id);
    Ok((|| {
        let state = match (remote, resource, token, expiration) {
            (None, None, None, None) => ChannelState::Pending(id),
            (Some(remote), Some(resource), Some(token), Some(expiration)) => {
                ChannelState::Open(Subscription::new(
                    id,
                    CollectionRef(remote),
                    resource,
                    SecretString::from(token),
                    ts(expiration)?,
                ))
            }
            _ => return Err(crate::corrupt(format!("channel {}: partly pending", id.0))),
        };
        Ok(ChannelRecord {
            tenant: TenantId::from_bytes(tenant),
            account: AccountId::from_bytes(account),
            collection: CollectionId::from_bytes(collection),
            state,
        })
    })())
}

/// A nullable text column of an account; `NotFound` if the account is absent.
fn account_column(c: &Connection, column: &str, id: AccountId) -> Result<Option<String>> {
    c.prepare_cached(&format!("SELECT {column} FROM accounts WHERE id = ?1"))?
        .query_row([id.to_bytes()], |r| r.get(0))
        .optional()?
        .ok_or_else(|| StoreError::NotFound.into())
}

fn collect<T>(
    c: &Connection,
    sql: &str,
    p: impl rusqlite::Params,
    f: fn(&Row<'_>) -> rusqlite::Result<Result<T>>,
) -> Result<Vec<T>> {
    let mut st = c.prepare_cached(sql)?;
    let rows = st.query_map(p, f)?;
    rows.map(|r| r?).collect()
}

/// The account a job belongs to, or `None` for tenant-level jobs. Renewing a
/// channel that is not stored is `NotFound`: the job would have no account and
/// outlive `delete_account`.
fn job_account(c: &Connection, kind: &JobKind) -> Result<Option<[u8; 16]>> {
    Ok(match kind {
        JobKind::Discover { account } | JobKind::Sync { account, .. } => Some(account.to_bytes()),
        JobKind::RenewChannel { channel } => Some(
            c.prepare_cached("SELECT account FROM channels WHERE id = ?1")?
                .query_row([&channel.0], |r| r.get(0))
                .optional()?
                .ok_or(StoreError::NotFound)?,
        ),
        JobKind::ExtendIndex | JobKind::Maintain => None,
    })
}

/// Inserts or updates the account `a`.
fn upsert_account(c: &Connection, a: &AccountRecord) -> Result<()> {
    // An account never moves to another tenant: the same id there is `AlreadyExists`.
    let n = c
        .execute(
            "INSERT INTO accounts(id, tenant, provider, subject, state) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET provider = ?3, subject = ?4, state = ?5
             WHERE tenant = ?2",
            params![
                a.id.to_bytes(),
                a.tenant.to_bytes(),
                a.provider.0,
                a.subject,
                enum_text(&a.state)?
            ],
        )
        .map_err(unique)?;
    if n == 0 {
        return Err(StoreError::AlreadyExists.into());
    }
    Ok(())
}

/// Queues `job`, or moves the queued one with its dedup key forward; returns
/// the job with its lane, to wake after the commit.
fn enqueue(c: &Connection, job: &JobSpec) -> Result<(JobId, Lane)> {
    let tenant = job.tenant.to_bytes();
    if let Some(key) = &job.dedup {
        // An unleased job, else one whose lease expired (its holder gets
        // `LeaseLost`). `enqueue` has no `now`, so expiry is by the wall clock.
        let existing: Option<(i64, String, i64, bool)> = c
            .prepare_cached(
                "SELECT id, lane, due, lease IS NOT NULL FROM jobs
                 WHERE tenant = ?1 AND dedup = ?2 AND (lease IS NULL OR lease_until <= ?3)
                 ORDER BY lease IS NOT NULL, id LIMIT 1",
            )?
            .query_row(params![tenant, key, us(Timestamp::now())], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        if let Some((id, lane, due, leased)) = existing {
            // A job already queued no later stays as it is. Its row is
            // from a synced commit (only leases commit with NORMAL), and
            // a transaction that wrote nothing does no I/O.
            if leased || due > us(job.due) {
                c.prepare_cached(
                    "UPDATE jobs SET due = min(due, ?2), lease = NULL, lease_until = NULL
                     WHERE id = ?1",
                )?
                .execute(params![id, us(job.due)])?;
            }
            // The job keeps its lane, which may be another than asked for.
            return Ok((JobId(id as u64), parse_enum(lane)?));
        }
    }
    c.execute(
        "INSERT INTO jobs(tenant, account, lane, kind, priority, due, dedup)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            tenant,
            job_account(c, &job.kind)?,
            enum_text(&job.lane)?,
            serde_json::to_string(&job.kind)?,
            job.priority,
            us(job.due),
            job.dedup
        ],
    )?;
    Ok((JobId(c.last_insert_rowid() as u64), job.lane))
}

fn insert_api_key(c: &Connection, k: &ApiKeyRecord) -> Result<()> {
    c.execute(
        "INSERT INTO api_keys(hash, tenant, scope, created, revoked, used)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            k.hash.0,
            k.tenant.to_bytes(),
            enum_text(&k.scope)?,
            us(k.created),
            k.revoked.map(us),
            k.used.map(us)
        ],
    )
    .map_err(unique)?;
    Ok(())
}

fn live_api_key(c: &Connection, hash: &ApiKeyHash) -> Result<Option<ApiKeyRecord>> {
    Ok(collect(
        c,
        "SELECT hash, tenant, scope, created, revoked, used FROM api_keys
         WHERE hash = ?1 AND revoked IS NULL",
        [hash.0],
        api_key,
    )?
    .pop())
}

impl ControlStore for SqliteControl {
    fn insert_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute("INSERT INTO tenants(id) VALUES (?1)", [t.to_bytes()])
                .map_err(unique)?;
            Ok(())
        })
    }

    fn insert_referenced_tenant(
        &self,
        t: TenantId,
        reference: &TenantReference,
    ) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute(
                "INSERT INTO tenants(id, reference) VALUES (?1, ?2)",
                params![t.to_bytes(), reference.as_str()],
            )
            .map_err(unique)?;
            Ok(())
        })
    }

    fn tenant_by_reference(
        &self,
        reference: &TenantReference,
    ) -> Result<Option<TenantId>, StoreError> {
        self.read(|c| {
            let mut st = c.prepare_cached("SELECT id FROM tenants WHERE reference = ?1")?;
            let id: Option<[u8; 16]> = st
                .query_row([reference.as_str()], |r| r.get(0))
                .optional()?;
            Ok(id.map(TenantId::from_bytes))
        })
    }

    fn tenant_records(
        &self,
        after: Option<TenantId>,
        limit: u32,
    ) -> Result<Vec<TenantRecord>, StoreError> {
        self.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT id, reference FROM tenants
                 WHERE deleted_at IS NULL AND (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2",
            )?;
            let rows = st.query_map(params![after.map(|t| t.to_bytes()), limit], |r| {
                Ok((r.get::<_, [u8; 16]>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            rows.map(|row| {
                let (id, reference) = row?;
                let reference = reference
                    .map(|r| {
                        TenantReference::new(r)
                            .ok_or_else(|| crate::corrupt("a tenant's reference"))
                    })
                    .transpose()?;
                Ok(TenantRecord {
                    id: TenantId::from_bytes(id),
                    reference,
                })
            })
            .collect()
        })
    }

    fn delete_tenant(&self, t: TenantId) -> Result<(), StoreError> {
        self.write(|c| {
            let id = t.to_bytes();
            // A tombstone, not a delete: the accept log may still hold the tenant's records (plan 3.4).
            found(c.execute(
                "UPDATE tenants SET deleted_at = ?2, reference = NULL WHERE id = ?1 AND deleted_at IS NULL",
                params![id, us(jiff::Timestamp::now())],
            )?)?;
            for table in ["api_keys", "accounts", "oauth_states", "jobs", "channels"] {
                c.execute(&format!("DELETE FROM {table} WHERE tenant = ?1"), [id])?;
            }
            Ok(())
        })
    }

    fn insert_api_key(&self, k: &ApiKeyRecord) -> Result<(), StoreError> {
        self.write(|c| insert_api_key(c, k))
    }

    fn replace_unused_api_keys(&self, k: &ApiKeyRecord) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute(
                "UPDATE api_keys SET revoked = ?2
                 WHERE tenant = ?1 AND used IS NULL AND revoked IS NULL",
                params![k.tenant.to_bytes(), us(k.created)],
            )?;
            insert_api_key(c, k)
        })
    }

    fn use_api_key(
        &self,
        hash: &ApiKeyHash,
        at: Timestamp,
    ) -> Result<Option<ApiKeyRecord>, StoreError> {
        match self.find_api_key(hash)? {
            Some(k) if k.used.is_none() => self.write(|c| {
                c.execute(
                    "UPDATE api_keys SET used = ?2 WHERE hash = ?1 AND used IS NULL AND revoked IS NULL",
                    params![hash.0, us(at)],
                )?;
                // Read again: it may have been revoked meanwhile.
                live_api_key(c, hash)
            }),
            k => Ok(k),
        }
    }

    fn find_api_key(&self, hash: &ApiKeyHash) -> Result<Option<ApiKeyRecord>, StoreError> {
        self.read(|c| live_api_key(c, hash))
    }

    fn revoke_api_key(&self, hash: &ApiKeyHash, at: Timestamp) -> Result<(), StoreError> {
        self.write(|c| {
            found(c.execute(
                "UPDATE api_keys SET revoked = coalesce(revoked, ?2) WHERE hash = ?1",
                params![hash.0, us(at)],
            )?)
        })
    }

    fn upsert_account(&self, a: &AccountRecord) -> Result<(), StoreError> {
        self.write(|c| upsert_account(c, a))
    }

    fn account(&self, id: AccountId) -> Result<Option<AccountRecord>, StoreError> {
        self.read(|c| {
            Ok(collect(
                c,
                &format!("{ACCOUNT} WHERE id = ?1"),
                [id.to_bytes()],
                account,
            )?
            .pop())
        })
    }

    fn account_by_subject(
        &self,
        tenant: TenantId,
        provider: &ProviderId,
        subject: &str,
    ) -> Result<Option<AccountRecord>, StoreError> {
        self.read(|c| {
            Ok(collect(
                c,
                &format!("{ACCOUNT} WHERE tenant = ?1 AND provider = ?2 AND subject = ?3"),
                params![tenant.to_bytes(), provider.0, subject],
                account,
            )?
            .pop())
        })
    }

    fn accounts_by_subject(
        &self,
        provider: &ProviderId,
        subject: &str,
    ) -> Result<Vec<AccountRecord>, StoreError> {
        self.read(|c| {
            collect(
                c,
                &format!("{ACCOUNT} WHERE provider = ?1 AND subject = ?2"),
                params![provider.0, subject],
                account,
            )
        })
    }

    fn accounts(&self, tenant: TenantId) -> Result<Vec<AccountRecord>, StoreError> {
        self.read(|c| {
            collect(
                c,
                &format!("{ACCOUNT} WHERE tenant = ?1 ORDER BY id"),
                [tenant.to_bytes()],
                account,
            )
        })
    }

    fn delete_account(&self, id: AccountId) -> Result<(), StoreError> {
        #[cfg(feature = "crash-points")]
        crate::crash::point("account-delete", true);
        // First the secrets: the row stays, still `Removing`, so a removal
        // stopped before the checkpoint below is resumed by its job or the
        // next start and checkpoints then; nothing reports it gone before.
        let cleared = self.write(|c| {
            let id = id.to_bytes();
            let n = c.execute("UPDATE accounts SET tokens = NULL WHERE id = ?1", [id])?;
            c.execute("DELETE FROM channels WHERE account = ?1", [id])?;
            c.execute("DELETE FROM oauth_states WHERE account = ?1", [id])?;
            Ok(n)
        })?;
        found(cleared).map_err(StoreError::from)?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("account-tokens-cleared", true);
        // The WAL still holds pages with the sealed tokens: they go into the
        // file, where `secure_delete` has zeroed them, and the WAL is emptied.
        let busy: i64 = lock(&self.writer)
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .map_err(crate::Error::from)?;
        if busy != 0 {
            return Err(StoreError::Busy);
        }
        self.write(|c| {
            let id = id.to_bytes();
            c.execute("DELETE FROM jobs WHERE account = ?1", [id])?;
            found(c.execute("DELETE FROM accounts WHERE id = ?1", [id])?)
        })
    }

    fn set_account_state(&self, id: AccountId, s: AccountState) -> Result<(), StoreError> {
        #[cfg(feature = "crash-points")]
        crate::crash::point("account-state", true);
        self.write(|c| {
            found(c.execute(
                "UPDATE accounts SET state = ?2 WHERE id = ?1",
                params![id.to_bytes(), enum_text(&s)?],
            )?)
        })?;
        #[cfg(feature = "crash-points")]
        crate::crash::point("account-state-committed", true);
        #[cfg(feature = "crash-points")]
        if s == AccountState::Removing {
            crate::crash::point("removing-committed", true);
        }
        Ok(())
    }

    fn write_tokens(&self, id: AccountId, sealed: &SealedTokens) -> Result<(), StoreError> {
        self.write(|c| {
            found(c.execute(
                "UPDATE accounts SET tokens = ?2 WHERE id = ?1",
                params![id.to_bytes(), sealed.0],
            )?)
        })
    }

    fn read_tokens(&self, id: AccountId) -> Result<Option<SealedTokens>, StoreError> {
        self.read(|c| {
            let t: Option<Option<Vec<u8>>> = c
                .query_row(
                    "SELECT tokens FROM accounts WHERE id = ?1",
                    [id.to_bytes()],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(t.flatten().map(SealedTokens))
        })
    }

    fn set_endpoint(&self, id: AccountId, e: &Endpoint) -> Result<(), StoreError> {
        let json = serde_json::to_string(e).map_err(crate::Error::from)?;
        self.write(|c| {
            found(c.execute(
                "UPDATE accounts SET endpoint = ?2 WHERE id = ?1",
                params![id.to_bytes(), json],
            )?)
        })
    }

    fn endpoint(&self, id: AccountId) -> Result<Option<Endpoint>, StoreError> {
        self.read(|c| {
            let json = account_column(c, "endpoint", id)?;
            Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
        })
    }

    fn set_missing(&self, id: AccountId, kinds: &[EntityKind]) -> Result<(), StoreError> {
        let json = match kinds {
            [] => None,
            k => Some(serde_json::to_string(k).map_err(crate::Error::from)?),
        };
        self.write(|c| {
            found(c.execute(
                "UPDATE accounts SET missing = ?2 WHERE id = ?1",
                params![id.to_bytes(), json],
            )?)
        })
    }

    fn missing(&self, id: AccountId) -> Result<Vec<EntityKind>, StoreError> {
        self.read(|c| {
            let json = account_column(c, "missing", id)?;
            Ok(json
                .map(|j| serde_json::from_str(&j))
                .transpose()?
                .unwrap_or_default())
        })
    }

    fn set_account_error(
        &self,
        id: AccountId,
        e: Option<&CollectionError>,
    ) -> Result<(), StoreError> {
        self.write(|c| {
            found(c.execute(
                "UPDATE accounts SET err_message = ?2, err_at = ?3, err_permanent = ?4
                 WHERE id = ?1",
                params![
                    id.to_bytes(),
                    e.map(|e| &e.message),
                    e.map(|e| us(e.at)),
                    e.map(|e| e.permanent)
                ],
            )?)
        })
    }

    fn account_error(&self, id: AccountId) -> Result<Option<CollectionError>, StoreError> {
        self.read(|c| {
            let row: (Option<String>, Option<i64>, Option<bool>) = c
                .prepare_cached(
                    "SELECT err_message, err_at, err_permanent FROM accounts WHERE id = ?1",
                )?
                .query_row([id.to_bytes()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?
                .ok_or(StoreError::NotFound)?;
            match row {
                (None, None, None) => Ok(None),
                (Some(message), Some(at), Some(permanent)) => Ok(Some(CollectionError {
                    message,
                    at: ts(at)?,
                    permanent,
                })),
                _ => Err(StoreError::Corrupt("half an account error".into()).into()),
            }
        })
    }

    fn put_oauth_state(&self, s: &OAuthPending) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute(
                "DELETE FROM oauth_states WHERE expires <= ?1",
                [us(Timestamp::now())],
            )?;
            c.execute(
                "INSERT INTO oauth_states(hash, tenant, provider, account, verifier, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    s.state.0,
                    s.tenant.to_bytes(),
                    s.provider.0,
                    s.account.map(|a| a.to_bytes()),
                    s.verifier.expose_secret(),
                    us(s.expires)
                ],
            )
            .map_err(unique)?;
            Ok(())
        })
    }

    fn take_oauth_state(
        &self,
        hash: &OAuthStateHash,
        now: Timestamp,
    ) -> Result<Option<OAuthPending>, StoreError> {
        self.write(|c| {
            let row = c
                .query_row(
                    "DELETE FROM oauth_states WHERE hash = ?1
                     RETURNING tenant, provider, account, verifier, expires",
                    [hash.0],
                    |r| {
                        Ok((
                            r.get::<_, [u8; 16]>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<[u8; 16]>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((tenant, provider, account, verifier, expires)) = row else {
                return Ok(None);
            };
            let expires = ts(expires)?;
            if expires <= now {
                return Ok(None);
            }
            Ok(Some(OAuthPending {
                state: *hash,
                tenant: TenantId::from_bytes(tenant),
                provider: ProviderId(provider),
                account: account.map(AccountId::from_bytes),
                verifier: SecretString::from(verifier),
                expires,
            }))
        })
    }

    fn enqueue(&self, job: &JobSpec) -> Result<JobId, StoreError> {
        let (id, lane) = self.write(|c| enqueue(c, job))?;
        self.wakers.wake(lane);
        Ok(id)
    }

    fn next_due(&self, lane: Lane) -> Result<Option<Timestamp>, StoreError> {
        self.read(|c| {
            let at: Option<i64> = c
                .prepare_cached(
                    "SELECT min(max(due, ifnull(lease_until, due))) FROM jobs WHERE lane = ?1",
                )?
                .query_row([enum_text(&lane)?], |r| r.get(0))?;
            at.map(ts).transpose()
        })
    }

    fn on_earlier_job(&self, wake: Weak<JobWaker>) {
        self.wakers.add(wake);
    }

    fn lease_due(
        &self,
        lane: Lane,
        now: Timestamp,
        limit: u32,
        lease_for: Duration,
    ) -> Result<Vec<Job>, StoreError> {
        let until = after(now, lease_for)?;
        // The only FULL fsync between a push's coalescing window and its sync
        // (the webhook's enqueue is FULL too, but falls inside the 150 ms
        // window B5 subtracts): here it stalled B5 for up to 160 ms on CI
        // disks. A lease lost to a power loss is one whose holder died with
        // it, the same as an expired lease: the job runs again. The lease
        // counter may roll back with it; no lease handed out before the loss
        // outlives its holder.
        self.write_normal(|c| {
            let ids: Vec<i64> = c
                .prepare_cached(
                    "SELECT id FROM jobs
                     WHERE lane = ?1 AND due <= ?2 AND (lease IS NULL OR lease_until <= ?2)
                     ORDER BY priority DESC, due, id LIMIT ?3",
                )?
                .query_map(params![enum_text(&lane)?, us(now), limit], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut jobs = Vec::with_capacity(ids.len());
            for id in ids {
                let lease: i64 = c.query_row(
                    "UPDATE meta SET v = v + 1 WHERE k = 'lease' RETURNING v",
                    [],
                    |r| r.get(0),
                )?;
                let (tenant, lane, kind, priority, due, dedup, attempts): (
                    [u8; 16],
                    String,
                    String,
                    i32,
                    i64,
                    Option<String>,
                    u32,
                ) = c.query_row(
                    "UPDATE jobs SET lease = ?2, lease_until = ?3 WHERE id = ?1
                     RETURNING tenant, lane, kind, priority, due, dedup, attempts",
                    params![id, lease, us(until)],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )?;
                jobs.push(Job {
                    id: JobId(id as u64),
                    lease: LeaseId(lease as u64),
                    lease_until: until,
                    attempts,
                    spec: JobSpec {
                        tenant: TenantId::from_bytes(tenant),
                        lane: parse_enum(lane)?,
                        kind: serde_json::from_str(&kind)?,
                        priority,
                        due: ts(due)?,
                        dedup,
                    },
                });
            }
            Ok(jobs)
        })
    }

    fn extend_lease(
        &self,
        id: JobId,
        lease: LeaseId,
        now: Timestamp,
        lease_for: Duration,
    ) -> Result<Timestamp, StoreError> {
        let until = after(now, lease_for)?;
        let (lane, before) = self.write(|c| {
            let (id, lease) = (id.0 as i64, lease.0 as i64);
            let held: (String, i64) = c
                .query_row(
                    "SELECT lane, lease_until FROM jobs WHERE id = ?1 AND lease = ?2",
                    params![id, lease],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(StoreError::LeaseLost)?;
            c.execute(
                "UPDATE jobs SET lease_until = ?2 WHERE id = ?1",
                params![id, us(until)],
            )?;
            Ok((parse_enum(held.0)?, held.1))
        })?;
        // Earlier than before only after the clock was set back.
        if us(until) < before {
            self.wakers.wake(lane);
        }
        Ok(until)
    }

    fn complete(&self, id: JobId, lease: LeaseId) -> Result<(), StoreError> {
        self.write(|c| {
            held(c.execute(
                "DELETE FROM jobs WHERE id = ?1 AND lease = ?2",
                params![id.0 as i64, lease.0 as i64],
            )?)
        })
    }

    fn reschedule(
        &self,
        id: JobId,
        lease: LeaseId,
        due: Timestamp,
        count_attempt: bool,
    ) -> Result<(), StoreError> {
        let lane = self.write(|c| {
            let (id, lease) = (id.0 as i64, lease.0 as i64);
            let (tenant, dedup, lane): ([u8; 16], Option<String>, String) = c
                .query_row(
                    "SELECT tenant, dedup, lane FROM jobs WHERE id = ?1 AND lease = ?2",
                    params![id, lease],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or(StoreError::LeaseLost)?;
            // A job enqueued with the same key while this one ran is merged into
            // it, as if enqueued after the reschedule (the earlier `due` wins).
            let mut due = us(due);
            if let Some(key) = dedup {
                let other: Option<i64> = c
                    .query_row(
                        "DELETE FROM jobs WHERE tenant = ?1 AND dedup = ?2 AND lease IS NULL
                         RETURNING due",
                        params![tenant, key],
                        |r| r.get(0),
                    )
                    .optional()?;
                due = other.map_or(due, |o| o.min(due));
            }
            c.execute(
                "UPDATE jobs SET lease = NULL, lease_until = NULL, due = ?2, attempts = attempts + ?3
                 WHERE id = ?1",
                params![id, due, i64::from(count_attempt)],
            )?;
            parse_enum(lane)
        })?;
        self.wakers.wake(lane);
        Ok(())
    }

    fn put_channel(&self, ch: &ChannelRecord) -> Result<(), StoreError> {
        self.write(|c| {
            let s = ch.open();
            c.execute(
                "INSERT OR REPLACE INTO channels(id, tenant, account, collection, remote, resource,
                   token, expiration)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    ch.id().0,
                    ch.tenant.to_bytes(),
                    ch.account.to_bytes(),
                    ch.collection.to_bytes(),
                    s.map(|s| &s.collection.0),
                    s.map(|s| &s.resource),
                    s.map(|s| s.token.expose_secret()),
                    s.map(|s| us(s.expiration))
                ],
            )?;
            Ok(())
        })
    }

    fn find_channel(&self, id: &ChannelId) -> Result<Option<ChannelRecord>, StoreError> {
        self.read(|c| Ok(collect(c, &format!("{CHANNEL} WHERE id = ?1"), [&id.0], channel)?.pop()))
    }

    fn channels(
        &self,
        tenant: TenantId,
        account: Option<AccountId>,
    ) -> Result<Vec<ChannelRecord>, StoreError> {
        self.read(|c| {
            collect(
                c,
                &format!(
                    "{CHANNEL} WHERE tenant = ?1 AND (?2 IS NULL OR account = ?2) ORDER BY id"
                ),
                params![tenant.to_bytes(), account.map(|a| a.to_bytes())],
                channel,
            )
        })
    }

    fn delete_channel(&self, id: &ChannelId) -> Result<(), StoreError> {
        self.write(|c| {
            c.execute("DELETE FROM channels WHERE id = ?1", [&id.0])?;
            Ok(())
        })
    }

    fn channels_expiring(&self, before: Timestamp) -> Result<Vec<ChannelRecord>, StoreError> {
        self.read(|c| {
            collect(
                c,
                &format!("{CHANNEL} WHERE expiration < ?1 ORDER BY expiration, id"),
                [us(before)],
                channel,
            )
        })
    }
}

/// No row changed: the job is gone or leased again under another lease.
fn held(n: usize) -> Result<()> {
    if n == 0 {
        Err(StoreError::LeaseLost.into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use musubi_model::control::{JobKind, JobSpec, Lane};

    use super::*;

    fn synchronous(c: &SqliteControl) -> i64 {
        lock(&c.writer)
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    }

    /// Only the lease commits with NORMAL: the writer is back on FULL (2) after
    /// `lease_due`, also after one that fails inside its transaction.
    #[test]
    fn lease_due_leaves_writer_on_full() {
        let d = tempfile::tempdir().unwrap();
        let c = SqliteControl::open(&d.path().join("control.db")).unwrap();
        let tenant = TenantId::from_u128(1);
        c.insert_tenant(tenant).unwrap();
        let now = Timestamp::from_second(1_000).unwrap();
        let job = JobSpec {
            tenant,
            lane: Lane::Sync,
            kind: JobKind::Maintain,
            priority: 0,
            due: now,
            dedup: None,
        };
        assert_eq!(synchronous(&c), 2);
        c.enqueue(&job).unwrap();
        let lease = Duration::from_secs(60);
        assert_eq!(c.lease_due(Lane::Sync, now, 10, lease).unwrap().len(), 1);
        assert_eq!(synchronous(&c), 2);

        // A kind that does not parse fails the lease after the first update.
        let bad = c.enqueue(&job).unwrap();
        lock(&c.writer)
            .execute("UPDATE jobs SET kind = 'x' WHERE id = ?1", [bad.0 as i64])
            .unwrap();
        assert!(c.lease_due(Lane::Sync, now, 10, lease).is_err());
        assert_eq!(synchronous(&c), 2);
        let leased: i64 = lock(&c.writer)
            .query_row(
                "SELECT count(*) FROM jobs WHERE lease IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leased, 1, "the failed lease rolled back");
    }

    #[test]
    fn run_now_wakes_both_lanes() {
        let d = tempfile::tempdir().unwrap();
        let c = SqliteControl::open(&d.path().join("control.db")).unwrap();
        let tenant = TenantId::from_u128(1);
        c.insert_tenant(tenant).unwrap();
        let now = Timestamp::from_second(1_000).unwrap();
        for lane in [Lane::Sync, Lane::Background] {
            c.enqueue(&JobSpec {
                tenant,
                lane,
                kind: JobKind::Maintain,
                priority: 0,
                due: now + jiff::SignedDuration::from_secs(60),
                dedup: None,
            })
            .unwrap();
        }
        let woken = Arc::new(Mutex::new(Vec::new()));
        let waker: Arc<JobWaker> = {
            let woken = woken.clone();
            Arc::new(move |lane| woken.lock().unwrap().push(lane))
        };
        c.on_earlier_job(Arc::downgrade(&waker));
        c.run_now(tenant, now).unwrap();
        assert_eq!(*woken.lock().unwrap(), [Lane::Sync, Lane::Background]);
        for lane in [Lane::Sync, Lane::Background] {
            assert_eq!(c.next_due(lane).unwrap(), Some(now));
        }
    }
}
