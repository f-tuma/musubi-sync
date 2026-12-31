//! Schemas of `main.db` and `control.db` and the lazy migration of `main.db`.
//!
//! Ids are 16-byte big-endian blobs, timestamps microseconds since the epoch.
//! The schema version lives in `meta` (`k = 'schema'`); a file without `meta`
//! is version 0 (a tenant whose creation was interrupted).

use musubi_model::error::StoreError;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::Result;

/// `MAIN_MIGRATIONS[i]` takes a tenant file from version `i` to `i + 1`.
pub(crate) const MAIN_MIGRATIONS: &[&str] = &[
    MAIN_V1, MAIN_V2, MAIN_V3, MAIN_V4, MAIN_V5, MAIN_V6, MAIN_V7, MAIN_V8, MAIN_V9,
];

/// Schema version this binary writes.
pub(crate) const MAIN_VERSION: u32 = MAIN_MIGRATIONS.len() as u32;

/// Version 1. `meta` holds `schema` and `oldest` (oldest `since` that `changes`
/// accepts after a prune); `projected` arrives with [`MAIN_V4`].
/// Occurrences longer than [`LONG_SPAN`] have their own partial index, so that
/// one long event does not widen the time scan of every range query.
/// `items.seen` is the full read that last saw the item (invariant 4).
/// `occurrences.rid` is `NO_RID` for a single event, so that row values compare.
const MAIN_V1: &str = r#"
CREATE TABLE meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);
INSERT INTO meta VALUES ('oldest', 0);
CREATE TABLE collections(
  id BLOB PRIMARY KEY, account BLOB NOT NULL, remote TEXT NOT NULL, meta TEXT NOT NULL,
  cursor BLOB, active_read INTEGER, read_complete INTEGER NOT NULL DEFAULT 0, last_read INTEGER,
  coverage INTEGER NOT NULL DEFAULT 0, cov_start INTEGER, cov_end INTEGER,
  err_message TEXT, err_at INTEGER, err_permanent INTEGER,
  synced_at INTEGER, full_read_at INTEGER, gone INTEGER NOT NULL DEFAULT 0,
  UNIQUE(account, remote));
CREATE TABLE raw(hash BLOB PRIMARY KEY, media_type TEXT NOT NULL, body BLOB NOT NULL);
CREATE TABLE entities(
  id BLOB PRIMARY KEY, kind TEXT NOT NULL, rev INTEGER NOT NULL, seq INTEGER NOT NULL,
  tombstone INTEGER NOT NULL DEFAULT 0, deleted_at INTEGER,
  series_first INTEGER, series_last INTEGER, indexed_until INTEGER);
CREATE INDEX entities_horizon ON entities(indexed_until)
  WHERE indexed_until IS NOT NULL AND tombstone = 0;
CREATE TABLE items(
  id BLOB PRIMARY KEY, collection BLOB NOT NULL, key TEXT NOT NULL, entity BLOB NOT NULL,
  kind TEXT NOT NULL, validator TEXT NOT NULL, raw_hash BLOB NOT NULL,
  schema_version INTEGER NOT NULL, mapping_version INTEGER NOT NULL, observed TEXT,
  uid TEXT, recurrence_id INTEGER, tombstone INTEGER NOT NULL DEFAULT 0, deleted_at INTEGER,
  seen INTEGER,
  UNIQUE(collection, key));
CREATE INDEX items_entity ON items(entity);
CREATE INDEX items_raw ON items(raw_hash);
CREATE INDEX items_uid ON items(collection, uid, recurrence_id) WHERE uid IS NOT NULL;
CREATE TABLE placements(
  id BLOB PRIMARY KEY, entity BLOB NOT NULL, item BLOB NOT NULL UNIQUE, collection BLOB NOT NULL,
  role TEXT NOT NULL, direction TEXT NOT NULL, projection TEXT NOT NULL, origin TEXT NOT NULL,
  delivery TEXT NOT NULL, tombstone INTEGER NOT NULL DEFAULT 0, deleted_at INTEGER);
CREATE INDEX placements_entity ON placements(entity);
CREATE TABLE occurrences(
  start INTEGER NOT NULL, end INTEGER NOT NULL, entity BLOB NOT NULL, rid INTEGER NOT NULL,
  floating INTEGER NOT NULL, collection BLOB NOT NULL, item BLOB NOT NULL);
CREATE INDEX occurrences_time ON occurrences(start, entity, rid);
CREATE INDEX occurrences_entity ON occurrences(entity);
CREATE INDEX occurrences_long ON occurrences(end) WHERE end - start > 604800000000;
CREATE TABLE changes(
  seq INTEGER PRIMARY KEY AUTOINCREMENT, kind INTEGER NOT NULL, target BLOB NOT NULL,
  op INTEGER NOT NULL, at INTEGER NOT NULL);
