//! Tenant storage (docs/plan/phase1.md, chapter 3.3).
//!
//! A narrow interface the engine is written against. It contains no merge or
//! scheduling logic: the single tenant writer reads state, decides, and writes
//! the result with one operation. Every write operation is one transaction:
//! after an error nothing of it is visible.
//!
//! Invariants every implementation must keep (checked by the contract tests of K1):
//!
//! 1. A page is written whole, with its cursor, or not at all.
//! 2. A repeated page with the same validators changes no item, entity or
//!    journal entry and does not advance [`Seq`]; it only records that a full
//!    read saw the items (`PageWrite::read`).
//! 3. `Seq` strictly increases and is never reused, not after `prune`, not after a crash.
//! 4. While the full read `r` is active ([`CollectionState::active_read`] is
//!    `Some(r)`), every page written to the collection, whatever its
//!    `PageWrite::read`, marks the keys of its `upserts`, `unchanged` and
//!    `removals` as seen by `r`. So delta pages written between the last page
//!    of the read and `finish_full_read` (a crash, a finish held back by the
//!    mass-deletion guard) count as seen. `finish_full_read(col, r)` is
//!    accepted only after the page with `last` of `r`
//!    ([`CollectionState::read_complete`]) and tombstones only live items of
//!    `col` not seen by `r`.
//! 5. One item per (collection, remote key); one entity per item and one
//!    placement per entity (phase 1).
//! 6. `range` returns occurrences sorted by (`start`, `entity`, `recurrence_id`),
//!    paged, without duplicates across page boundaries.
//!
//! Synchronous on purpose: implementations block on disk; async callers use
//! `spawn_blocking` or a dedicated thread per tenant writer.
//!
//! Restore is not an operation: `musubi-syncd restore` is an offline command
//! that must not run against an open tenant.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::capability::ProviderId;
use crate::error::StoreError;
use crate::id::{AccountId, CollectionId, EntityId, ItemId, PlacementId, ReadId, Seq, TenantId};
use crate::journal::ChangesPage;
use crate::kind::EntityKind;
use crate::placement::{Delivery, Direction, Origin, Projection, Role};
use crate::provider::{Pass, RemoteCollection};
use crate::remote::{Cursor, Raw, RawHash, RemoteKey, Validator};
use crate::time::TimeWindow;

/// A canonical document as stored: validated JSON text, passed through to the
/// API without re-parsing.
pub type CanonicalJson = Box<RawValue>;

/// Factory and life cycle of tenant stores. Implemented by `musubi-store-sqlite`
/// (later PostgreSQL). Called by `musubi-syncd` (admin calls, backup) and by the
/// engine (`open`).
pub trait Storage: Send + Sync {
    /// Handle to one tenant. `'static` so the engine can move it into the
    /// tenant writer's thread or task.
    type Tenant: TenantStore + 'static;

    /// Opens a tenant, migrating its schema lazily if it is older.
    ///
    /// Cheap when the tenant is cached (LRU of open files). Many handles to one
    /// tenant may exist; only the tenant writer calls write operations.
    /// Errors: `NotFound` (no such tenant), `SchemaTooNew` (file from a newer
    /// binary; nothing is changed), `Io`/`Backend`.
    fn open(&self, t: TenantId) -> Result<Self::Tenant, StoreError>;

    /// Creates an empty tenant (files, schema). `AlreadyExists` if present.
    fn create_tenant(&self, t: TenantId) -> Result<(), StoreError>;

    /// Closes and deletes all files of the tenant, including `outbox.db` and
    /// WAL files. `NotFound` if absent.
    fn delete_tenant(&self, t: TenantId) -> Result<(), StoreError>;

    /// Consistent online snapshot of the tenant into the directory `dest`
    /// (backup API, not a file copy): first `main.db`, then `outbox.db` (phase 3).
    /// Writes may continue meanwhile. `dest` must exist and be empty.
    fn backup(&self, t: TenantId, dest: &Path) -> Result<BackupInfo, StoreError>;
}

/// One tenant's data plane (`main.db`).
///
/// Reads take `&self`, run concurrently with the writer and use short read
/// transactions; results are bounded (`limit`) or paged. Writes take `&mut self`
/// and are called only by the tenant writer of the engine.
pub trait TenantStore: Send {
    /// Last committed journal position (`Seq(0)` for an empty tenant).
    fn head(&self) -> Result<Seq, StoreError>;

    /// All collections of the tenant, including those marked gone.
    fn collections(&self) -> Result<Vec<CollectionState>, StoreError>;

    /// An entity; `None` if it never existed (a deleted one is returned with
    /// `tombstone` until pruned).
    fn entity(&self, id: EntityId, inc: Include) -> Result<Option<EntityView>, StoreError>;

    /// An item, with its raw content if `inc.raw`.
    fn item(&self, id: ItemId, inc: Include) -> Result<Option<ItemView>, StoreError>;

    /// State of the items with these keys in `col`, for the writer's decision
    /// "unchanged / changed / new". Keys without an item are left out; order unspecified.
    fn items_by_remote(
        &self,
        col: CollectionId,
        keys: &[RemoteKey],
    ) -> Result<Vec<ItemState>, StoreError>;

