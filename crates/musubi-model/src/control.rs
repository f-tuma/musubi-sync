//! Control plane storage (`control.db`, docs/plan/phase1.md 3.1 and 3.3).
//!
//! One per instance: tenants, API keys (hash only), accounts with their sealed
//! tokens, pending OAuth sign-ins, the durable job queue and watch channels.
//! Called by the API layer (tenants, keys, accounts, sign-ins), the scheduler
//! of the engine (jobs) and the webhook handler (channels). Every operation is
//! one transaction; writes are durable when the call returns (`synchronous=FULL`),
//! except a lease ([`ControlStore::lease_due`]): it survives a crash of the
//! process, and one lost to a power loss is like an expired lease, as its holder
//! died with it.
//!
//! [`TokenVault`] is the engine's view of account credentials: plain
//! [`Credentials`] in, plain credentials out. `musubi-syncd` implements it over
//! [`ControlStore::write_tokens`] and [`ControlStore::read_tokens`] with
//! encryption bound to tenant and account.
//!
//! Synchronous, `&self`: implementations serialise writers internally.

use std::sync::Weak;

use async_trait::async_trait;
use jiff::Timestamp;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::capability::ProviderId;
use crate::error::StoreError;
use crate::id::{AccountId, CollectionId, TenantId};
use crate::kind::EntityKind;
use crate::provider::{ChannelId, Clock, Endpoint, Subscription};
use crate::store::CollectionError;

/// Called with a lane that may have a job leasable earlier than
/// [`ControlStore::next_due`] last said. Runs on the thread that committed the
/// change: it must not block or call the store.
pub type JobWaker = dyn Fn(Lane) + Send + Sync;

/// A clock the scheduler can sleep on.
#[async_trait]
pub trait Alarm: Clock {
    /// Returns once [`Clock::now`] is at least `at`: also when the clock is set
    /// past `at` or the machine slept over it, and not before `at` when the
    /// clock is set back. An error says nothing about the time.
    async fn reached(&self, at: Timestamp) -> std::io::Result<()>;
}

/// Control plane store. Implemented by `musubi-store-sqlite`.
pub trait ControlStore: Send + Sync {
    /// Registers a tenant. `AlreadyExists` if present. The caller then creates
    /// its files with [`crate::store::Storage::create_tenant`].
    fn insert_tenant(&self, t: TenantId) -> Result<(), StoreError>;

    /// [`ControlStore::insert_tenant`] with the caller's own `reference`, which
    /// at most one tenant has: `AlreadyExists` if a tenant has it.
    fn insert_referenced_tenant(
        &self,
        t: TenantId,
        reference: &TenantReference,
    ) -> Result<(), StoreError>;

    /// The tenant with this reference; `None` once it is deleted.
    fn tenant_by_reference(
        &self,
        reference: &TenantReference,
    ) -> Result<Option<TenantId>, StoreError>;

    /// At most `limit` tenants with an id above `after`, by id.
    fn tenant_records(
        &self,
        after: Option<TenantId>,
        limit: u32,
    ) -> Result<Vec<TenantRecord>, StoreError>;

    /// Removes a tenant with its keys, accounts, tokens, jobs and channels.
    /// `NotFound` if absent. Its reference is free again. The caller first
    /// unsubscribes its channels and afterwards deletes its files.
    fn delete_tenant(&self, t: TenantId) -> Result<(), StoreError>;

    /// Stores a new API key. Only the hash is stored; the plain key is shown to
    /// the user once and never reaches the store. `AlreadyExists` on a hash collision.
    fn insert_api_key(&self, key: &ApiKeyRecord) -> Result<(), StoreError>;

    /// Stores a new API key in place of the tenant's keys nobody has presented
    /// yet ([`ControlStore::use_api_key`]): those are revoked at `key.created`,
    /// in one transaction with the insert.
    fn replace_unused_api_keys(&self, key: &ApiKeyRecord) -> Result<(), StoreError>;

    /// [`ControlStore::find_api_key`] for a presented key, whose first use it
    /// records: one write per key.
    fn use_api_key(
        &self,
        hash: &ApiKeyHash,
        at: Timestamp,
    ) -> Result<Option<ApiKeyRecord>, StoreError>;

    /// Finds a live (not revoked) API key by the hash of the presented key.
    /// `None` means "reject"; the caller does not distinguish unknown from revoked.
    fn find_api_key(&self, hash: &ApiKeyHash) -> Result<Option<ApiKeyRecord>, StoreError>;