"#;

/// Version 2 (docs/plan/phase2.md 4.1): the Google push `resourceId` of a
/// collection, and the index `list_entities` pages by.
const MAIN_V2: &str = r#"
ALTER TABLE collections ADD COLUMN push_resource TEXT;
CREATE INDEX entities_kind ON entities(kind, id) WHERE tombstone = 0;
"#;

/// Version 3 (docs/plan/phase2.md 12.4): the done state and the kind of
/// occurrences (`items.kind` of their item; every earlier row is an event,
/// tasks had none), with kind-first twins of `occurrences_time` and
/// `occurrences_long` that a range over one kind walks without touching the
/// other kind's rows (risk R1). Live tasks are marked stale and their
/// re-decode versions dropped, so the next start re-decodes them once from
/// the raw layer and writes their rows.
const MAIN_V3: &str = r#"
ALTER TABLE occurrences ADD COLUMN done INTEGER NOT NULL DEFAULT 0;
ALTER TABLE occurrences ADD COLUMN kind TEXT NOT NULL DEFAULT 'event';
CREATE INDEX occurrences_kind_time ON occurrences(kind, start, entity, rid);
CREATE INDEX occurrences_kind_long ON occurrences(kind, end) WHERE end - start > 604800000000;
UPDATE items SET schema_version = 0 WHERE kind = 'task' AND tombstone = 0;
DELETE FROM meta WHERE k GLOB 'mapping:*:task:schema' OR k GLOB 'mapping:*:task:mapping';
"#;

/// Version 4 (docs/plan/phase3.md 4.2): writes.
/// - `meta.projected`: the projection watermark, the last accept-log position
///   whose mutation is in this file.
/// - `items.provisional`: 1 for the item of a created entity until the
///   provider confirms it (its raw layer is our encoded body).
/// - `placements.delivered_hash`: SHA-256 of the canonical projection the
///   provider last confirmed, the base of the three-way merge; NULL for a
///   placement nothing was delivered to (every placement before phase 3).
/// - `conflicts`: the losing value of each field a merge decided for the
///   incoming change. `ours`, `theirs` and `base` are canonical JSON (NULL =
///   absent); `at` is when the merge decided (µs since the epoch), `resolved`
///   when the application resolved it (µs since the epoch, NULL while open).
const MAIN_V4: &str = r#"
INSERT INTO meta VALUES ('projected', 0);
ALTER TABLE items ADD COLUMN provisional INTEGER NOT NULL DEFAULT 0;
ALTER TABLE placements ADD COLUMN delivered_hash BLOB;
CREATE TABLE conflicts(
  id INTEGER PRIMARY KEY AUTOINCREMENT, entity BLOB NOT NULL, placement BLOB NOT NULL,
  field TEXT NOT NULL, ours TEXT, theirs TEXT, base TEXT, at INTEGER NOT NULL, resolved INTEGER);
CREATE INDEX conflicts_open ON conflicts(entity) WHERE resolved IS NULL;
"#;

/// Version 5 (risk R10, docs/plan/phase3.md): `conflict_mutations` names the
/// accepted mutations (accept-log positions) whose deliveries a `conflicts`
/// row settles as `conflict`, written in the row's transaction. The
/// migration adds the table empty and changes no row: a version-4 file never
/// recorded which mutations its rows settled, so those deliveries keep
/// relying on their stale marks in `outbox.db`, as before.
const MAIN_V5: &str = r#"
-- `conflict` is the rowid (`id`) of a `conflicts` row.
CREATE TABLE conflict_mutations(
  pos INTEGER NOT NULL, conflict INTEGER NOT NULL,
  PRIMARY KEY(pos, conflict)) WITHOUT ROWID;
CREATE INDEX conflict_mutations_conflict ON conflict_mutations(conflict);
"#;

/// Version 6: what is known of the versions an item went through
/// (`musubi_model::store::Versions`). `items.versions` is its JSON without
/// `check_at`, which is a column of its own (µs since the epoch) so that the
/// items due for a direct read are found by index. Both are NULL for an item
/// whose state came only from listings, as every item of an older file.
const MAIN_V6: &str = r#"
ALTER TABLE items ADD COLUMN versions TEXT;
ALTER TABLE items ADD COLUMN check_at INTEGER;
CREATE INDEX items_check ON items(collection, check_at) WHERE check_at IS NOT NULL;
"#;

/// Version 7: the deliveries the provider confirmed, each written with the
/// provider's state (`musubi_model::store::Settled`). `mutation` is a position
/// of the accept log, which is never used again, and `sent_at` (µs since the
/// epoch) that of the `Sent` the provider answered: a row speaks for that send
/// of that delivery and for no other. It proves the delivery `synced` until
/// the outbox has its `Outcome`; the next rows written remove it then.
const MAIN_V7: &str = r#"
CREATE TABLE settled_deliveries(
  mutation INTEGER NOT NULL, placement BLOB NOT NULL, sent_at INTEGER NOT NULL,
  PRIMARY KEY(mutation, placement)) WITHOUT ROWID;