    /// The items of `col`, tombstones included, whose [`Versions::check_at`]
    /// is not after `now`, earliest first, at most `limit`.
    fn checks_due(
        &self,
        col: CollectionId,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<RemoteKey>, StoreError>;

    /// The earliest [`Versions::check_at`] of the items of `col`.
    fn next_check(&self, col: CollectionId) -> Result<Option<Timestamp>, StoreError>;

    /// Whether the collection of a placement is gone at the provider or purged
    /// ([`TenantStore::purge_collection`]), which tombstones the placement.
    /// `false` for an unknown one: pruned, or never projected.
    fn collection_gone(&self, p: PlacementId) -> Result<bool, StoreError>;

    /// The live items of `col` that are exceptions of one of the series
    /// `masters` (their correlation `uid` is the master's key, their own key
    /// another), as (exception key, master key). Order unspecified.
    fn exceptions_of(
        &self,
        col: CollectionId,
        masters: &[RemoteKey],
    ) -> Result<Vec<(RemoteKey, RemoteKey)>, StoreError>;

    /// The key of the exception of the series `master` of `col` (as in
    /// [`TenantStore::exceptions_of`]) for its occurrence `at`: a live one
    /// first, else the last one deleted and not pruned yet.
    fn exception_at(
        &self,
        col: CollectionId,
        master: &RemoteKey,
        at: Timestamp,
    ) -> Result<Option<RemoteKey>, StoreError>;

    /// The [`PendingException`]s of the placements in `col`, by placement and
    /// occurrence. `Corrupt` for a row in a state this version does not know.
    fn pending_exceptions(&self, col: CollectionId) -> Result<Vec<PendingException>, StoreError>;

    /// Writes `w` in one transaction, for exceptions that change without a
    /// page of the provider ([`PageWrite::exceptions`]).
    fn write_exceptions(&mut self, w: &[ExceptionWrite]) -> Result<(), StoreError>;

    /// The live items of `col` that are exceptions of a series that is not live
    /// there: its master is tombstoned or was never stored. In key order,
    /// without raw content; provisional items are left out.
    fn stray_exceptions(&self, col: CollectionId) -> Result<Vec<ItemView>, StoreError>;

    /// Occurrences overlapping `q.window`, one page.
    fn range(&self, q: &RangeQuery) -> Result<RangePage, StoreError>;

    /// Journal entries with `seq > since`, at most `limit`.
    /// `CursorTooOld` if `since` is older than the pruned journal.
    fn changes(&self, since: Seq, limit: u32) -> Result<ChangesPage, StoreError>;

    /// Live items of `col` not seen by the full read `read` so far: how many
    /// `finish_full_read` would delete. Used by the mass-deletion guard.
    fn unseen_count(&self, col: CollectionId, read: ReadId) -> Result<u64, StoreError>;

    /// Keys of the live items of `col` not seen by the full read `read`, in key
    /// order, starting after `after`, at most `limit` (keyset paging).
    ///
    /// The mass-deletion guard re-reads them with
    /// [`crate::provider::Provider::fetch`]. Objects that still exist are
    /// marked seen with `apply_page` (`read: Some(read)`, `cursor: None`,
    /// `last: false`, the keys in `unchanged` or, if changed, in `upserts`);
    /// the rest are deleted by `finish_full_read`.
    fn unseen(
        &self,
        col: CollectionId,
        read: ReadId,
        after: Option<&RemoteKey>,
        limit: u32,
    ) -> Result<Vec<RemoteKey>, StoreError>;

    /// Items of `col` (tombstones and provisional items included, until
    /// pruned) in key order, starting after `after`, at most `limit` (keyset
    /// paging: a full page continues after its last key), without raw content;
    /// `None` if `col` does not exist. Each page is one snapshot, but paging is
    /// complete only for items whose key stays put: a provisional item that
    /// gets its provider key, or an echo that swaps keys, between two pages
    /// can be skipped or listed twice.
    fn items(
        &self,
        col: CollectionId,
        after: Option<&RemoteKey>,
        limit: u32,
    ) -> Result<Option<Vec<ItemView>>, StoreError>;

    /// Series whose occurrence index ends before `until` and that continue past
    /// it, oldest index first, at most `limit`. Used to move the index horizon.
    fn series_to_extend(&self, until: Timestamp, limit: u32) -> Result<Vec<SeriesRef>, StoreError>;

    /// Size and checkpoint metrics (phase 0 condition 8).
    fn stats(&self) -> Result<StoreStats, StoreError>;

    /// Live entities of `kind` with a placement in one of `collections`, in
    /// [`EntityId`] order, starting after `after`, at most `limit` (keyset
    /// paging: a full page continues after its last id). Never tombstones,
    /// never entities of another kind. With `inc.placements` the views carry
    /// their placements; `inc.raw` is ignored (entities have no raw layer).
    /// Reads tasks, contacts and groups (docs/plan/phase2.md 4.1).
    fn list_entities(
        &self,
        kind: EntityKind,
        collections: &[CollectionId],
        after: Option<EntityId>,
        limit: u32,
        inc: Include,
    ) -> Result<Vec<EntityView>, StoreError>;

    /// Live items of `kind` in `collections` whose stored schema or mapping
    /// version differs from `schema_version` or `mapping_version`, in
    /// [`ItemId`] order, starting after `after`, at most `limit`, each with its
    /// raw content. Input of the re-decode after a version change
    /// (docs/plan/phase2.md 10, point 1). Mapping versions are per provider,
    /// so the caller passes the collections of one provider. Provisional items
    /// are left out: their raw content is ours, not the provider's.
    fn stale_items(
        &self,
        kind: EntityKind,
        collections: &[CollectionId],
        schema_version: u32,
        mapping_version: u32,
        after: Option<ItemId>,
        limit: u32,
    ) -> Result<Vec<ItemView>, StoreError>;

    /// Schema and mapping version the re-decode of `kind` items of `provider`
    /// last completed with ([`TenantStore::set_redecoded`]), `None` if it never
    /// completed. The engine re-decodes when this differs from the current
    /// versions (docs/plan/phase2.md 10, point 1).
    fn redecoded(
        &self,
        provider: &ProviderId,
        kind: EntityKind,
    ) -> Result<Option<(u32, u32)>, StoreError>;

    /// Records that every stored `kind` item of `provider` is decoded with
    /// `schema` and `mapping`. The engine writes it only after the last page of
    /// a re-decode succeeded, so an interrupted one runs again on the next
    /// start. Both versions are written in one transaction.
    fn set_redecoded(
        &mut self,
        provider: &ProviderId,
        kind: EntityKind,
        schema: u32,
        mapping: u32,
    ) -> Result<(), StoreError>;

    /// Records the result of discovery for one account: adds new collections
    /// (assigning [`CollectionId`]s), updates changed ones and, only if
    /// `d.complete`, marks the account's collections missing from the list as
    /// gone. Journal entries for changed collections.
    fn apply_discovery(&mut self, d: &DiscoveryWrite) -> Result<(), StoreError>;

    /// Writes one ingested page and its cursor in one transaction: raw bodies
    /// (by hash, existing hash = no write), items, entities and placements
    /// (new ones get fresh ids), occurrences, journal and cursor. Returns the
    /// head after the commit (unchanged if nothing changed).
    ///
    /// Full-read bookkeeping (invariant 4), in this order:
    /// - `p.read == Some(r)` with no active read starts `r` (it must be greater
    ///   than `last_read`); with an active read `a < r` it replaces `a`, whose
    ///   seen-marks are dropped (a full read restarted after `CursorExpired`).
    ///   `r` older than the active read or not above `last_read` is
    ///   `StaleRead`, and nothing is written.
    /// - While a read is active, all keys of the page are marked seen by it,
    ///   whatever `p.read` says.
    /// - `p.last` on a page of the active read sets
    ///   [`CollectionState::read_complete`].
    ///
    /// A page that changes nothing (no object, the stored cursor, no active
    /// read, no error to clear) writes nothing to the disk.
    ///
    /// `NotFound` if the collection does not exist.
    fn apply_page(&mut self, p: &PageWrite) -> Result<Seq, StoreError>;

    /// Re-decodes items of `col` from their stored raw content: replaces
    /// canonical form, versions, correlation and occurrences of the item with
    /// each `w.key`, without a new raw body, validator or cursor. A write whose
    /// `raw_hash` no longer matches the stored one (the item changed since it
    /// was read) and a key without a live item are skipped. A journal entry
    /// only where the canonical form changed; returns the head (unchanged if
    /// none did). `NotFound` if the collection does not exist.
    fn redecode(&mut self, col: CollectionId, items: &[ItemWrite]) -> Result<Seq, StoreError>;

    /// Ends the full read `read` of `col`: tombstones live items it did not see
    /// (their entities and occurrences with them), clears
    /// [`CollectionState::active_read`] and `read_complete` and sets
    /// `last_read`. Returns the head. `StaleRead` if `read` is not the active
    /// read or its last page has not been written.
    ///
    /// Phase 1 only: with one placement per entity, an absent item tombstones
    /// its entity. With several placements (phase 3 and 4) absence detaches
    /// the placement and the entity stays (proposal 12.7).
    fn finish_full_read(&mut self, col: CollectionId, read: ReadId) -> Result<Seq, StoreError>;

    /// Drops a collection the engine no longer syncs (gone from a complete
    /// discovery and confirmed, or its account is being removed): tombstones
    /// all its items with their entities and occurrences, writes the journal
    /// entries and deletes the collection. Its [`CollectionId`] is never reused.
    /// Returns the head.
    fn purge_collection(&mut self, col: CollectionId) -> Result<Seq, StoreError>;

    /// Sets the engine-maintained status of a collection (coverage, last error).
    fn set_collection_state(
        &mut self,
        col: CollectionId,
        s: &CollectionStatus,
    ) -> Result<(), StoreError>;

    /// Sets the error of all of `cols` in one transaction and nothing else of
    /// their status. `NotFound`, with none of them changed, if one does not
    /// exist.
    fn set_collection_errors(
        &mut self,
        cols: &[CollectionId],
        e: &CollectionError,
    ) -> Result<(), StoreError>;

    /// Forgets the delta cursor of `col`, so its next sync is a full read.
    /// A full read already under way keeps its resume position and is not
    /// restarted: `false` then, `true` when a cursor (or none) was dropped.
    /// `NotFound` if the collection does not exist.
    fn drop_cursor(&mut self, col: CollectionId) -> Result<bool, StoreError>;

    /// Replaces [`CollectionState::push_resource`] of `col` (the Google
    /// calendar `resourceId`, written after the first successful watch).
    /// Never cleared except by [`TenantStore::purge_collection`].
    /// `NotFound` if the collection does not exist.
    fn set_push_resource(&mut self, col: CollectionId, resource: &str) -> Result<(), StoreError>;

    /// Appends occurrences to series whose index horizon moved. An extension
    /// whose `from` no longer matches the stored horizon (the series was
    /// re-indexed meanwhile) is skipped.
    fn extend_occurrences(&mut self, w: &OccurrenceWrite) -> Result<(), StoreError>;

    /// Whether a prune at `now` of what is older than `older_than` can trust
    /// the clock; records `now` as the last run. A finding skips one run: the
    /// next one, unless its clock went back again, gets
    /// [`PruneClock::Steady`], so a node that was off for longer than the
    /// retention goes on pruning.
    fn prune_clock(
        &mut self,
        now: Timestamp,
        older_than: Timestamp,
    ) -> Result<PruneClock, StoreError>;

    /// One bounded transaction of a prune, starting with
    /// `PruneStep::default()` and going on with [`PruneInfo::next`] until it is
    /// `None`; other writes may run between two steps, and a prune cut short
    /// starts over. Removes what is older than `older_than`:
    /// - journal entries, never making `Seq` values reusable;
    /// - tombstones, unless a delivery of their entity may still reach the
    ///   provider ([`TenantStore::outstanding`]) or a row that stays refers to
    ///   them;
    /// - conflicts resolved before it, once no mutation they settle may still
    ///   reach the provider; an open conflict always stays;
    /// - mutations whose deliveries all ended before it, at least one in a
    ///   conflict or a failure no new sign-in revives (the accept log prunes
    ///   the others itself);
    ///
    /// and raw bodies no item refers to any more, whatever their age.
    fn prune(&mut self, older_than: Timestamp, step: PruneStep) -> Result<PruneInfo, StoreError>;

    /// Where the projection of `outbox.db` into `main.db` stands.
    fn projection(&self) -> Result<ProjectionState, StoreError>;

    /// Accepted mutations with a position above `after`, in position order, at
    /// most `limit` (reads `outbox.db`). The tenant writer projects them,
    /// starting after the stored projection watermark (`meta.projected`) when
    /// it opens the tenant (replay) and before the first page of ingest.
    fn unprojected(&self, after: Pos, limit: u32) -> Result<Vec<Mutation>, StoreError>;

    /// Accepted mutations of `entity` with a delivery that may still reach
    /// the provider (`pending`, `sent`, `uncertain`, or `failed` for a
    /// reason in [`REVIVABLE`]), in position order
    /// (reads `outbox.db`): what the entity holds on top of its raw layer,
    /// replayed by a compensating projection.
    fn outstanding(&self, entity: EntityId) -> Result<Vec<Mutation>, StoreError>;

    /// Projection step 1 (docs/plan/phase3.md 4.1), through the outbox: the
    /// deliveries of the mutations `recomputed` are `d`. Every delivery in `d`
    /// was created by the apply of its `Accept` (`Corrupt` otherwise: phase 3
    /// derives no deliveries, risk R10) and keeps its state and outcome; the
    /// `pending` deliveries of `recomputed` that `d` no longer lists are
    /// cancelled; one transaction. The mutations in `stale` (accepted, but no
    /// longer applicable to the entity) keep their key taken and the loss
    /// visible. Their existing deliveries that cannot have reached the
    /// provider (`pending`, `failed` for a reason in [`REVIVABLE`]) become
    /// `conflict`; a `sent` or `uncertain` one may have reached it and is
    /// only flagged [`DueDelivery::stale`]: the delivery worker settles it as
    /// `conflict` once `locate` (or, for `uncertain`, the application) has
    /// resolved it (docs/plan/phase3.md 4.2). Other deliveries never change.
    fn insert_deliveries(
        &mut self,
        recomputed: &[Pos],
        d: &[DeliveryWrite],
        stale: &[Pos],
    ) -> Result<(), StoreError>;

    /// The stale marks of `stale` alone ([`TenantStore::insert_deliveries`]
    /// without deliveries), after `main.db` has committed the conflict rows
    /// that name these mutations ([`ConflictRow::mutations`]).
    fn mark_stale(&mut self, stale: &[Pos]) -> Result<(), StoreError>;

    /// Projection step 2 into `main.db`, in one transaction: revisions,
    /// journal, placements with provisional items, and the watermark
    /// `meta.projected = w.through`. A write whose `through` is not above the
    /// stored watermark was projected before (a replay after a crash) and
    /// writes nothing; one without `through` (a compensating projection)
    /// always writes and keeps the watermark. Returns the head.
    fn project(&mut self, w: &ProjectionWrite) -> Result<Seq, StoreError>;

    /// Deliveries in state `pending`, `sent` or `uncertain` whose mutation is
    /// at or below the projection watermark, at most `limit` (reads
    /// `outbox.db`). Called by the delivery worker.
    ///
    /// A delivery whose [`Settled`] is in `main.db` has ended as [`Answer`]
    /// says, here and in every read of deliveries below, also while its
    /// `Outcome` is not in the outbox.
    fn due_deliveries(&self, limit: u32) -> Result<Vec<DueDelivery>, StoreError>;

    /// The deliveries whose [`Settled`] is in `main.db` and whose `Outcome` is
    /// not in the outbox, in position order, with the state and the outcome
    /// `main.db` ends them with: the delivery worker records it, so that the
    /// outbox can prune them.
    fn unrecorded(&self) -> Result<Vec<DueDelivery>, StoreError>;

    /// Every delivery in state `sent` of an entity of `kind`, in position
    /// order (reads `outbox.db`): what may have reached the provider without
    /// a recorded answer.
    fn sent_deliveries(&self, kind: EntityKind) -> Result<Vec<DueDelivery>, StoreError>;

    /// The accepted mutation at `pos`, `None` if the outbox does not have it
    /// (not applied yet, pruned, or another tenant's position; reads `outbox.db`).
    fn mutation(&self, pos: Pos) -> Result<Option<Mutation>, StoreError>;

    /// Every delivery of `mutation`, whatever its state (reads `outbox.db`).
    fn deliveries_of(&self, mutation: Pos) -> Result<Vec<DueDelivery>, StoreError>;

    /// Whether a restore lost this tenant's mutation at `pos`, which the
    /// outbox does not have (docs/plan/phase3.md 3.5; reads `outbox.db`).
    /// Another tenant's position is not lost here.
    fn lost_in_restore(&self, pos: Pos) -> Result<bool, StoreError>;

    /// The `failed` deliveries whose outcome reason ([`OutcomeBody::outcome`]
    /// `{"reason": …}`) is in [`REVIVABLE`] (reads `outbox.db`): what a new
    /// login or consent revives (docs/plan/phase3.md 5.2).
    fn revivable(&self) -> Result<Vec<DueDelivery>, StoreError>;

    /// The open (unresolved) `conflicts` rows of `entity` with their ids,
    /// oldest first.
    fn conflicts(&self, entity: EntityId) -> Result<Vec<(u64, ConflictRow)>, StoreError>;

    /// The positions among `positions` whose mutation a `conflicts` row
    /// settles ([`ConflictRow::mutations`]), resolved or not (reads
    /// `main.db`). The delivery worker settles their deliveries `conflict`:
    /// the rows commit in `main.db` before the stale marks in `outbox.db`,
    /// so after a crash between the two only the rows tell.
    fn conflicted(&self, positions: &[Pos]) -> Result<Vec<Pos>, StoreError>;

    /// The `conflicts` row `id` and whether it is resolved; `None` without one.
    fn conflict(&self, id: u64) -> Result<Option<(ConflictRow, bool)>, StoreError>;

    /// Marks the open `conflicts` row `id` resolved (the application decided,
    /// docs/plan/phase3.md K9); `false` if it is not open.
    fn resolve_conflict(&mut self, id: u64) -> Result<bool, StoreError>;
}

/// Failure reasons of a delivery that a new sign-in or consent revives
/// (docs/plan/phase3.md 5.2): nothing reached the provider, and the mutation
/// is still on its way ([`TenantStore::outstanding`]).
pub const REVIVABLE: &[&str] = &["reauth_required", "missing_scope"];

/// Where the projection of a tenant stands ([`TenantStore::projection`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionState {
    /// `main.db` `meta.projected`: every mutation at or below it is projected.
    pub projected: Pos,
    /// `outbox.db` `meta.applied`: every accept-log record of the tenant at
    /// or below it is in the outbox.
    pub applied: Pos,
    /// `outbox.db` `meta.restored_at_pos`: positions at or below it are
    /// settled by a restore (docs/plan/phase3.md 3.5).
    pub restored_at_pos: Pos,
}