    /// Revokes a key at `at`. Idempotent; `NotFound` if the hash is unknown.
    fn revoke_api_key(&self, hash: &ApiKeyHash, at: Timestamp) -> Result<(), StoreError>;

    /// Inserts or replaces an account (after OAuth sign-in or reconnect).
    /// `(tenant, provider, subject)` is unique: the same triple under another
    /// id is `AlreadyExists` (look it up with [`ControlStore::account_by_subject`]
    /// first, so a reconnect keeps the account id).
    fn upsert_account(&self, a: &AccountRecord) -> Result<(), StoreError>;

    /// An account; `None` if absent.
    fn account(&self, id: AccountId) -> Result<Option<AccountRecord>, StoreError>;

    /// The tenant's account for this provider identity; `None` if not connected.
    fn account_by_subject(
        &self,
        tenant: TenantId,
        provider: &ProviderId,
        subject: &str,
    ) -> Result<Option<AccountRecord>, StoreError>;

    /// All accounts of a tenant.
    fn accounts(&self, tenant: TenantId) -> Result<Vec<AccountRecord>, StoreError>;

    /// The accounts of every tenant of the node for this provider identity.
    fn accounts_by_subject(
        &self,
        provider: &ProviderId,
        subject: &str,
    ) -> Result<Vec<AccountRecord>, StoreError>;

    /// Removes an account with its tokens, jobs and channels; the last step of
    /// [`AccountState::Removing`]. Before it, the engine unsubscribes the
    /// account's channels and purges its collections
    /// ([`crate::store::TenantStore::purge_collection`]). The account is gone
    /// only once its tokens are gone from every file of the store: until
    /// then it stays `Removing` without tokens, and `Busy` (a reader in the
    /// way) leaves it so for the removal to run again. `NotFound` if absent.
    fn delete_account(&self, id: AccountId) -> Result<(), StoreError>;

    /// Sets an account's state (proposal 3.1 account state machine). `NotFound` if absent.
    fn set_account_state(&self, id: AccountId, s: AccountState) -> Result<(), StoreError>;

    /// Replaces the sealed token blob of an account (after sign-in or a refresh
    /// that rotated the refresh token). `NotFound` if the account is absent.
    fn write_tokens(&self, id: AccountId, sealed: &SealedTokens) -> Result<(), StoreError>;

    /// The sealed token blob; `None` if none was written. Opened by `musubi-syncd`.
    fn read_tokens(&self, id: AccountId) -> Result<Option<SealedTokens>, StoreError>;

    /// Replaces the account's non-secret [`Endpoint`] (server address and
    /// discovered state, docs/plan/phase2.md 3.5), stored as JSON in
    /// `accounts.endpoint`. The engine calls it when
    /// [`crate::provider::Discovery::endpoint`] is `Some`. `NotFound` if the
    /// account is absent.
    fn set_endpoint(&self, id: AccountId, e: &Endpoint) -> Result<(), StoreError>;

    /// The account's endpoint; `None` if none was written (Google never
    /// writes one). `NotFound` if the account is absent.
    fn endpoint(&self, id: AccountId) -> Result<Option<Endpoint>, StoreError>;

    /// Replaces the kinds the account has no permission for
    /// ([`crate::provider::Discovery::unauthorized`], docs/plan/phase2.md 6.1),
    /// stored as a JSON array in `accounts.missing`. An empty slice clears it.
    /// `NotFound` if the account is absent.
    fn set_missing(&self, id: AccountId, kinds: &[EntityKind]) -> Result<(), StoreError>;

    /// The kinds last stored by [`ControlStore::set_missing`]; empty if none.
    /// `NotFound` if the account is absent.
    fn missing(&self, id: AccountId) -> Result<Vec<EntityKind>, StoreError>;

    /// Replaces the error of the account itself: why its last discovery
    /// failed or broke off, or why it needs a new sign-in; `None` after a discovery that
    /// worked.
    /// `NotFound` if the account is absent.
    fn set_account_error(
        &self,
        id: AccountId,
        e: Option<&CollectionError>,
    ) -> Result<(), StoreError>;

    /// The error last stored by [`ControlStore::set_account_error`].
    /// `NotFound` if the account is absent.
    fn account_error(&self, id: AccountId) -> Result<Option<CollectionError>, StoreError>;

    /// Stores a pending OAuth sign-in under the hash of its `state` parameter
    /// and deletes expired ones. `AlreadyExists` on a hash collision.
    fn put_oauth_state(&self, s: &OAuthPending) -> Result<(), StoreError>;