"#;

/// Version 8: the changed occurrences of a series that a write of ours makes
/// events of their own at a provider that keeps them apart
/// (`musubi_model::store::PendingException`). `key` is the provider's key of
/// that event, `occurrence` the member of `recurrenceOverrides` it takes over,
/// `mutation` the last position of the accept log the write carries, `wanted`
/// the document the provider is to hold there. `state` has no `CHECK`: a new
/// one is refused by the reader that does not know it, not by the file.
const MAIN_V8: &str = r#"
CREATE TABLE pending_exceptions(
  placement BLOB NOT NULL, occurrence TEXT NOT NULL, key TEXT NOT NULL,
  entity BLOB NOT NULL, mutation INTEGER NOT NULL, wanted TEXT NOT NULL,
  state TEXT NOT NULL, PRIMARY KEY(placement, occurrence)) WITHOUT ROWID;
"#;

/// Version 9: the deliveries refused for good, each written with the entity
/// without the refused edit (`musubi_model::store::Answer::Refused`). The
/// columns are those of `settled_deliveries`, but for `outcome`, the JSON the
/// delivery fails with: a refusal is final, so it speaks for every send.
const MAIN_V9: &str = r#"
CREATE TABLE refused_deliveries(
  mutation INTEGER NOT NULL, placement BLOB NOT NULL, outcome TEXT NOT NULL,
  PRIMARY KEY(mutation, placement)) WITHOUT ROWID;
"#;

/// Occurrences longer than this (7 days, µs) are found through `occurrences_long`
/// and `occurrences_kind_long`; the literals in [`MAIN_V1`], [`MAIN_V3`] and in
/// the range query must match it.
pub(crate) const LONG_SPAN: i64 = 7 * 24 * 3600 * 1_000_000;

/// Schema version of the file at `path` without changing it or its `-wal`: a
/// missing file is 0. The probe is read-only, so it never checkpoints WAL frames
/// a newer binary left behind; a `-wal` without its `-shm` gets a new `-shm`,
/// which is only an index of it. Without a `-wal` the main file is complete and is
/// read `immutable`, because even a read-only open would create `-wal` and `-shm`.
pub(crate) fn probe_version(path: &std::path::Path) -> Result<u32> {
    match open_probe(path)? {
        Some(c) => main_version(&c),
        None => Ok(0),
    }
}

/// A read-only connection to the file at `path` that never changes it or its
/// `-wal`, but may create a `-shm` (see [`probe_version`]); `None` if the file is
/// missing.
pub(crate) fn open_probe(path: &std::path::Path) -> Result<Option<Connection>> {
    use rusqlite::OpenFlags;
    if !path.exists() {
        return Ok(None);
    }
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = match path.to_str() {
        Some(p) if !std::path::Path::new(&wal).exists() => {
            let mut uri = String::from("file:");
            for ch in p.chars() {
                match ch {
                    '?' | '#' | '%' => uri.push_str(&format!("%{:02X}", ch as u32)),
                    _ => uri.push(ch),
                }
            }
            uri.push_str("?immutable=1");
            Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?
        }
        // shortcut: a non-UTF-8 path takes the plain read-only open, which may leave empty -wal/-shm.
        _ => Connection::open_with_flags(path, flags)?,
    };
    c.busy_timeout(crate::BUSY_TIMEOUT)?;
    Ok(Some(c))
}

pub(crate) fn main_version(c: &Connection) -> Result<u32> {
    let has_meta: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )?;
    if !has_meta {
        return Ok(0);
    }
    let v: Option<u32> = c
        .query_row("SELECT v FROM meta WHERE k = 'schema'", [], |r| r.get(0))
        .optional()?;
    Ok(v.unwrap_or(0))
}

/// Brings a tenant file up to the last version of `steps`, in one transaction.
/// A file from a newer binary is `SchemaTooNew` and left untouched.
pub(crate) fn migrate(c: &mut Connection, steps: &[&str]) -> Result<()> {
    let supported = steps.len() as u32;
    let found = main_version(c)?;
    if found > supported {
        return Err(StoreError::SchemaTooNew { found, supported }.into());
    }
    if found == supported {
        return Ok(());
    }
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Re-read under the write lock: another process may have migrated meanwhile.
    let found = main_version(&tx)?;
    if found > supported {
        return Err(StoreError::SchemaTooNew { found, supported }.into());
    }
    for step in &steps[found as usize..] {
        tx.execute_batch(step)?;
    }
    tx.execute(
        "INSERT INTO meta VALUES ('schema', ?1) ON CONFLICT(k) DO UPDATE SET v = ?1",
        [supported],
    )?;
    tx.commit()?;
    Ok(())
}