/// Position in the accept log, and the id of the mutation accepted there:
/// global for the node, increasing, never reused, not even after rotation
/// (docs/plan/phase3.md 4.1).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Pos(pub u64);

/// An accepted mutation as `outbox.db` stores it.
#[derive(Debug, Clone)]
pub struct Mutation {
    /// Its position in the accept log.
    pub pos: Pos,
    /// The entity it changes (for a create: the new entity's id).
    pub entity: EntityId,
    /// The entity's kind.
    pub kind: EntityKind,
    /// What it does.
    pub op: MutationOp,
    /// Revision the client based it on; `None` for a create.
    pub base_rev: Option<u64>,
    /// The [`crate::write::KindWrite::Patch`] of `kind` as canonical JSON:
    /// its `serde_json` text, keys sorted. `{}` for a delete.
    pub patch: CanonicalJson,
    /// The parts of the patch that changed the entity as the accept path saw
    /// it, as JSON pointers into the entity after it (without the leading
    /// `/`; one that ends in `/-` names a list that lost an item): what else
    /// the patch holds only repeats a value. `None` when nobody can say it:
    /// accepted by an older version, or repeating a value of such a mutation
    /// that was still on its way. A create changes all it has.
    pub edits: Option<Vec<String>>,
    /// When the accept path took it ([`AcceptBody::at`]).
    pub accepted_at: Timestamp,
}