    /// Takes a pending sign-in: returns and deletes it in one transaction, so a
    /// `state` works once. `None` if unknown, already taken or expired at `now`.
    fn take_oauth_state(
        &self,
        hash: &OAuthStateHash,
        now: Timestamp,
    ) -> Result<Option<OAuthPending>, StoreError>;

    /// Enqueues a job. If a not-yet-leased job with the same [`JobSpec::dedup`]
    /// exists, nothing is added: its `due` becomes the earlier of both and its id
    /// is returned (coalescing of push notifications and polls). A job already
    /// queued no later is returned without a write.
    fn enqueue(&self, job: &JobSpec) -> Result<JobId, StoreError>;

    /// Leases up to `limit` jobs of `lane` with `due <= now`, highest priority
    /// first, then oldest `due`. A lease lasts until `now + lease_for`; an expired
    /// lease makes the job leasable again (crash recovery).
    fn lease_due(
        &self,
        lane: Lane,
        now: Timestamp,
        limit: u32,
        lease_for: std::time::Duration,
    ) -> Result<Vec<Job>, StoreError>;

    /// When a job of `lane` becomes leasable: the earliest time at which
    /// [`ControlStore::lease_due`] returns one, in the past if it does now.
    /// `None` without jobs. A read: it takes no write lock.
    fn next_due(&self, lane: Lane) -> Result<Option<Timestamp>, StoreError>;

    /// Registers `wake`, called after every commit that can make
    /// [`ControlStore::next_due`] of a lane earlier, through any handle this
    /// process has on the same store. A dropped waker is forgotten.
    ///
    /// Register first, then read `next_due`: a change is then either in what
    /// was read or announced after it.
    fn on_earlier_job(&self, wake: Weak<JobWaker>);

    /// Extends a held lease to `now + lease_for` (a long full read). Returns the
    /// new lease end. `LeaseLost` as for [`ControlStore::complete`].
    fn extend_lease(
        &self,
        id: JobId,
        lease: LeaseId,
        now: Timestamp,
        lease_for: std::time::Duration,
    ) -> Result<Timestamp, StoreError>;

    /// Removes a finished job. `LeaseLost` if `lease` is no longer the job's
    /// current lease (it was taken over); the caller discards its result.
    ///
    /// A job with a follow-up (the next part of a full read) enqueues the
    /// follow-up before calling `complete`: a crash in between leaves the old
    /// job to run again (harmless, pages are idempotent), never no job.
    fn complete(&self, id: JobId, lease: LeaseId) -> Result<(), StoreError>;

    /// Releases a job to run again at `due`. `count_attempt` increments
    /// `attempts` (an error retried with back-off); a rate limit or a planned
    /// continuation passes `false`. `LeaseLost` as for [`ControlStore::complete`].
    fn reschedule(
        &self,
        id: JobId,
        lease: LeaseId,
        due: Timestamp,
        count_attempt: bool,
    ) -> Result<(), StoreError>;

    /// Inserts or replaces a watch channel: pending before subscribe, open
    /// after it.
    fn put_channel(&self, c: &ChannelRecord) -> Result<(), StoreError>;

    /// A channel by its id (webhook handler, see
    /// [`crate::provider::PushSource::channel_of`]); `None` if unknown. The
    /// record of an open channel carries the whole [`Subscription`], so the
    /// handler verifies the notification without opening the tenant store; a
    /// pending one is rejected.
    fn find_channel(&self, id: &ChannelId) -> Result<Option<ChannelRecord>, StoreError>;

    /// Channels of a tenant, or only of one of its accounts (unsubscribe before
    /// `delete_account` and `delete_tenant`).
    fn channels(
        &self,
        tenant: TenantId,
        account: Option<AccountId>,
    ) -> Result<Vec<ChannelRecord>, StoreError>;

    /// Removes a channel (after unsubscribe or expiry). Idempotent.
    fn delete_channel(&self, id: &ChannelId) -> Result<(), StoreError>;

    /// Open channels expiring before `before`, for renewal. Never pending ones.
    fn channels_expiring(&self, before: Timestamp) -> Result<Vec<ChannelRecord>, StoreError>;
}