/// `CONTROL_MIGRATIONS[i]` takes a `control.db` from version `i` to `i + 1`
/// (docs/plan/phase2.md 4.3). Version 1 is the phase-1 schema.
pub(crate) const CONTROL_MIGRATIONS: &[&str] =
    &[CONTROL, CONTROL_V2, CONTROL_V3, CONTROL_V4, CONTROL_V5];

/// Version 2: the account's discovered endpoint (JSON [`musubi_model::provider::Endpoint`])
/// and the kinds it has no permission for (JSON array of entity kinds).
const CONTROL_V2: &str = r#"
ALTER TABLE accounts ADD COLUMN endpoint TEXT;
ALTER TABLE accounts ADD COLUMN missing TEXT;
"#;

/// Version 3 (docs/plan/phase3.md 3.4): the tenant tombstone. `delete_tenant`
/// sets `deleted_at`; the row goes once no accept-log segment holds the
/// tenant's records.
const CONTROL_V3: &str = r#"
ALTER TABLE tenants ADD COLUMN deleted_at INTEGER;
"#;

/// Version 4: the account's own error (`ControlStore::set_account_error`), all
/// three NULL without one.
const CONTROL_V4: &str = r#"
ALTER TABLE accounts ADD COLUMN err_message TEXT;
ALTER TABLE accounts ADD COLUMN err_at INTEGER;
ALTER TABLE accounts ADD COLUMN err_permanent INTEGER;
"#;

/// Version 5 (contract v0.2): the caller's own reference of a tenant
/// (`ControlStore::insert_referenced_tenant`), NULL without one and once the
/// tenant is deleted; and the first use of an API key. Whether an older key was
/// used is not known, so it counts as used.
const CONTROL_V5: &str = r#"
ALTER TABLE api_keys ADD COLUMN used INTEGER;
UPDATE api_keys SET used = created;
ALTER TABLE tenants ADD COLUMN reference TEXT;
CREATE UNIQUE INDEX tenants_reference ON tenants(reference) WHERE reference IS NOT NULL;
"#;

/// `OUTBOX_MIGRATIONS[i]` takes a tenant's `outbox.db` from version `i` to `i + 1`.
pub(crate) const OUTBOX_MIGRATIONS: &[&str] = &[OUTBOX_V1, OUTBOX_V2, OUTBOX_V3, OUTBOX_V4];

/// `outbox.db` (docs/plan/phase3.md 4.2). `meta` keys: `schema`, `applied`,
/// `durable`, `restored_from`, `restored_at_pos`, `restored_keys_from`. A key in `mutations_idem`
/// stays taken until its mutation is settled and pruned (plan 3.3).
/// `mutations.collection` is a create's target collection.
const OUTBOX_V1: &str = r#"
CREATE TABLE meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);
CREATE TABLE mutations(
  pos INTEGER PRIMARY KEY,
  entity BLOB NOT NULL, kind TEXT NOT NULL,
  op TEXT NOT NULL CHECK (op IN ('create', 'update', 'delete')),
  collection BLOB CHECK ((op = 'create') = (collection IS NOT NULL)),
  base_rev INTEGER,
  patch BLOB NOT NULL,
  idem_key TEXT NOT NULL, request_hash BLOB NOT NULL, accepted_at INTEGER NOT NULL);
CREATE UNIQUE INDEX mutations_idem ON mutations(idem_key);
CREATE TABLE deliveries(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  mutation INTEGER NOT NULL, placement BLOB NOT NULL, remote_key TEXT,
  state TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0, sent_at INTEGER, outcome BLOB,
  UNIQUE(mutation, placement));
CREATE INDEX deliveries_due ON deliveries(state, placement)
  WHERE state IN ('pending','sent','uncertain');
CREATE TABLE lost_in_restore(
  idem_key TEXT PRIMARY KEY, pos INTEGER NOT NULL, restored_at INTEGER NOT NULL);
"#;

/// `deliveries.sent`: what the last `Sent` handed to the provider
/// ([`SentBody::write`](musubi_model::store::SentBody::write)), for `locate`.
const OUTBOX_V2: &str = r#"
ALTER TABLE deliveries ADD COLUMN sent BLOB;
"#;

/// `deliveries.ended_at`: when the applier wrote the delivery's end (`synced`,
/// `conflict`, `failed` or `cancelled`); a replay after a crash may write it
/// later, never earlier. The retention of a mutation counts from it. For a
/// delivery that ended before this version it counts from the migration.
const OUTBOX_V3: &str = r#"
ALTER TABLE deliveries ADD COLUMN ended_at INTEGER;
UPDATE deliveries SET ended_at = unixepoch() * 1000000
  WHERE state IN ('synced', 'conflict', 'failed', 'cancelled');
"#;