/// What a [`Mutation`] does to its entity (docs/plan/phase3.md 5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationOp {
    /// Creates the entity with one primary placement in `collection`.
    Create {
        /// The target collection.
        collection: CollectionId,
    },
    /// Applies the patch: fields, one occurrence, an RSVP.
    Update,
    /// Deletes the entity everywhere.
    Delete,
}

/// Input of [`TenantStore::insert_deliveries`]: one placement to deliver a
/// mutation to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryWrite {
    /// The mutation.
    pub mutation: Pos,
    /// The placement.
    pub placement: PlacementId,
    /// Remote key reserved for a create (derived from the placement id);
    /// `None` for a delivery to an existing item.
    pub remote_key: Option<RemoteKey>,
}

/// Input of [`TenantStore::project`].
#[derive(Debug, Clone)]
pub struct ProjectionWrite {
    /// The new watermark: every mutation at or below it is projected. `None`
    /// for a compensating projection, which moves no watermark.
    pub through: Option<Pos>,
    /// New state of every entity the mutations up to `through` changed.
    pub entities: Vec<EntityProjection>,
    /// Losing values to record in `conflicts` (docs/plan/phase3.md 5.2): of
    /// a mutation that no longer applies to its entity, or of a merge. Each
    /// row's placement, tombstoned or not, gets delivery `conflict` (after
    /// `entities` marked it `pending`); a later projection of the entity
    /// marks it `pending` again while the row stays open until the
    /// application resolves it.
    pub conflicts: Vec<ConflictRow>,
    /// What the delivery worker learnt of placements from the provider.
    pub placements: Vec<PlacementWrite>,
}

/// One row of `main.db` `conflicts`: the losing value of `field`.
#[derive(Debug, Clone)]
pub struct ConflictRow {
    /// The entity.
    pub entity: EntityId,
    /// The placement whose delivery lost; `None` for every placement the
    /// entity had (a deleted entity lists none). An entity that never had a
    /// placement gets no row (`conflicts.placement` is per placement): its
    /// mutations only meet each other, never a provider.
    ///
    /// Phase 4 (several placements per entity) must name the placements
    /// whose delivery lost: `None` then would blame placements that never
    /// carried the mutation.
    pub placement: Option<PlacementId>,
    /// JSON pointer of the field (without the leading `/`); `""` for the
    /// whole entity (an update against a delete, a delete against an update).
    pub field: String,
    /// Our value; `None` when absent (removed or deleted).
    pub ours: Option<CanonicalJson>,
    /// The provider's value; `None` when absent.
    pub theirs: Option<CanonicalJson>,
    /// The value both started from; `None` when absent or unknown.
    pub base: Option<CanonicalJson>,
    /// When it was decided.
    pub at: Timestamp,
    /// The mutations this loss leaves with nothing to deliver: their
    /// deliveries end `conflict` ([`TenantStore::conflicted`]). Empty when
    /// the mutations still deliver what did not lose, and for a row written
    /// before `main.db` recorded them (schema 4).
    pub mutations: Vec<Pos>,
}

/// What a delivery learnt of one placement ([`ProjectionWrite::placements`]).
#[derive(Debug, Clone)]
pub struct PlacementWrite {
    /// The placement.
    pub placement: PlacementId,
    /// The provider's state of its item, stored as the raw layer (the
    /// canonical view is the entity's): after an applied write the echo of
    /// that state in a delta is a no-op. Clears `provisional` and counts as
    /// seen by the collection's active full read.
    pub stored: Option<StoredObject>,
    /// The provider no longer has the item: item, placement and entity are
    /// tombstoned.
    pub gone: bool,
    /// New [`Versions`] of its item; `None` keeps the stored ones.
    pub versions: Option<Versions>,
    /// New `placements.delivered_hash`.
    pub delivered_hash: Option<RawHash>,
    /// New delivery state of the placement.
    pub delivery: Option<Delivery>,
    /// The deliveries to this placement this write ends.
    pub settled: Vec<Settled>,
}

/// The end of a delivery, stored in the transaction of the state it leaves
/// ([`PlacementWrite::settled`]): the provider's state after a write, the
/// entity without the edit after a refusal. Durable with that state, it proves
/// the end before the `Outcome` in the accept log is, so nobody sees one
/// without the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// The mutation; its position is never used again.
    pub mutation: Pos,
    /// How it ended.
    pub answer: Answer,
}

/// See [`Settled`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The provider has it: `synced`.
    Applied {
        /// [`SentBody::sent_at`] of the send the provider answered, so that it
        /// proves nothing about another one.
        sent_at: Timestamp,
    },
    /// Refused for good, so never sent again: `failed`.
    Refused {
        /// [`OutcomeBody::outcome`], as JSON text.
        outcome: String,
    },
}

/// A provider's state of an item ([`PlacementWrite::stored`]).
#[derive(Debug, Clone)]
pub struct StoredObject {
    /// Its remote key (a provider that ignores the client key, Google
    /// Tasks, names the created object itself).
    pub key: RemoteKey,
    /// Its validator.
    pub validator: Validator,
    /// Its raw content.
    pub raw: Raw,
    /// The decoder versions it was read with, as an [`ItemWrite`] has them:
    /// the echo of the same validator is then current and changes nothing.
    pub schema_version: u32,
    /// See `schema_version`.
    pub mapping_version: u32,
}