/// Account credentials as the engine sees them, in plain form.
///
/// Implemented by `musubi-syncd` over the sealed blob of [`ControlStore`]
/// (AES-256-GCM, additional data bound to tenant and account). Synchronous;
/// writes are durable on return.
///
/// The variant is chosen by the account's provider (`accounts.provider`), never
/// by the blob's content: `google` reads and writes [`Credentials::OAuth`],
/// `dav` and `icloud` [`Credentials::Basic`]. The two are sealed under
/// different additional data, so one is never opened as the other:
///
/// - `OAuth` exactly in the phase-1 format (no variant tag, `musubi-tokens-v1`),
///   so phase-1 blobs open unchanged;
/// - `Basic` as `{ username, password }` under `musubi-basic-v1`.
pub trait TokenVault: Send + Sync {
    /// The account's credentials; `Ok(None)` if the account is absent or has
    /// none stored. `Corrupt` if the blob cannot be opened (wrong key, moved
    /// to another account, sealed as the other variant).
    fn load(&self, account: AccountId) -> Result<Option<Credentials>, StoreError>;

    /// Replaces the account's credentials. A variant that does not match the
    /// account's provider is an error and stores nothing.
    ///
    /// After [`crate::provider::TokenRefresh::refresh`] returned a rotated
    /// refresh token, the engine stores it here and uses the new access token
    /// only after this returned `Ok` (proposal 7): the old refresh token is
    /// already invalid, so losing the new one would force the user to sign in
    /// again.
    fn store(&self, account: AccountId, c: &Credentials) -> Result<(), StoreError>;
}

/// Secrets of one account, in memory only. `Debug` shows no secret.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Credentials {
    /// OAuth tokens (Google).
    OAuth(AccountTokens),
    /// Username and password for HTTP Basic (DAV; on iCloud an app-specific
    /// password). Never refreshed.
    Basic {
        /// User name.
        username: String,
        /// Password.
        password: SecretString,
    },
}

/// OAuth tokens of one account. `Debug` shows no secret.
#[derive(Debug, Clone)]
pub struct AccountTokens {
    /// OAuth refresh token.
    pub refresh: SecretString,
    /// Current access token.
    pub access: SecretString,
    /// When `access` expires.
    pub access_until: Timestamp,
}

/// SHA-256 of an OAuth `state` parameter. The plain value only travels in the
/// redirect.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OAuthStateHash(pub [u8; 32]);

impl std::fmt::Debug for OAuthStateHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OAuthStateHash(..)")
    }
}

/// A started OAuth sign-in, waiting for the provider's redirect.
#[derive(Debug, Clone)]
pub struct OAuthPending {
    /// Hash of the one-time `state`.
    pub state: OAuthStateHash,
    /// Tenant that started the sign-in; the redirect is bound to it.
    pub tenant: TenantId,
    /// Provider.
    pub provider: ProviderId,
    /// Account being reconnected, if any.
    pub account: Option<AccountId>,
    /// PKCE code verifier. Short-lived; deleted when taken or expired.
    pub verifier: SecretString,
    /// The `state` is rejected after this instant.
    pub expires: Timestamp,
}

/// SHA-256 of an API key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApiKeyHash(pub [u8; 32]);

impl std::fmt::Debug for ApiKeyHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKeyHash(..)")
    }
}

/// What the caller that created a tenant calls it: 16 to 128 characters of
/// `A-Z`, `a-z`, `0-9`, `-` and `_`. It should be random; the characters leave
/// no room for an address or a name with spaces.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct TenantReference(String);

impl TenantReference {
    /// `None` for anything outside the allowed characters and lengths.
    pub fn new(s: impl Into<String>) -> Option<Self> {
        let s = s.into();
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        ((16..=128).contains(&s.len()) && s.bytes().all(allowed)).then_some(Self(s))
    }

    /// The reference as given.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A tenant as the instance admin lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TenantRecord {
    /// Id of the tenant.
    pub id: TenantId,
    /// Given at its creation; `None` for a tenant created without one.
    pub reference: Option<TenantReference>,
}

/// A stored API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyRecord {
    /// Hash of the key.
    pub hash: ApiKeyHash,
    /// Tenant the key belongs to.
    pub tenant: TenantId,
    /// What the key may do.
    pub scope: Scope,
    /// Creation time.
    pub created: Timestamp,
    /// Revocation time; `None` while live.
    pub revoked: Option<Timestamp>,
    /// First time it was presented; `None` if never. A key from before this
    /// was recorded counts as used at its creation.
    pub used: Option<Timestamp>,
}

/// Permissions of an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Read the tenant's data.
    Read,
    /// Read, write the tenant's data (mutations, conflicts) and manage accounts.
    Admin,
}