/// `mutations.edits`: what of the patch is a change, as a JSON array of
/// pointers ([`Mutation::edits`](musubi_model::store::Mutation::edits));
/// NULL when it is not known, as for every mutation accepted before this
/// version.
const OUTBOX_V4: &str = r#"
ALTER TABLE mutations ADD COLUMN edits TEXT;
"#;

/// Brings a `control.db` to the last of [`CONTROL_MIGRATIONS`]. A phase-1 file
/// has tables but no `schema` key: it is completed to [`CONTROL`] (phase 1 ran
/// it statement by statement, so a file may hold only part of it), fixed by
/// [`fix_channels`] and stamped version 1 first. An empty file goes straight
/// to the last version; a newer file is `SchemaTooNew`, untouched.
pub(crate) fn migrate_control(c: &mut Connection) -> Result<()> {
    if main_version(c)? == 0 && has_tables(c)? {
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Re-check under the write lock: another process may have adopted it meanwhile.
        if main_version(&tx)? == 0 && has_tables(&tx)? {
            tx.execute_batch(CONTROL)?;
            fix_channels(&tx)?;
            tx.execute("INSERT INTO meta VALUES ('schema', 1)", [])?;
        }
        tx.commit()?;
    }
    migrate(c, CONTROL_MIGRATIONS)
}

fn has_tables(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table')",
        [],
        |r| r.get(0),
    )?)
}

/// `control.db`. `jobs.account` is derived from the job kind (`Discover`,
/// `Sync`: its account; `RenewChannel`: the channel's account at enqueue time,
/// `NotFound` without the channel;
/// `ExtendIndex`, `Maintain`: none, they belong to the tenant) so that
/// `delete_account` finds the account's jobs through an index.
/// A pending channel (stored before subscribe) has `remote`, `resource`,
/// `token` and `expiration` NULL; see [`fix_channels`] for older files.
pub(crate) const CONTROL: &str = r#"
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);
INSERT OR IGNORE INTO meta VALUES ('lease', 0);
CREATE TABLE IF NOT EXISTS tenants(id BLOB PRIMARY KEY);
CREATE TABLE IF NOT EXISTS api_keys(
  hash BLOB PRIMARY KEY, tenant BLOB NOT NULL, scope TEXT NOT NULL,
  created INTEGER NOT NULL, revoked INTEGER);
CREATE INDEX IF NOT EXISTS api_keys_tenant ON api_keys(tenant);
CREATE TABLE IF NOT EXISTS accounts(
  id BLOB PRIMARY KEY, tenant BLOB NOT NULL, provider TEXT NOT NULL, subject TEXT NOT NULL,
  state TEXT NOT NULL, tokens BLOB,
  UNIQUE(tenant, provider, subject));