/// One entity in a [`ProjectionWrite`].
#[derive(Debug, Clone)]
pub struct EntityProjection {
    /// The entity.
    pub entity: EntityId,
    /// Its kind.
    pub kind: EntityKind,
    /// Its revision after the mutations.
    pub rev: u64,
    /// Its canonical document after the mutations; `None` tombstones it.
    pub canonical: Option<CanonicalJson>,
    /// Its occurrence index, replacing the previous one.
    pub occurrences: Occurrences,
    /// Set when a mutation created the entity: its placement and item.
    pub created: Option<ProvisionalItem>,
}

/// The item of a created entity before the provider confirmed it
/// (`items.provisional = 1`). The echo of the create in a delta finds it by
/// (`collection`, `key`) and replaces its raw content and validator.
#[derive(Debug, Clone)]
pub struct ProvisionalItem {
    /// The placement, [`created_placement`].
    pub placement: PlacementId,
    /// The item, [`created_item`].
    pub item: ItemId,
    /// Target collection.
    pub collection: CollectionId,
    /// Reserved remote key.
    pub key: RemoteKey,
    /// Our encoded body, stored as the raw layer with an empty validator.
    pub raw: Raw,
    /// [`Raw::hash`] of `raw`.
    pub raw_hash: RawHash,
    /// [`crate::kind::Kind::SCHEMA_VERSION`] of the entity's canonical form.
    pub schema_version: u32,
    /// [`crate::provider::Codec::MAPPING_VERSION`] of the encoding codec.
    pub mapping_version: u32,
}

/// State of one delivery row in `outbox.db` (`deliveries.state`). Not
/// [`Delivery`], the summary state of a placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Waits to be sent.
    Pending,
    /// `Sent` is durable and no outcome is; after a restart it is uncertain.
    Sent,
    /// The provider applied it.
    Synced,
    /// Conflicted after the last merge round.
    Conflict,
    /// Failed for good.
    Failed,
    /// The outcome is unknown; `locate` decides.
    Uncertain,
    /// A later projection no longer needs it.
    Cancelled,
}

/// One row of [`TenantStore::due_deliveries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDelivery {
    /// Row id.
    pub id: u64,
    /// The mutation.
    pub mutation: Pos,
    /// The placement.
    pub placement: PlacementId,
    /// Remote key reserved for a create.
    pub remote_key: Option<RemoteKey>,
    /// `Pending`, `Sent` or `Uncertain` (`Failed` from
    /// [`TenantStore::revivable`]).
    pub state: DeliveryState,
    /// [`SentBody::write`] of the last `Sent`.
    pub sent: Option<String>,
    /// [`OutcomeBody::outcome`] of the last outcome, as JSON text.
    pub outcome: Option<String>,
    /// The mutation no longer applies to its entity; a `sent` or `uncertain`
    /// delivery is settled as `conflict` once resolved
    /// ([`TenantStore::insert_deliveries`]).
    pub stale: bool,
    /// Sends so far.
    pub attempts: u32,
    /// When the last `Sent` was recorded.
    pub sent_at: Option<Timestamp>,
    /// The mutation's entity.
    pub entity: EntityId,
    /// The entity's kind.
    pub kind: EntityKind,
}

/// What to include in a view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Include {
    /// Placements of an entity.
    pub placements: bool,
    /// Raw content of an item.
    pub raw: bool,
}

/// A collection as stored.
#[derive(Debug, Clone)]
pub struct CollectionState {
    /// Our id.
    pub id: CollectionId,
    /// Owning account.
    pub account: AccountId,
    /// Last discovered metadata.
    pub remote: RemoteCollection,
    /// Stored resume position (mid-pass during a full read, otherwise the delta cursor).
    pub cursor: Option<Cursor>,
    /// Full read in progress: started by a page with `read: Some(id)`,
    /// `finish_full_read` not yet called.
    pub active_read: Option<ReadId>,
    /// The page with `last` of `active_read` has been written: all pages are
    /// in, only `finish_full_read` is pending (possibly held by the
    /// mass-deletion guard). After a restart the engine finishes the read if
    /// this is set, and otherwise resumes it with `cursor` and `active_read`.
    pub read_complete: bool,
    /// Last finished full read. A new read uses a larger id.
    pub last_read: Option<ReadId>,
    /// Engine-maintained status.
    pub status: CollectionStatus,
    /// Missing from the last complete discovery. Its items stay until the
    /// engine drops it with [`TenantStore::purge_collection`].
    pub gone: bool,
    /// Google calendar `resourceId` of the push channel, written by the engine
    /// with [`TenantStore::set_push_resource`] after the first successful
    /// watch. Lets the engine stop a lone pending channel when the collection
    /// is removed. `None` until written; kept across channel swaps and cleared
    /// only by [`TenantStore::purge_collection`].
    pub push_resource: Option<String>,
}

/// Engine-maintained status of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CollectionStatus {
    /// What part of the collection has been read.
    pub coverage: Coverage,
    /// Last error, cleared on success.
    pub error: Option<CollectionError>,
    /// End of the last successful read of any pass (proposal 3.1). Older than
    /// that if the reads since found nothing: see [`PageWrite::synced_at`].
    pub synced_at: Option<Timestamp>,
    /// End of the last finished full read.
    pub full_read_at: Option<Timestamp>,
}

/// What part of a collection has been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Coverage {
    /// Nothing yet.
    #[default]
    None,
    /// Only the initial window.
    Window(TimeWindow),
    /// A full read finished; deltas keep it current.
    Full,
}

/// Last error of a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionError {
    /// Human-readable message (no tokens, no personal data).
    pub message: String,
    /// When it happened.
    pub at: Timestamp,
    /// From [`crate::error::SyncError::Permanent`]: not retried automatically.
    pub permanent: bool,
}

/// Input of [`TenantStore::apply_discovery`].
#[derive(Debug, Clone)]
pub struct DiscoveryWrite {
    /// The account the list belongs to.
    pub account: AccountId,
    /// The listed collections, matched to stored ones by `remote`.
    pub collections: Vec<RemoteCollection>,
    /// The list is complete ([`crate::provider::Provider::discover`] returned `Ok`).
    pub complete: bool,
}

/// Input of [`TenantStore::apply_page`]: the writer's decisions for one page.
/// Everything expensive (decode, hash, occurrence expansion) is computed before.
#[derive(Debug, Clone)]
pub struct PageWrite {
    /// Target collection.
    pub collection: CollectionId,
    /// Pass of the page.
    pub pass: Pass,
    /// `Some` on pages of a full read (and on the guard's re-marking pages):
    /// starts or continues that read. Pages written while a read is active are
    /// marked seen by it even with `None` ([`TenantStore::apply_page`]).
    pub read: Option<ReadId>,
    /// The page ends its pass ([`crate::provider::ChangePage::last`]). On a
    /// page of the active full read it sets [`CollectionState::read_complete`];
    /// `false` never clears it.
    pub last: bool,
    /// New cursor, stored in the same transaction. `None` keeps the stored one.
    pub cursor: Option<Cursor>,
    /// Set on the page that ends a delta: the sync worked at this time. Stored
    /// as [`CollectionStatus::synced_at`] with the page, which also clears
    /// [`CollectionStatus::error`], so the state never tells of rows that are
    /// not there. A page that has nothing else to write does not store the
    /// time.
    pub synced_at: Option<Timestamp>,
    /// New or changed objects.
    pub upserts: Vec<ItemWrite>,
    /// Keys received with an unchanged validator or raw hash: nothing is written
    /// for them except the seen-mark of `read`.
    pub unchanged: Vec<RemoteKey>,
    /// Keys the provider reported deleted: their items, entities and
    /// occurrences are tombstoned. Unknown keys are ignored.
    pub removals: Vec<RemoteKey>,
    /// Losing values of the merges of incoming changes with mutations still
    /// on their way (docs/plan/phase3.md 5.2), written with the page.
    pub conflicts: Vec<ConflictRow>,
    /// The merged state of the upserted entities with mutations still on
    /// their way, written over what the upserts gave them (an upsert stores
    /// the provider's state in `items.observed` and the entity alike).
    pub merged: Vec<EntityProjection>,
    /// New [`Versions`] of items, matched by key once the upserts and
    /// removals are written. An unknown key is ignored.
    pub versions: Vec<(RemoteKey, Versions)>,
    /// Changes of the pending exceptions the page settles, written with it.
    pub exceptions: Vec<ExceptionWrite>,
}