/// A connected provider account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    /// Id (assigned by the control plane).
    pub id: AccountId,
    /// Owning tenant.
    pub tenant: TenantId,
    /// Provider.
    pub provider: ProviderId,
    /// Provider's stable account identifier (Google: the `sub` claim).
    pub subject: String,
    /// State.
    pub state: AccountState,
}

/// Account state (proposal 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    /// Signed in, first sync not finished.
    Connecting,
    /// Syncing.
    Active,
    /// [`crate::error::SyncError::ReauthRequired`]: nothing runs until the user reconnects.
    ReauthRequired,
    /// Paused by the user or operator.
    Paused,
    /// Being disconnected: the engine unsubscribes its channels, purges its
    /// collections and calls [`ControlStore::delete_account`]. A restart
    /// continues the steps.
    Removing,
}

/// Encrypted token blob (AES-GCM, sealed and opened by `musubi-syncd`). Opaque here.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedTokens(pub Vec<u8>);

impl std::fmt::Debug for SealedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SealedTokens({} bytes)", self.0.len())
    }
}

/// Id of a queued job (assigned by the store).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub u64);

/// Id of one lease of a job; changes whenever the job is leased again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeaseId(pub u64);

/// Scheduler lane; each has its own workers so that slow jobs do not block fast ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// Delta syncs, push-triggered syncs, discovery.
    Sync,
    /// Full reads, index extension, prune, channel renewal.
    Background,
}

/// What a job does.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobKind {
    /// List an account's collections.
    Discover {
        /// Account.
        account: AccountId,
    },
    /// Read changes of a collection (delta, or the next part of a full read).
    Sync {
        /// Account.
        account: AccountId,
        /// Collection.
        collection: CollectionId,
        /// A full read asked for by a client: once no full read of the
        /// collection runs, the window after the last has passed and a
        /// failed sync's retry is due, forget its delta cursor and queue the
        /// read. Stored only when set, so that a node without this field
        /// runs the row as an ordinary sync instead of failing its lane.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        whole: bool,
    },
    /// Renew a watch channel.
    RenewChannel {
        /// Channel.
        channel: ChannelId,
    },
    /// Extend occurrence indexes of a tenant.
    ExtendIndex,
    /// Prune a tenant's expired journal, tombstones and unused raw bodies.
    Maintain,
}

/// A job to enqueue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    /// Tenant.
    pub tenant: TenantId,
    /// Lane.
    pub lane: Lane,
    /// What to do.
    pub kind: JobKind,
    /// Higher runs first within a lane.
    pub priority: i32,
    /// Earliest time to run.
    pub due: Timestamp,
    /// Coalescing key: an unleased job with the same key absorbs this one.
    pub dedup: Option<String>,
}

/// A leased job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Id.
    pub id: JobId,
    /// Current lease, required by `extend_lease`, `complete` and `reschedule`.
    pub lease: LeaseId,
    /// Lease end; the holder stops before it.
    pub lease_until: Timestamp,
    /// Previous unsuccessful attempts.
    pub attempts: u32,
    /// The job.
    pub spec: JobSpec,
}

/// A watch channel. Keyed by [`ChannelRecord::id`].
#[derive(Debug, Clone)]
pub struct ChannelRecord {
    /// Tenant.
    pub tenant: TenantId,
    /// Account.
    pub account: AccountId,
    /// Our id of the watched collection.
    pub collection: CollectionId,
    /// Pending or open.
    pub state: ChannelState,
}

/// State of a [`ChannelRecord`].
#[derive(Debug, Clone)]
pub enum ChannelState {
    /// Stored before [`crate::provider::PushSource::subscribe`] with the id
    /// passed to it; the reply has not been stored. The provider may or may
    /// not run the channel, so the engine stops it by id. A pending channel
    /// is never renewed and never accepts a notification.
    Pending(ChannelId),
    /// The subscription as the adapter returned it: channel id, resource,
    /// secret token and expiration. Passed to
    /// [`crate::provider::PushSource::verify`] and `unsubscribe`.
    Open(Subscription),
}

impl ChannelRecord {
    /// The channel id, the record's key.
    pub fn id(&self) -> &ChannelId {
        match &self.state {
            ChannelState::Pending(id) => id,
            ChannelState::Open(s) => &s.channel,
        }
    }

    /// The subscription if the channel is open.
    pub fn open(&self) -> Option<&Subscription> {
        match &self.state {
            ChannelState::Pending(_) => None,
            ChannelState::Open(s) => Some(s),
        }
    }
}