CREATE TABLE IF NOT EXISTS oauth_states(
  hash BLOB PRIMARY KEY, tenant BLOB NOT NULL, provider TEXT NOT NULL, account BLOB,
  verifier TEXT NOT NULL, expires INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS oauth_states_expires ON oauth_states(expires);
CREATE TABLE IF NOT EXISTS jobs(
  id INTEGER PRIMARY KEY AUTOINCREMENT, tenant BLOB NOT NULL, account BLOB,
  lane TEXT NOT NULL, kind TEXT NOT NULL, priority INTEGER NOT NULL, due INTEGER NOT NULL,
  dedup TEXT, lease INTEGER, lease_until INTEGER, attempts INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS jobs_due ON jobs(lane, priority DESC, due);
CREATE INDEX IF NOT EXISTS jobs_tenant ON jobs(tenant);
CREATE INDEX IF NOT EXISTS jobs_account ON jobs(account) WHERE account IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS jobs_dedup ON jobs(tenant, dedup)
  WHERE dedup IS NOT NULL AND lease IS NULL;
CREATE TABLE IF NOT EXISTS channels(
  id TEXT PRIMARY KEY, tenant BLOB NOT NULL, account BLOB NOT NULL, collection BLOB NOT NULL,
  remote TEXT, resource TEXT, token TEXT, expiration INTEGER);
CREATE INDEX IF NOT EXISTS channels_tenant ON channels(tenant, account);
CREATE INDEX IF NOT EXISTS channels_expiration ON channels(expiration);
"#;

/// Brings a `control.db` created before pending channels (phase 1 K9) to
/// [`CONTROL`]: its `channels` columns were `NOT NULL`. Run after `CONTROL`,
/// which leaves an existing table as it is.
fn fix_channels(tx: &Connection) -> Result<()> {
    let old: bool = tx.query_row(
        r#"SELECT "notnull" FROM pragma_table_info('channels') WHERE name = 'resource'"#,
        [],
        |r| r.get(0),
    )?;
    if old {
        tx.execute_batch(
            "ALTER TABLE channels RENAME TO channels_v0;
             DROP INDEX channels_tenant;
             DROP INDEX channels_expiration;",
        )?;
        tx.execute_batch(CONTROL)?;
        tx.execute_batch(
            "INSERT INTO channels SELECT * FROM channels_v0;
             DROP TABLE channels_v0;",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_index_matches_long_span() {
        for schema in [MAIN_V1, MAIN_V3] {
            assert!(schema.contains(&format!("WHERE end - start > {LONG_SPAN};")));
        }
    }

    /// `MAIN_V3` marks live tasks stale and drops their re-decode versions;
    /// events, their rows and other meta stay, existing rows are events and
    /// not done. A
    /// binary that knows only `MAIN_V2` refuses the result.
    #[test]
    fn v3_marks_tasks_for_redecode() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..2]).unwrap();
        c.execute_batch(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version, tombstone) VALUES
               (x'01', x'c0', 'task', x'e1', 'task', 'v', x'00', 1, 3, 0),
               (x'02', x'c0', 'gone', x'e2', 'task', 'v', x'00', 1, 3, 1),
               (x'03', x'c0', 'event', x'e3', 'event', 'v', x'00', 1, 3, 0);
             INSERT INTO occurrences VALUES (10, 20, x'e3', 5, 0, x'c0', x'03');
             INSERT INTO meta VALUES ('mapping:google:task:schema', 1),
               ('mapping:google:task:mapping', 3), ('mapping:dav:task:schema', 1),
               ('mapping:dav:task:mapping', 1), ('mapping:google:event:schema', 1),
               ('mapping:google:event:mapping', 3);",
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..3]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 3);
        let versions: Vec<(String, i64)> = c
            .prepare("SELECT key, schema_version FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let want = [("task", 0), ("gone", 1), ("event", 1)];
        assert_eq!(versions, want.map(|(k, v)| (k.to_owned(), v)));
        let mapping: Vec<String> = c
            .prepare("SELECT k FROM meta WHERE k LIKE 'mapping:%' OR k = 'oldest' ORDER BY k")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            mapping,
            [
                "mapping:google:event:mapping",
                "mapping:google:event:schema",
                "oldest"
            ]
        );
        let row: (i64, i64, Vec<u8>, i64, bool, bool, String) = c
            .query_row(
                "SELECT start, end, entity, rid, floating, done, kind FROM occurrences",
                [],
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
            )
            .unwrap();
        assert_eq!(row, (10, 20, vec![0xe3], 5, false, false, "event".into()));
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..2]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 3,
                supported: 2
            }
        ));
    }

    /// A file written by an older binary is migrated in place on open and keeps
    /// its data; a step added later runs exactly once.
    #[test]
    fn migrates_older_file_and_keeps_data() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, MAIN_MIGRATIONS).unwrap();
        c.execute("INSERT INTO raw VALUES (x'00', 'json', x'7b7d')", [])
            .unwrap();
        let next = [
            MAIN_V1,
            MAIN_V2,
            MAIN_V3,
            MAIN_V4,
            MAIN_V5,
            MAIN_V6,
            MAIN_V7,
            MAIN_V8,
            MAIN_V9,
            "ALTER TABLE raw ADD COLUMN extra INTEGER NOT NULL DEFAULT 7",
        ];
        migrate(&mut c, &next).unwrap();
        assert_eq!(main_version(&c).unwrap(), 10);
        let extra: i64 = c
            .query_row("SELECT extra FROM raw", [], |r| r.get(0))
            .unwrap();
        assert_eq!(extra, 7);
        migrate(&mut c, &next).unwrap(); // idempotent at the current version
        let err = migrate(&mut c, MAIN_MIGRATIONS).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 10,
                supported: 9
            }
        ));
    }

    /// `MAIN_V4` keeps every row of a `MAIN_V3` file: existing items are not
    /// provisional, existing placements have no delivered hash, nothing is
    /// projected and no conflict is recorded. A binary that knows only
    /// `MAIN_V3` refuses the result.
    #[test]
    fn v4_adds_write_state_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..3]).unwrap();
        c.execute_batch(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version) VALUES
               (x'01', x'c0', 'e', x'e1', 'event', 'v', x'00', 2, 3);
             INSERT INTO placements(id, entity, item, collection, role, direction, projection,
               origin, delivery) VALUES
               (x'a1', x'e1', x'01', x'c0', 'primary', 'both', 'full', 'manual', 'synced');",
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..4]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 4);
        let one = |q: &str| -> rusqlite::types::Value { c.query_row(q, [], |r| r.get(0)).unwrap() };
        assert_eq!(one("SELECT v FROM meta WHERE k = 'projected'"), 0.into());
        assert_eq!(
            one("SELECT provisional FROM items WHERE key = 'e'"),
            0.into()
        );
        assert_eq!(
            one("SELECT delivered_hash FROM placements"),
            rusqlite::types::Value::Null
        );
        assert_eq!(one("SELECT count(*) FROM conflicts"), 0.into());
        assert_eq!(one("SELECT validator FROM items"), "v".to_owned().into());
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..3]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 4,
                supported: 3
            }
        ));
    }

    /// `MAIN_V5` keeps every `conflicts` row of a `MAIN_V4` file and names
    /// no mutation for any of them: which ones they settled was never
    /// recorded. A binary that knows only `MAIN_V4` refuses the result.
    #[test]
    fn v5_adds_conflict_mutations_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..4]).unwrap();
        c.execute(
            "INSERT INTO conflicts(entity, placement, field, ours, at) VALUES
               (x'e1', x'a1', 'title', '\"ours\"', 100)",
            [],
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..5]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 5);
        let one = |q: &str| -> i64 { c.query_row(q, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            one("SELECT count(*) FROM conflicts WHERE field = 'title'"),
            1
        );
        assert_eq!(one("SELECT count(*) FROM conflict_mutations"), 0);
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..4]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 5,
                supported: 4
            }
        ));
    }

    /// `MAIN_V6` keeps every item of a `MAIN_V5` file and knows no version of
    /// any. A binary that knows only `MAIN_V5` refuses the result.
    #[test]
    fn v6_adds_item_versions_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..5]).unwrap();
        c.execute(
            "INSERT INTO items(id, collection, key, entity, kind, validator, raw_hash,
               schema_version, mapping_version) VALUES
               (x'01', x'c0', 'e', x'e1', 'event', 'v', x'00', 2, 3)",
            [],
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..6]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 6);
        let kept: i64 = c
            .query_row(
                "SELECT count(*) FROM items WHERE key = 'e' AND validator = 'v'
                   AND versions IS NULL AND check_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1);
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..5]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 6,
                supported: 5
            }
        ));
    }

    /// `MAIN_V7` keeps the placements of a `MAIN_V6` file and knows no
    /// confirmed delivery. A binary that knows only `MAIN_V6` refuses the
    /// result.
    #[test]
    fn v7_adds_settled_deliveries_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..6]).unwrap();
        c.execute(
            "INSERT INTO conflict_mutations(pos, conflict) VALUES (5, 1)",
            [],
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..7]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 7);
        let count = |t: &str| -> i64 {
            c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("conflict_mutations"), 1);
        assert_eq!(count("settled_deliveries"), 0);
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..6]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 7,
                supported: 6
            }
        ));
    }

    /// `MAIN_V8` keeps the rows of a `MAIN_V7` file and knows no pending
    /// exception; a binary that knows no `MAIN_V8` refuses the file.
    #[test]
    fn v8_adds_pending_exceptions_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..7]).unwrap();
        c.execute(
            "INSERT INTO settled_deliveries(mutation, placement, sent_at) VALUES (5, x'01', 9)",
            [],
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..8]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 8);
        let count = |t: &str| -> i64 {
            c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("settled_deliveries"), 1);
        assert_eq!(count("pending_exceptions"), 0);
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..7]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 8,
                supported: 7
            }
        ));
    }

    /// `MAIN_V9` keeps the rows of a `MAIN_V8` file and knows no refused
    /// delivery; a binary that knows no `MAIN_V9` refuses the file.
    #[test]
    fn v9_adds_refused_deliveries_and_keeps_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..8]).unwrap();
        c.execute(
            "INSERT INTO settled_deliveries(mutation, placement, sent_at) VALUES (5, x'01', 9)",
            [],
        )
        .unwrap();
        migrate(&mut c, &MAIN_MIGRATIONS[..9]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 9);
        let count = |t: &str| -> i64 {
            c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("settled_deliveries"), 1);
        assert_eq!(count("refused_deliveries"), 0);
        let err = migrate(&mut c, &MAIN_MIGRATIONS[..8]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 9,
                supported: 8
            }
        ));
    }

    /// `OUTBOX_V2` and `V3` keep every row of an `OUTBOX_V1` file; existing
    /// deliveries have no sent write, and one that ended did so at the
    /// migration. A binary that knows only `OUTBOX_V1` refuses the result.
    #[test]
    fn outbox_migrations_add_columns_and_keep_rows() {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &OUTBOX_MIGRATIONS[..1]).unwrap();
        c.execute_batch(
            "INSERT INTO meta VALUES ('applied', 7), ('durable', 7);
             INSERT INTO mutations(pos, entity, kind, op, collection, base_rev, patch, idem_key,
               request_hash, accepted_at) VALUES
               (5, x'e1', 'event', 'update', NULL, 3, x'7b7d', 'k5', x'00', 100);
             INSERT INTO deliveries(mutation, placement, remote_key, state, attempts, sent_at,
               outcome) VALUES
               (5, x'a1', NULL, 'pending', 0, NULL, NULL),
               (5, x'a2', 'r', 'failed', 1, 200, x'7b7d');
             INSERT INTO lost_in_restore VALUES ('k1', 1, 50);",
        )
        .unwrap();
        let before = crate::us(jiff::Timestamp::now()) - 1_000_000;
        migrate(&mut c, &OUTBOX_MIGRATIONS[..3]).unwrap();
        assert_eq!(main_version(&c).unwrap(), 3);
        let ended: Vec<Option<i64>> = c
            .prepare("SELECT ended_at FROM deliveries ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(ended[0].is_none() && ended[1] > Some(before), "{ended:?}");
        let rows: Vec<(String, i64, Option<i64>, bool, bool)> = c
            .prepare(
                "SELECT state, attempts, sent_at, outcome IS NOT NULL, sent IS NULL
                 FROM deliveries ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("pending".into(), 0, None, false, true),
                ("failed".into(), 1, Some(200), true, true),
            ]
        );
        let one = |q: &str| -> i64 { c.query_row(q, [], |r| r.get(0)).unwrap() };
        assert_eq!(one("SELECT v FROM meta WHERE k = 'applied'"), 7);
        assert_eq!(
            one("SELECT count(*) FROM mutations WHERE idem_key = 'k5'"),
            1
        );
        assert_eq!(one("SELECT count(*) FROM lost_in_restore"), 1);
        let err = migrate(&mut c, &OUTBOX_MIGRATIONS[..1]).unwrap_err();
        assert!(matches!(
            err.0,
            StoreError::SchemaTooNew {
                found: 3,
                supported: 1
            }
        ));
    }

    /// `OUTBOX_V4` keeps every row of a filled `OUTBOX_V2` or `V3` file;
    /// what of an existing mutation is a change is not known. A binary that
    /// knows only `OUTBOX_V3` refuses the result.
    #[test]
    fn outbox_v4_adds_edits_and_keeps_rows() {
        for from in [2, 3] {
            let mut c = Connection::open_in_memory().unwrap();
            migrate(&mut c, &OUTBOX_MIGRATIONS[..from]).unwrap();
            c.execute_batch(
                "INSERT INTO meta VALUES ('applied', 6), ('durable', 6);
                 INSERT INTO mutations(pos, entity, kind, op, collection, base_rev, patch,
                   idem_key, request_hash, accepted_at) VALUES
                   (5, x'e1', 'event', 'create', x'c0', NULL, x'7b7d', 'k5', x'00', 100),
                   (6, x'e1', 'event', 'update', NULL, 3, x'7b7d', 'k6', x'01', 200);
                 INSERT INTO deliveries(mutation, placement, remote_key, state, attempts, sent_at,
                   outcome, sent) VALUES
                   (5, x'a1', 'r', 'synced', 1, 150, x'7b7d', x'01'),
                   (6, x'a1', NULL, 'pending', 0, NULL, NULL, NULL);",
            )
            .unwrap();
            if from == 3 {
                c.execute(
                    "UPDATE deliveries SET ended_at = 160 WHERE mutation = 5",
                    [],
                )
                .unwrap();
            }
            // Every value of every row, as SQL literals.
            let rows = |c: &Connection, table: &str, cols: &str| -> Vec<String> {
                let quoted: Vec<_> = cols.split(' ').map(|c| format!("quote({c})")).collect();
                let q = format!(
                    "SELECT {} FROM {table} ORDER BY 1",
                    quoted.join(" || ',' || ")
                );
                let mut st = c.prepare(&q).unwrap();
                let rows = st.query_map([], |r| r.get(0)).unwrap();
                rows.collect::<rusqlite::Result<_>>().unwrap()
            };
            let mutations =
                "pos entity kind op collection base_rev patch idem_key request_hash accepted_at";
            let ended = if from == 3 { " ended_at" } else { "" };
            let deliveries = format!(
                "id mutation placement remote_key state attempts sent_at outcome sent{ended}"
            );
            let all = |c: &Connection| {
                let (m, d) = (
                    rows(c, "mutations", mutations),
                    rows(c, "deliveries", &deliveries),
                );
                (m, d, rows(c, "meta", "k"))
            };
            let before = all(&c);
            assert_eq!((before.0.len(), before.1.len()), (2, 2));
            migrate(&mut c, OUTBOX_MIGRATIONS).unwrap();
            assert_eq!(main_version(&c).unwrap(), 4);
            assert_eq!(all(&c), before, "from version {from}");
            assert_eq!(rows(&c, "mutations", "edits"), ["NULL", "NULL"]);
            let err = migrate(&mut c, &OUTBOX_MIGRATIONS[..3]).unwrap_err();
            assert!(matches!(
                err.0,
                StoreError::SchemaTooNew {
                    found: 4,
                    supported: 3
                }
            ));
        }
    }
}