/// A changed occurrence of a series that a write of ours makes an object of its
/// own at a provider that keeps exceptions apart. Recorded before that write,
/// it tells which object at the provider the occurrence becomes, until the
/// object is an item here and the occurrence has left the series.
#[derive(Debug, Clone)]
pub struct PendingException {
    /// The placement of the series.
    pub placement: PlacementId,
    /// The entity of the series.
    pub entity: EntityId,
    /// The last mutation the write carries: later ones are not in `wanted`.
    pub mutation: Pos,
    /// The member of `recurrenceOverrides` the object takes over.
    pub occurrence: String,
    /// The provider's key of the object, in the collection of the placement.
    pub key: RemoteKey,
    /// The content the provider is to hold there, in the form the codec of the
    /// provider compares. Whole, so that it holds whatever becomes of the series.
    pub wanted: CanonicalJson,
    /// How far it got.
    pub state: ExceptionState,
}

/// How far a [`PendingException`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExceptionState {
    /// The write may have reached the provider.
    Sent,
    /// The provider confirmed the write; the object is no item here yet.
    Written,
    /// The object is an item here and the occurrence left the series, while
    /// `mutation` may still be replayed over the provider's state.
    Handed,
    /// As `Handed`, but the object has someone else's content: ours of the
    /// occurrence is a conflict.
    Lost,
}

/// A change of the pending exceptions.
#[derive(Debug, Clone)]
pub enum ExceptionWrite {
    /// Stores the row, over one of the same placement and occurrence.
    Put(PendingException),
    /// Removes the row of `occurrence`; none is fine.
    Remove {
        /// The placement of the series.
        placement: PlacementId,
        /// The member of `recurrenceOverrides`.
        occurrence: String,
    },
}

/// What is known of the versions an item went through at the provider, kept
/// for an item whose state came from a direct answer: the answer to a write
/// or to a read of that item alone. A listing may lag behind such an answer,
/// so it does not overrule one. A version is a validator, or `""` for "the
/// provider does not have the item".
///
/// Stored as JSON that refuses unknown fields: an older binary would drop one
/// it does not know, so a new field takes a new schema version of `main.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Versions {
    /// Versions the stored one replaced, oldest first, at most
    /// [`Versions::PAST`]. Those that listings gave and replaced are left out.
    pub past: Vec<Validator>,
    /// A version was dropped from `past` at that bound: one not in `past` may
    /// have been replaced too.
    pub dropped: bool,
    /// When the direct answer that gave the stored version was recorded;
    /// `None` if a listing gave it since.
    pub at: Option<Timestamp>,
    /// The provider showed the stored version after the answer that gave it.
    pub confirmed: bool,
    /// Direct reads in a row that showed one of `past` instead.
    pub checks: u32,
    /// When the item is to be read directly again.
    #[serde(skip)]
    pub check_at: Option<Timestamp>,
}

impl Versions {
    /// How many replaced versions are remembered: enough that few items ever
    /// drop one, at some 80 bytes each at most.
    pub const PAST: usize = 32;

    /// Records that `was` was replaced by `now`, the version stored next.
    pub fn replace(&mut self, was: Validator, now: &Validator) {
        self.past.retain(|v| *v != was);
        self.past.push(was);
        self.past.retain(|v| v != now);
        let over = self.past.len().saturating_sub(Self::PAST);
        self.past.drain(..over);
        self.dropped |= over > 0;
    }
}

/// One new or changed item of a page.
#[derive(Debug, Clone)]
pub struct ItemWrite {
    /// Remote key; matched with an existing item of the collection or inserted.
    pub key: RemoteKey,
    /// Validator received with `raw`.
    pub validator: Validator,
    /// Raw content.
    pub raw: Raw,
    /// [`Raw::hash`] of `raw`, computed before the transaction.
    pub raw_hash: RawHash,
    /// Kind of the item.
    pub kind: EntityKind,
    /// Canonical view (`observed`); `None` if the codec returned `Unsupported`.
    pub canonical: Option<CanonicalJson>,
    /// [`crate::kind::Kind::SCHEMA_VERSION`] of `canonical`.
    pub schema_version: u32,
    /// [`crate::provider::Codec::MAPPING_VERSION`] that produced `canonical`.
    pub mapping_version: u32,
    /// Correlation key, used to suppress a master occurrence replaced by a
    /// separate exception item of the same series in the same collection.
    pub correlation: Option<Correlation>,
    /// The occurrence index of the item, replacing the previous one.
    pub occurrences: Occurrences,
}

/// Series key + RECURRENCE-ID (proposal 2.4, plan ch. 9 question 3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Correlation {
    /// Opaque, provider-defined series key, **not** an iCalendar UID: the
    /// [`crate::remote::RemoteKey`] of the series master (its own key for a
    /// master or single event, [`crate::remote::RemoteObject::master`] for an
    /// exception). Google: the master event `id`.
    pub uid: String,
    /// Set for a single instance of a series: the replaced occurrence, in the
    /// convention of [`OccurrenceRow::recurrence_id`].
    pub recurrence_id: Option<Timestamp>,
}

/// Occurrence index rows of one entity.
#[derive(Debug, Clone, Default)]
pub struct Occurrences {
    /// Rows up to `series.indexed_until` (or the single occurrence).
    pub rows: Vec<OccurrenceRow>,
    /// Set for a series: its span and index horizon.
    pub series: Option<SeriesSpan>,
}

/// One occurrence in the index `(start_utc, end_utc, entity_id, recurrence_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OccurrenceRow {
    /// Start. For floating and all-day occurrences: the local wall time read as UTC.
    pub start: Timestamp,
    /// End (`>= start`), same convention.
    pub end: Timestamp,
    /// Occurrence of a series: its recurrence id, the original start of the
    /// occurrence as an instant. For floating and all-day series the local
    /// wall time read as UTC, as in `start`. Comparable across zones.
    pub recurrence_id: Option<Timestamp>,
    /// Floating or all-day: the store widens the search by ±14 hours and filters
    /// exactly with [`RangeQuery::zone`].
    pub floating: bool,
    /// The occurrence of a task is completed or failed; always `false` for
    /// events (docs/plan/phase2.md 12.3).
    pub done: bool,
}

/// Span of a series (proposal 2.5, "index of series spans").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeriesSpan {
    /// Start of the first occurrence.
    pub first: Timestamp,
    /// End of the last occurrence; `None` if unbounded or, for an indexed
    /// series, not reached by `indexed_until` yet.
    pub last: Option<Timestamp>,
    /// Rows exist for all occurrences starting before this instant.
    pub indexed_until: Timestamp,
}

/// A series whose index has to be extended (or expanded at query time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeriesRef {
    /// The series' entity.
    pub entity: EntityId,
    /// Current index horizon.
    pub indexed_until: Timestamp,
}

/// Input of [`TenantStore::extend_occurrences`].
#[derive(Debug, Clone, Default)]
pub struct OccurrenceWrite {
    /// One extension per series.
    pub extensions: Vec<SeriesExtension>,
}

/// New index rows for one series.
#[derive(Debug, Clone)]
pub struct SeriesExtension {
    /// The series' entity.
    pub entity: EntityId,
    /// The horizon the rows were computed from; must equal the stored one.
    pub from: Timestamp,
    /// Rows starting in `[from, indexed_until)`.
    pub rows: Vec<OccurrenceRow>,
    /// New horizon.
    pub indexed_until: Timestamp,
    /// End of the last occurrence ([`SeriesSpan::last`]) when the series ended
    /// before `indexed_until`, from the same expansion as `rows`, so a series
    /// stored before the end was known gets it here.
    pub last: Option<Timestamp>,
}

/// The kinds whose items have occurrences, and so the kinds a range returns.
pub const OCCURRENCE_KINDS: [EntityKind; 2] = [EntityKind::Event, EntityKind::Task];

/// Input of [`TenantStore::range`].
#[derive(Debug, Clone)]
pub struct RangeQuery {
    /// Occurrences overlapping this window.
    pub window: TimeWindow,
    /// Only entities placed in these collections; `None` means all. An entity in
    /// several of them is returned once.
    pub collections: Option<Vec<CollectionId>>,
    /// Only occurrences and `unindexed` series of these kinds; non-empty, only
    /// [`OCCURRENCE_KINDS`]. The same on every page.
    pub kinds: Vec<EntityKind>,
    /// Only occurrences with this [`OccurrenceRow::done`]; `None` means all.
    /// The same on every page.
    pub done: Option<bool>,
    /// Zone in which floating and all-day occurrences are placed for filtering.
    pub zone: TimeZone,
    /// Continue after this position (from [`RangePage::next`]).
    pub after: Option<RangeCursor>,
    /// Page size, at least 1.
    pub limit: u32,
    /// Leave out canonical documents (the "ids only" variant).
    pub ids_only: bool,
}

/// Position in a range result: the sort key of the last returned occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RangeCursor {
    /// Index start of the last occurrence.
    pub start: Timestamp,
    /// Its entity.
    pub entity: EntityId,
    /// Its recurrence id.
    pub recurrence_id: Option<Timestamp>,
}

/// One page of [`TenantStore::range`].
#[derive(Debug, Clone)]
pub struct RangePage {
    /// Occurrences in sort order.
    pub occurrences: Vec<OccurrenceView>,
    /// `Some` if more may follow.
    pub next: Option<RangeCursor>,
    /// Series overlapping the window whose index ends before the window does.
    /// The caller expands them itself (`musubi-recurrence`). Only on the first
    /// page (`after: None`).
    pub unindexed: Vec<SeriesRef>,
}

/// One occurrence in a range result.
#[derive(Debug, Clone)]
pub struct OccurrenceView {
    /// The entity (the master for occurrences of a series).
    pub entity: EntityId,
    /// The entity's kind.
    pub kind: EntityKind,
    /// Recurrence id for occurrences of a series ([`OccurrenceRow::recurrence_id`]).
    pub recurrence_id: Option<Timestamp>,
    /// Start (index convention, see [`OccurrenceRow`]).
    pub start: Timestamp,
    /// End.
    pub end: Timestamp,
    /// Floating or all-day.
    pub floating: bool,
    /// See [`OccurrenceRow::done`].
    pub done: bool,
    /// The entity's canonical document; `None` with `ids_only` or without a view.
    pub canonical: Option<CanonicalJson>,
}

/// An entity.
#[derive(Debug, Clone)]
pub struct EntityView {
    /// Id.
    pub id: EntityId,
    /// Kind.
    pub kind: EntityKind,
    /// Revision, incremented by every change.
    pub rev: u64,
    /// Journal position of the last change.
    pub seq: Seq,
    /// Deleted.
    pub tombstone: bool,
    /// Canonical view (phase 1: `observed` of its only item).
    pub canonical: Option<CanonicalJson>,
    /// Placements if requested, otherwise empty.
    pub placements: Vec<PlacementView>,
}

/// A placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementView {
    /// Id.
    pub id: PlacementId,
    /// The item.
    pub item: ItemId,
    /// The item's collection.
    pub collection: CollectionId,
    /// Role.
    pub role: Role,
    /// Direction.
    pub direction: Direction,
    /// Projection.
    pub projection: Projection,
    /// Origin.
    pub origin: Origin,
    /// Delivery state.
    pub delivery: Delivery,
}

/// An item.
#[derive(Debug, Clone)]
pub struct ItemView {
    /// Id.
    pub id: ItemId,
    /// Its entity.
    pub entity: EntityId,
    /// Its collection.
    pub collection: CollectionId,
    /// Kind.
    pub kind: EntityKind,
    /// Remote key.
    pub key: RemoteKey,
    /// Validator.
    pub validator: Validator,
    /// Hash of the raw content.
    pub raw_hash: RawHash,
    /// Schema version of `observed`.
    pub schema_version: u32,
    /// Mapping version of `observed`.
    pub mapping_version: u32,
    /// Canonical view decoded from the raw content.
    pub observed: Option<CanonicalJson>,
    /// Deleted at the provider.
    pub tombstone: bool,
    /// Raw content if requested.
    pub raw: Option<Raw>,
    /// Stored correlation key ([`ItemWrite::correlation`]); `None` for an item
    /// that was not decodable. A re-decode takes the series master's key from
    /// it, which only the provider knows ([`crate::remote::RemoteObject::master`]).
    pub correlation: Option<Correlation>,
}

/// Stored state of an item, for the writer's change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemState {
    /// Remote key.
    pub key: RemoteKey,
    /// Item id.
    pub item: ItemId,
    /// Entity id.
    pub entity: EntityId,
    /// Stored validator.
    pub validator: Validator,
    /// Stored raw hash.
    pub raw_hash: RawHash,
    /// Schema version of the stored view.
    pub schema_version: u32,
    /// Mapping version of the stored view (re-decode if older).
    pub mapping_version: u32,
    /// Tombstoned.
    pub tombstone: bool,
    /// Index horizon of its entity if that is a series ([`SeriesSpan::indexed_until`]):
    /// a re-expansion that fails falls back to it instead of dropping indexed rows.
    pub indexed_until: Option<Timestamp>,
    /// `None` for an item whose state came only from listings.
    pub versions: Option<Versions>,
}

impl ItemState {
    /// The version of the item at the provider, as [`Versions`] names it
    /// (the validator of a create not delivered yet is empty).
    pub fn version(&self) -> Validator {
        if self.tombstone {
            Validator(String::new())
        } else {
            self.validator.clone()
        }
    }
}

/// Storage metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Journal head.
    pub head: Seq,
    /// Size of `main.db` in bytes.
    pub main_bytes: u64,
    /// Current WAL size in bytes.
    pub wal_bytes: u64,
    /// Largest WAL size seen since the tenant was opened.
    pub wal_max_bytes: u64,
    /// `TRUNCATE` checkpoints that reset the WAL.
    pub truncates: u64,
    /// Longest `TRUNCATE` checkpoint.
    pub truncate_max: Duration,
    /// `TRUNCATE` attempts that could not reset the WAL (readers active).
    pub reset_failures: u64,
    /// Live items.
    pub items: u64,
    /// Live entities.
    pub entities: u64,
}

/// What [`TenantStore::prune_clock`] thinks of the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneClock {
    /// Prune.
    Steady,
    /// Skip: it is behind `newest`, the last run or the newest journal entry.
    Behind {
        /// The time it is behind.
        newest: Timestamp,
    },
    /// Skip: everything up to `last`, the last run (before the first one the
    /// newest journal entry), would be too old to keep.
    Ahead {
        /// The last time known before now.
        last: Timestamp,
    },
}

/// Where the next [`TenantStore::prune`] starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneStep {
    /// What it removes.
    pub stage: PruneStage,
    /// The last row of the stage already looked at.
    pub after: i64,
}

/// The stages of a prune, in order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PruneStage {
    /// Journal entries.
    #[default]
    Journal,
    /// Tombstoned items with their placements.
    Items,
    /// Tombstoned entities.
    Entities,
    /// Raw bodies.
    Raw,
    /// Resolved conflicts.
    Conflicts,
    /// Ended mutations.
    Mutations,
}

/// Result of one [`TenantStore::prune`] step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneInfo {
    /// Journal entries removed.
    pub changes: u64,
    /// Tombstoned rows removed.
    pub tombstones: u64,
    /// Raw bodies removed.
    pub raw: u64,
    /// Resolved conflicts removed.
    pub conflicts: u64,
    /// Ended mutations removed.
    pub mutations: u64,
    /// Oldest `since` [`TenantStore::changes`] still accepts.
    pub oldest: Seq,
    /// The next step; `None` once the prune is complete.
    pub next: Option<PruneStep>,
}

impl PruneInfo {
    /// This prune so far, with its next step `n`.
    pub fn and(self, n: PruneInfo) -> PruneInfo {
        PruneInfo {
            changes: self.changes + n.changes,
            tombstones: self.tombstones + n.tombstones,
            raw: self.raw + n.raw,
            conflicts: self.conflicts + n.conflicts,
            mutations: self.mutations + n.mutations,
            oldest: n.oldest,
            next: n.next,
        }
    }
}

/// Result of [`Storage::backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    /// Files written, in the order they were snapshotted.
    pub files: Vec<PathBuf>,
    /// Total bytes.
    pub bytes: u64,
    /// Journal head contained in the snapshot.
    pub head: Seq,
}

/// Largest [`Cmd::body`] every accept log takes, of any kind (an
/// [`CmdKind::Accept`] with any key it allows). A writer that must not be
/// refused checks it first: the delivery worker before a `Sent`.
pub const MAX_CMD_BODY: usize = (4 << 20) - (128 << 10);

/// One command of the accept log. The body is [`AcceptBody`], [`SentBody`]
/// or [`OutcomeBody`] by kind; the log itself treats it as opaque bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    /// Tenant the command belongs to.
    pub tenant: TenantId,
    /// What the command records.
    pub kind: CmdKind,
    /// Opaque payload.
    pub body: Vec<u8>,
}

/// Kind of an accept-log [`Cmd`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmdKind {
    /// A mutation accepted from the API, with its idempotency key and the hash
    /// of the request that carried it.
    Accept {
        /// Client idempotency key.
        idem_key: String,
        /// SHA-256 of the request.
        request_hash: [u8; 32],
    },
    /// A delivery was sent to the provider.
    Sent,
    /// The provider's outcome of a delivery.
    Outcome,
}

/// The placement of the entity a create at `pos` makes in `collection`
/// (docs/plan/phase3.md 4.1), so the applier, the projection, a replay and
/// the overlay derive the same one.
pub fn created_placement(tenant: TenantId, pos: Pos, collection: CollectionId) -> PlacementId {
    PlacementId::from_bytes(derive(b"musubi-placement", tenant, pos, collection))
}

/// The provisional item of [`created_placement`], derived the same way.
pub fn created_item(tenant: TenantId, pos: Pos, collection: CollectionId) -> ItemId {
    ItemId::from_bytes(derive(b"musubi-item", tenant, pos, collection))
}

/// The first 128 bits of SHA-256 over `domain` and the three ids.
fn derive(domain: &[u8], tenant: TenantId, pos: Pos, collection: CollectionId) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(domain);
    h.update(tenant.to_bytes());
    h.update(pos.0.to_be_bytes());
    h.update(collection.to_bytes());
    let mut b = [0; 16];
    b.copy_from_slice(&h.finalize()[..16]);
    b
}

/// The remote key reserved for a created placement: its id in text form
/// (26 characters of lowercase base32hex, Google's `ClientIdRule`).
// shortcut: one key form for every provider; K6 maps it to the DAV resource name `<collection>/<id>.ics|.vcf`.
pub fn reserved_key(placement: PlacementId) -> RemoteKey {
    RemoteKey(placement.to_string())
}

fn encode_body<T: Serialize>(v: &T) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(v).map_err(|e| StoreError::Backend(Box::new(e)))
}

fn decode_body<'a, T: Deserialize<'a>>(what: &str, b: &'a [u8]) -> Result<T, StoreError> {
    serde_json::from_slice(b).map_err(|e| StoreError::Corrupt(format!("{what} body: {e}")))
}

/// Body of a [`CmdKind::Accept`] record (JSON): the mutation without its
/// position, which the log assigns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptBody {
    /// The entity (a new id for a create).
    pub entity: EntityId,
    /// Its kind.
    pub kind: EntityKind,
    /// What the mutation does.
    pub op: MutationOp,
    /// Revision the client based it on; `None` for a create.
    pub base_rev: Option<u64>,
    /// [`Mutation::patch`].
    pub patch: CanonicalJson,
    /// [`Mutation::edits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<Vec<String>>,
    /// The entity's placements to deliver to. A create lists none: its one
    /// placement is [`created_placement`].
    pub placements: Vec<PlacementId>,
    /// When the accept path took it ([`Mutation::accepted_at`]): in the
    /// record, so a replay stores the same time.
    pub at: Timestamp,
}

impl AcceptBody {
    /// The record body.
    pub fn encode(&self) -> Result<Vec<u8>, StoreError> {
        encode_body(self)
    }

    /// Parses a record body; `Corrupt` if it is not one.
    pub fn decode(b: &[u8]) -> Result<Self, StoreError> {
        decode_body("Accept", b)
    }
}

/// Body of a [`CmdKind::Sent`] record (JSON): the delivery of `mutation` to
/// `placement` was handed to the provider at `at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentBody {
    /// The mutation.
    pub mutation: Pos,
    /// The placement.
    pub placement: PlacementId,
    /// When it was sent.
    pub at: Timestamp,
    /// What was sent, opaque to the store (JSON in the delivery worker's format):
    /// `locate` after a restart asks about this write, not one rebuilt from
    /// the entity as it is by then ([`DueDelivery::sent`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<String>,
}

impl SentBody {
    /// The record body.
    pub fn encode(&self) -> Result<Vec<u8>, StoreError> {
        encode_body(self)
    }

    /// Parses a record body; `Corrupt` if it is not one.
    pub fn decode(b: &[u8]) -> Result<Self, StoreError> {
        decode_body("Sent", b)
    }
}

/// Body of a [`CmdKind::Outcome`] record (JSON): the delivery of `mutation`
/// to `placement` ended in `state` (`synced`, `conflict`, `failed` or
/// `uncertain`), with what the engine keeps of the provider's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeBody {
    /// The mutation.
    pub mutation: Pos,
    /// The placement.
    pub placement: PlacementId,
    /// The delivery's new state.
    pub state: DeliveryState,
    /// Stored as `deliveries.outcome`.
    pub outcome: Option<CanonicalJson>,
}

impl OutcomeBody {
    /// The record body.
    pub fn encode(&self) -> Result<Vec<u8>, StoreError> {
        encode_body(self)
    }

    /// Parses a record body; `Corrupt` if it is not one.
    pub fn decode(b: &[u8]) -> Result<Self, StoreError> {
        decode_body("Outcome", b)
    }
}
