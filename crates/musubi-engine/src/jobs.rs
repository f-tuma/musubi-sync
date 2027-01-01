//! Job bodies: account gating and tokens, discovery, the collection read
//! state machine, push channels and the occurrence index horizon.

use std::collections::{HashSet, VecDeque};
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp};
use musubi_model::capability::{DeltaSupport, PushSupport};
use musubi_model::control::{
    AccountRecord, AccountState, AccountTokens, ChannelRecord, ChannelState, Credentials, Job,
    JobKind, JobSpec, Lane,
};
use musubi_model::provider::{
    AccountCx, ChannelId, Credential, FetchHint, Limiter, Pass, PushSource, Start, Subscription,
};
use musubi_model::remote::RemoteRef;
use musubi_model::store::{
    CollectionError, CollectionState, CollectionStatus, Coverage, DiscoveryWrite, Include,
    OccurrenceWrite, PageWrite, PruneClock, PruneInfo, PruneStep, SeriesExtension,
};
use musubi_model::{
    AccountId, ChangePage, CollectionId, ControlStore, Cursor, EntityKind, Provider, ReadId,
    ReauthReason, RemoteKey, RemoteObject, Seq, Storage, StoreError, SyncError, TenantId,
    TenantStore, TimeWindow, TokenVault,
};
use secrecy::SecretString;
use tokio::sync::Semaphore;

use crate::asof::{self, AsOf};
use crate::{
    AccountRt, Codecs, CollectionRt, Engine, EngineError, MISSING_SCOPE, after, blocking,
    discover_job, extend_job, gone_ok, ingest, maintain_job, sync_dedup,
};

/// An account's provider context: the adapter's [`AccountCx`] with the
/// account's provider instance and its codecs.
pub(crate) struct Cx {
    cx: AccountCx,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) codecs: Codecs,
    /// The account's reconnect revision before its credentials were loaded.
    rev: u64,
}

impl Deref for Cx {
    type Target = AccountCx;
    fn deref(&self) -> &AccountCx {
        &self.cx
    }
}

/// The listing a page belongs to.
struct Listing {
    /// The full read it is part of.
    read: Option<ReadId>,
    /// When it began; `None` if it goes on where another one stopped.
    began: Option<Timestamp>,
}

/// The most refs one [`Provider::fetch`] gets.
fn fetch_batch(cx: &Cx) -> usize {
    let max = cx.provider.descriptor().limits.max_batch;
    max.unwrap_or(FETCH_BATCH).max(1) as usize
}

/// How a sync that worked ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// A full read.
    Full,
    /// A delta that listed the whole collection.
    Listed,
    /// A delta. Its last page stored the state ([`PageWrite::synced_at`]).
    Delta,
}

/// What becomes of a job after it ran.
pub(crate) enum Outcome {
    Done,
    Retry { due: Timestamp, count: bool },
}

/// Account-bound work of a job.
enum Work {
    Discover,
    Sync(CollectionId),
    Renew(ChannelRecord),
}

/// Series extended per index pass.
const EXTEND_BATCH: u32 = 200;
/// Access tokens this close to expiry are refreshed before use.
const REFRESH_EARLY: Duration = Duration::from_secs(60);
/// Wait after `RateLimited` without `Retry-After`.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);
/// A collection asks for at most one rediscovery this often; asking again
/// sooner after a discovery listed it is a transient error.
const REDISCOVER_QUIET: Duration = Duration::from_secs(15 * 60);
/// A `missing_scope` collection is retried by a discovery not reporting the
/// kind unauthorised only after this long, unless the account's missing
/// kinds changed (an inconsistent provider would loop otherwise).
const MISSING_SCOPE_RETRY: Duration = Duration::from_secs(15 * 60);
/// Wait for a job whose collection another job is working on.
const BUSY_WAIT: Duration = Duration::from_secs(1);
/// Longest backoff of a failing job or of repeated full reads.
const BACKOFF_CAP: Duration = Duration::from_secs(3600);
/// A collection whose push channel the provider refused is polled only and
/// asked for a channel again after this long (Google channels live ~7 days).
/// The refusal lives in memory like every runtime backoff here: a start asks
/// once more, one request per refusing collection, and a provider that has
/// begun to allow push is used at once (K11 8.6).
const PUSH_RETRY: Duration = Duration::from_secs(86_400);
/// How long a collection stays full-read-only before a delta is tried again.
const DELTA_RETRY: Duration = Duration::from_secs(86_400);
/// Refs per [`Provider::fetch`] call when the provider sets no `max_batch`.
const FETCH_BATCH: u32 = 100;
/// Prefix of the synthetic validator of a server without ETags (plan 3.3).
const HASH_VALIDATOR: &str = "musubi:sha256:";

/// `base` doubled `n` times, at most [`BACKOFF_CAP`].
pub(crate) fn backoff(base: Duration, n: u32) -> Duration {
    base.saturating_mul(1 << n.min(12)).min(BACKOFF_CAP)
}

impl<S: Storage + 'static> Engine<S> {
    pub(crate) async fn run_job(&self, job: &Job) -> Outcome {
        // A tenant that cannot be opened is not synced: nothing is asked of
        // its providers. One without a store goes on, its accounts may still
        // have to be removed.
        let (storage, tenant) = (self.inner.storage.clone(), job.spec.tenant);
        let opened = blocking(move || Ok(storage.open(tenant).map(drop)?)).await;
        match opened {
            Ok(()) | Err(EngineError::Store(StoreError::NotFound)) => {}
            Err(e) => return self.retry(job, e),
        }
        let (account, work) = match &job.spec.kind {
            JobKind::Discover { account } => (*account, Work::Discover),
            JobKind::Sync {
                account,
                collection,
            } => (*account, Work::Sync(*collection)),
            JobKind::RenewChannel { channel } => {
                let id = channel.clone();
                match self.ctl(move |c| c.find_channel(&id)).await {
                    Ok(Some(ch)) if ch.open().is_some() => (ch.account, Work::Renew(ch)),
                    // Gone, or pending: a pending channel is never renewed.
                    Ok(_) => return Outcome::Done,
                    Err(e) => return self.retry(job, e),
                }
            }
            JobKind::ExtendIndex => {
                return match self.extend_index(job.spec.tenant).await {
                    Ok(()) => Outcome::Done,
                    Err(e) => self.retry(job, e),
                };
            }
            JobKind::Maintain => {
                return match self.maintain(job.spec.tenant).await {
                    Ok(()) => Outcome::Done,
                    Err(e) => self.retry(job, e),
                };
            }
        };
        self.account_job(job, account, work).await
    }

    /// The account state machine gates every account job: only `Active`
    /// accounts sync, a `Connecting` one only discovers, a `Removing` one's
    /// discovery job continues the removal, and other jobs of `ReauthRequired`,
    /// `Paused` and `Removing` accounts are dropped (no polling).
    ///
    /// One job per collection, and one discovery per account, runs at a time;
    /// a job finding its lock busy comes back shortly instead of holding a
    /// lane slot.
    async fn account_job(&self, job: &Job, account: AccountId, work: Work) -> Outcome {
        let rev = self.revision(account);
        let rec = match self.account(account).await {
            Ok(Some(r)) => r,
            Ok(None) => return Outcome::Done,
            Err(e) => return self.retry(job, e),
        };
        let runnable = match rec.state {
            AccountState::Active => true,
            AccountState::Connecting => matches!(work, Work::Discover),
            // A removal cut short by a crash (plan 3.3).
            AccountState::Removing if matches!(work, Work::Discover) => {
                return match self.removal(&rec).await {
                    Ok(()) => Outcome::Done,
                    Err(e) => self.retry(job, e),
                };
            }
            _ => false,
        };
        if !runnable {
            return Outcome::Done;
        }
        if let Some(until) = self.rt(&rec).blocked_until
            && until > self.now()
        {
            return Outcome::Retry {
                due: until,
                count: false,
            };
        }
        let lock = match &work {
            Work::Discover => self.account_lock(account),
            Work::Sync(c) => self.lock(*c),
            Work::Renew(ch) => self.lock(ch.collection),
        };
        let Ok(_lock) = lock.try_lock_owned() else {
            return Outcome::Retry {
                due: after(self.now(), BUSY_WAIT),
                count: false,
            };
        };
        // `max_concurrency_per_account` (plan 7.4): over it, back when a job of
        // the account ends, in a second at the latest.
        let slot = match work {
            Work::Renew(_) => Ok(None),
            _ => self.with_rt(&rec, |rt| rt.slot(&job.spec)),
        };
        let Ok(slot) = slot else {
            return Outcome::Retry {
                due: after(self.now(), BUSY_WAIT),
                count: false,
            };
        };
        let res = match self.cx(&rec, rev, false).await {
            Ok(cx) => match self.work(&rec, &cx, job, &work).await {
                // Without OAuth there is nothing to refresh.
                Err(EngineError::Sync(SyncError::Unauthorized))
                    if cx.provider.oauth().is_none() =>
                {
                    Err(SyncError::ReauthRequired {
                        reason: ReauthReason::Rejected,
                    }
                    .into())
                }
                // The access token was revoked early: refresh once and run again.
                Err(EngineError::Sync(SyncError::Unauthorized)) => {
                    match self.cx(&rec, rev, true).await {
                        Ok(cx) => self.work(&rec, &cx, job, &work).await,
                        Err(e) => Err(e),
                    }
                }
                r => r,
            },
            Err(e) => Err(e),
        };
        let outcome = match res {
            Ok(()) => {
                self.with_rt(&rec, |rt| rt.unauthorized = None);
                self.account_answers(rec.tenant, account);
                if let Work::Sync(c) = work {
                    self.with_col(c, |r| r.rediscovered = None);
                }
                Outcome::Done
            }
            Err(e) => {
                if matches!(e, EngineError::Sync(SyncError::Transient(_))) {
                    self.account_fails(account);
                }
                self.failed(job, &rec, &work, e, rev).await
            }
        };
        if let Some(slot) = slot {
            drop(slot);
            self.next_waiting(&rec).await;
        }
        outcome
    }

    /// Makes the job that waits longest for a slot of the account due.
    async fn next_waiting(&self, rec: &AccountRecord) {
        let Some(spec) = self.with_rt(rec, |rt| rt.waiting.pop_front()) else {
            return;
        };
        let due = self.now();
        if let Err(e) = self.enqueue(JobSpec { due, ..spec }).await {
            tracing::warn!(account = %rec.id, error = %e, "a job waiting for its account stays until its retry");
        }
    }

    async fn work(
        &self,
        rec: &AccountRecord,
        cx: &Cx,
        job: &Job,
        work: &Work,
    ) -> Result<(), EngineError> {
        match work {
            Work::Discover => self.discover(rec, cx).await,
            Work::Sync(col) => self.sync(rec, cx, *col, job.spec.lane).await,
            Work::Renew(ch) => self.renew(cx, ch).await,
        }
    }

    async fn failed(
        &self,
        job: &Job,
        rec: &AccountRecord,
        work: &Work,
        e: EngineError,
        rev: u64,
    ) -> Outcome {
        let col = match work {
            Work::Sync(c) => Some(*c),
            _ => None,
        };
        match e {
            // `Unauthorized` right after a refresh may be a provider hiccup:
            // one counted retry before the user is asked to sign in again.
            EngineError::Sync(SyncError::Unauthorized)
                if self.with_rt(rec, |rt| rt.unauthorized.replace(rev)) != Some(rev) =>
            {
                self.record_error(&job.spec, rev, e.to_string(), false)
                    .await;
                self.retry(job, e)
            }
            EngineError::Sync(SyncError::ReauthRequired { .. } | SyncError::Unauthorized) => {
                match self.require_reauth(rec, rev, &e).await {
                    Ok(()) => {
                        self.with_rt(rec, |rt| rt.unauthorized = None);
                        Outcome::Done
                    }
                    Err(e) => self.retry(job, e),
                }
            }
            EngineError::Sync(SyncError::RateLimited { retry_after }) => Outcome::Retry {
                due: self.rate_limited(rec, retry_after),
                count: false,
            },
            // Not retried until a discovery finds the kind authorised again.
            EngineError::Sync(SyncError::MissingScope { kind }) => {
                tracing::warn!(collection = ?col, %kind, "missing permission; rediscovering");
                if let Err(e) = self
                    .set_error(&job.spec, rev, MISSING_SCOPE.into(), true)
                    .await
                {
                    return self.retry(job, e);
                }
                match self
                    .enqueue(discover_job(rec.tenant, rec.id, self.now()))
                    .await
                {
                    Ok(()) => Outcome::Done,
                    Err(e) => self.retry(job, e),
                }
            }
            // The collection's address changed: rediscover. A discovery that
            // works queues a sync of every collection it lists, this one too
            // (merged into this job, earliest due wins), so the job waits a
            // quiet period uncounted: it stays the collection's poll job if
            // the discovery fails or never lists it.
            EngineError::Sync(SyncError::Rediscover) if !matches!(work, Work::Discover) => {
                let now = self.now();
                let wait = Outcome::Retry {
                    due: after(now, REDISCOVER_QUIET),
                    count: false,
                };
                let Some(c) = col else {
                    // Queued or not, the job retries.
                    let _ = self.enqueue(discover_job(rec.tenant, rec.id, now)).await;
                    return self.retry(job, e);
                };
                let asked = self.with_col(c, |r| r.rediscovered);
                let (started, worked) = self.with_rt(rec, |rt| (rt.discoveries, rt.discovered));
                match asked {
                    // A discovery since the last ask listed it again: not a
                    // move (a stale listing, ACL drift). Backed off as a
                    // transient error until the ask expires.
                    Some((at, n)) if after(at, REDISCOVER_QUIET) > now && worked > n => {
                        tracing::warn!(collection = ?col, "collection still moved after a rediscovery");
                        self.record_error(&job.spec, rev, e.to_string(), false)
                            .await;
                        self.retry(job, e)
                    }
                    // The discovery asked for has not worked yet.
                    Some((at, _)) if after(at, REDISCOVER_QUIET) > now => wait,
                    _ => {
                        tracing::info!(collection = ?col, "collection moved; rediscovering");
                        self.with_col(c, |r| r.rediscovered = Some((now, started)));
                        match self.enqueue(discover_job(rec.tenant, rec.id, now)).await {
                            Ok(()) => wait,
                            Err(e) => self.retry(job, e),
                        }
                    }
                }
            }
            EngineError::Sync(SyncError::Permanent(err)) => {
                tracing::warn!(job = job.id.0, collection = ?col, error = %err, "permanent provider error");
                let recorded = self.set_error(&job.spec, rev, err.to_string(), true).await;
                // The regular discovery goes on: nothing else lists the
                // account again, or finds that the error is gone.
                let next = match (recorded, work) {
                    (Ok(()), Work::Discover) => {
                        let due = after(self.now(), self.inner.config.rediscover_every);
                        self.enqueue(discover_job(rec.tenant, rec.id, due)).await
                    }
                    (r, _) => r,
                };
                match next {
                    Ok(()) => Outcome::Done,
                    Err(e) => self.retry(job, e),
                }
            }
            e => {
                self.record_error(&job.spec, rev, e.to_string(), false)
                    .await;
                self.retry(job, e)
            }
        }
    }

    /// Records the reason of `e` (an `Unauthorized` or `ReauthRequired` of a
    /// job or a delivery that started at revision `rev`) on the account's
    /// collections and then marks the account `ReauthRequired`; nothing if it
    /// was reconnected since.
    ///
    /// A marked account runs no job that could make up for a reason not
    /// recorded, so it is marked last: after an error or a crash before that
    /// the caller runs again, and a read that works clears the reason. Once it
    /// is marked, a read that still ran does not ([`Engine::set_status`]).
    pub(crate) async fn require_reauth(
        &self,
        rec: &AccountRecord,
        rev: u64,
        e: &EngineError,
    ) -> Result<(), EngineError> {
        let listing = self.rt(rec).listing;
        let _listing = listing.lock().await;
        if self.revision(rec.id) != rev {
            return Ok(());
        }
        self.with_rt(rec, |rt| rt.refused = Some(rev));
        let marked = self.mark_refused(rec, rev, e).await;
        if marked.is_err() {
            self.with_rt(rec, |rt| rt.refused = None);
        }
        marked
    }

    /// The writes of [`Engine::require_reauth`].
    async fn mark_refused(
        &self,
        rec: &AccountRecord,
        rev: u64,
        e: &EngineError,
    ) -> Result<(), EngineError> {
        let id = rec.id;
        // The reason's stable name (`endpoint_moved`, `rejected`) on every
        // collection of the account, also when a discovery raised it.
        let code = match e {
            EngineError::Sync(SyncError::ReauthRequired { reason }) => serde_json::to_value(reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned)),
            _ => None,
        }
        .unwrap_or_else(|| "rejected".into());
        let reason = self.error(code, true);
        // One transaction, as `listing` is held; none for the next refused job
        // of the account. A `missing_scope` marker stays: it keeps the
        // collection's retry guard over the reconnect.
        let new = reason.clone();
        self.write(rec.tenant, move |s| {
            let lacks = |c: &CollectionState| match &c.status.error {
                Some(has) => {
                    has.message != MISSING_SCOPE
                        && (&has.message, has.permanent) != (&new.message, new.permanent)
                }
                None => true,
            };
            let cols: Vec<_> = s
                .collections()?
                .iter()
                .filter(|c| c.account == id && !c.gone && lacks(c))
                .map(|c| c.id)
                .collect();
            if cols.is_empty() {
                return Ok(());
            }
            s.set_collection_errors(&cols, &new)
        })
        .await?;
        // A reconnect since the job started wins (it queued a discovery, whose
        // reads clear the reason); a running removal stays `Removing`.
        let marked = self.write_account(id, rev, move |c, _| {
            let state = c.account(id)?.map(|r| r.state);
            if matches!(state, Some(AccountState::Active | AccountState::Connecting)) {
                c.set_account_error(id, Some(&reason))?;
                c.set_account_state(id, AccountState::ReauthRequired)?;
            }
            Ok(())
        });
        if marked.await? {
            tracing::warn!(account = %id, error = %e, "account requires sign-in");
        }
        Ok(())
    }

    /// A job that panicked: recorded and retried with backoff like any failure.
    pub(crate) async fn panicked(&self, job: &Job, message: String) -> Outcome {
        let rev = match &job.spec.kind {
            JobKind::Discover { account } => self.revision(*account),
            _ => 0,
        };
        self.record_error(&job.spec, rev, message.clone(), false)
            .await;
        self.retry(job, message)
    }

    fn retry(&self, job: &Job, e: impl std::fmt::Display) -> Outcome {
        let wait = backoff(Duration::from_secs(10), job.attempts);
        tracing::warn!(job = job.id.0, error = %e, ?wait, "job failed; retrying");
        Outcome::Retry {
            due: after(self.now(), wait),
            count: true,
        }
    }

    async fn record_error(&self, job: &JobSpec, rev: u64, message: String, permanent: bool) {
        if let Err(e) = self.set_error(job, rev, message, permanent).await {
            tracing::warn!(kind = ?job.kind, error = %e, "recording sync error failed");
        }
    }

    /// Records an error of `job`, started at revision `rev`, where a person
    /// sees it: on the collection of a sync, on the account of a discovery
    /// (unless it was reconnected since). Other jobs have no such place. A
    /// caller that then gives up the job runs it again after an error of this:
    /// nothing else would record it.
    async fn set_error(
        &self,
        job: &JobSpec,
        rev: u64,
        message: String,
        permanent: bool,
    ) -> Result<(), EngineError> {
        let e = self.error(message, permanent);
        match job.kind {
            JobKind::Sync {
                account,
                collection,
            } => {
                self.set_status(job.tenant, account, collection, |s| s.error = Some(e))
                    .await
            }
            JobKind::Discover { account } => self.discovery_error(account, rev, Some(e)).await,
            _ => Ok(()),
        }
    }

    /// Stores how a discovery started at revision `rev` ended. An account that
    /// needs a new sign-in keeps the reason of that.
    async fn discovery_error(
        &self,
        account: AccountId,
        rev: u64,
        e: Option<CollectionError>,
    ) -> Result<(), EngineError> {
        self.write_account(account, rev, move |c, _| {
            let state = c.account(account)?.map(|r| r.state);
            if state == Some(AccountState::ReauthRequired) || c.account_error(account)? == e {
                return Ok(());
            }
            c.set_account_error(account, e.as_ref())
        })
        .await
        .map(drop)
    }

    fn error(&self, message: String, permanent: bool) -> CollectionError {
        CollectionError {
            message,
            at: self.now(),
            permanent,
        }
    }

    /// Marks `col` as lacking its permission: no sync and no delivery of it
    /// is tried until a discovery finds the kind authorised again.
    pub(crate) async fn set_missing_scope(
        &self,
        tenant: TenantId,
        account: AccountId,
        col: CollectionId,
    ) -> Result<(), EngineError> {
        let e = self.error(MISSING_SCOPE.into(), true);
        self.set_status(tenant, account, col, |s| s.error = Some(e))
            .await
    }

    /// The account's provider context with its stored endpoint. OAuth:
    /// refreshes the access token when it is about to expire or `force` is
    /// set, if the provider has [`musubi_model::Provider::oauth`]. Basic
    /// credentials are used as they are. `rev`: the account's reconnect
    /// revision, taken before (see [`Engine::account_writes`]).
    pub(crate) async fn cx(
        &self,
        rec: &AccountRecord,
        rev: u64,
        force: bool,
    ) -> Result<Cx, EngineError> {
        let Some((provider, codecs)) = self.inner.providers.get(&rec.provider).cloned() else {
            let msg = format!("no provider `{}` registered", rec.provider.0);
            return Err(SyncError::Permanent(msg.into()).into());
        };
        let account = rec.id;
        let vault = self.inner.vault.clone();
        let creds =
            blocking(move || Ok(vault.load(account)?))
                .await?
                .ok_or(SyncError::ReauthRequired {
                    reason: ReauthReason::Rejected,
                })?;
        let credential = match creds {
            Credentials::OAuth(tokens) => {
                Credential::Bearer(self.access(&*provider, account, tokens, force, rev).await?)
            }
            Credentials::Basic { username, password } => Credential::Basic { username, password },
            _ => return Err(SyncError::Permanent("unsupported credentials".into()).into()),
        };
        let mut cx = AccountCx::new(
            account,
            credential,
            self.rt(rec).limiter,
            self.inner.clock.clone(),
        );
        cx.endpoint = self.ctl(move |c| c.endpoint(account)).await?;
        Ok(Cx {
            cx,
            provider,
            codecs,
            rev,
        })
    }

    /// A usable access token: `tokens.access`, or a refreshed one stored first
    /// unless a reconnect stored newer tokens meanwhile.
    async fn access(
        &self,
        provider: &dyn Provider,
        account: AccountId,
        tokens: AccountTokens,
        force: bool,
        rev: u64,
    ) -> Result<secrecy::SecretString, EngineError> {
        let now = self.now();
        let Some(oauth) = provider.oauth() else {
            return Ok(tokens.access);
        };
        if !force && tokens.access_until > after(now, REFRESH_EARLY) {
            return Ok(tokens.access);
        }
        let t = oauth.refresh(&tokens.refresh).await?;
        let fresh = AccountTokens {
            refresh: t.rotated_refresh.unwrap_or(tokens.refresh),
            access: t.access,
            access_until: after(now, t.expires_in),
        };
        let access = fresh.access.clone();
        self.write_account(account, rev, move |_, v| {
            v.store(account, &Credentials::OAuth(fresh))
        })
        .await?;
        Ok(access)
    }

    /// The account's reconnect revision (see [`Engine::account_writes`]).
    pub(crate) fn revision(&self, account: AccountId) -> u64 {
        let map = self
            .inner
            .reconnects
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&account).copied().unwrap_or(0)
    }

    /// Runs `f`, a write of account fields by a job that started at
    /// revision `rev`, under [`Engine::account_writes`]; `false` without
    /// running it if the account was reconnected since.
    async fn write_account(
        &self,
        account: AccountId,
        rev: u64,
        f: impl FnOnce(&dyn ControlStore, &dyn TokenVault) -> Result<(), StoreError> + Send + 'static,
    ) -> Result<bool, EngineError> {
        let (reconnects, control, vault) = (
            self.inner.reconnects.clone(),
            self.inner.control.clone(),
            self.inner.vault.clone(),
        );
        blocking(move || {
            let map = reconnects.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&account).copied().unwrap_or(0) != rev {
                return Ok(false);
            }
            f(&*control, &*vault)?;
            Ok(true)
        })
        .await
    }

    /// The provider asked to wait: no request of the account goes out until
    /// the time returned.
    pub(crate) fn rate_limited(
        &self,
        rec: &AccountRecord,
        retry_after: Option<Duration>,
    ) -> Timestamp {
        let until = after(self.now(), retry_after.unwrap_or(RATE_LIMIT_WAIT));
        self.with_rt(rec, |rt| rt.blocked_until = Some(until));
        until
    }

    pub(crate) fn rt(&self, rec: &AccountRecord) -> AccountRt {
        self.with_rt(rec, |rt| rt.clone())
    }

    pub(crate) fn with_col<R>(
        &self,
        id: CollectionId,
        f: impl FnOnce(&mut CollectionRt) -> R,
    ) -> R {
        let mut map = self
            .inner
            .collections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f(map.entry(id).or_default())
    }

    /// The account's in-memory state, made with its provider's limits.
    pub(crate) fn with_rt<R>(&self, rec: &AccountRecord, f: impl FnOnce(&mut AccountRt) -> R) -> R {
        let mut map = self
            .inner
            .accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rt = map.entry(rec.id).or_insert_with(|| {
            let limits = self
                .inner
                .providers
                .get(&rec.provider)
                .map(|(p, _)| p.descriptor().limits);
            let limit = |f: fn(&musubi_model::capability::Limits) -> Option<u32>| {
                limits.as_ref().and_then(f)
            };
            AccountRt {
                limiter: Arc::new(Pacer::new(limit(|l| l.requests_per_minute))),
                running: limit(|l| l.max_concurrency_per_account)
                    .map(|n| Arc::new(Semaphore::new(n.max(1) as usize))),
                waiting: VecDeque::new(),
                blocked_until: None,
                unauthorized: None,
                refused: None,
                listing: Arc::default(),
                discoveries: 0,
                discovered: 0,
            }
        });
        f(rt)
    }

    async fn discover(&self, rec: &AccountRecord, cx: &Cx) -> Result<(), EngineError> {
        let (tenant, account) = (rec.tenant, rec.id);
        let number = self.with_rt(rec, |rt| {
            rt.discoveries += 1;
            rt.discoveries
        });
        let was_missing = self.ctl(move |c| c.missing(account)).await?;
        // `missing`: the kinds without permission after this round. `keep`:
        // the kinds whose stored collections stay although the listing lacks
        // them (plan 3.5). `skipped`: a kind was not listed this round.
        let mut broke_off = None;
        let (mut collections, complete, missing, keep, skipped, endpoint) =
            match cx.provider.discover(cx).await {
                Ok(d) => {
                    // A kind in both lists is unauthorised.
                    let incomplete: Vec<_> = d
                        .incomplete
                        .into_iter()
                        .filter(|k| !d.unauthorized.contains(k))
                        .collect();
                    // An incomplete kind keeps its stored permission state.
                    let mut missing = d.unauthorized.clone();
                    missing.extend(was_missing.iter().filter(|k| incomplete.contains(k)));
                    let skipped = !incomplete.is_empty();
                    let mut keep = d.unauthorized;
                    keep.extend(incomplete);
                    (d.collections, true, missing, keep, skipped, d.endpoint)
                }
                // A partial listing only adds and updates: a missing calendar
                // is not gone, and no missing permission is cleared.
                Err(SyncError::PartialDiscovery { found, source }) => {
                    tracing::warn!(%account, error = %source, "partial discovery");
                    broke_off = Some(self.error(source.to_string(), false));
                    (found, false, was_missing.clone(), Vec::new(), true, None)
                }
                Err(e) => return Err(e.into()),
            };
        // Under the account lock the state cannot become `Removing` meanwhile:
        // `remove_account` waits for it. Under `listing` it cannot become
        // `ReauthRequired` until the collections and how it ended are stored.
        let listing = self.rt(rec).listing;
        let listing = listing.lock().await;
        let state = self.account(account).await?.map(|r| r.state);
        if !matches!(state, Some(AccountState::Active | AccountState::Connecting)) {
            return Ok(());
        }
        if let Some(e) = endpoint {
            self.write_account(account, cx.rev, move |c, _| c.set_endpoint(account, &e))
                .await?;
        }
        let stored: Vec<_> = self
            .collections(tenant)
            .await?
            .into_iter()
            .filter(|c| c.account == account)
            .collect();
        if complete {
            // Collections of an unauthorised or incomplete kind are absent
            // from the listing but not gone (plan 3.5).
            for col in &stored {
                if !col.gone
                    && keep.contains(&col.remote.kind)
                    && !collections.iter().any(|c| c.remote == col.remote.remote)
                {
                    collections.push(col.remote.clone());
                }
            }
        }
        let d = DiscoveryWrite {
            account,
            collections,
            complete,
        };
        self.write(tenant, move |s| s.apply_discovery(&d)).await?;
        if complete {
            let kinds = missing.clone();
            self.ctl(move |c| c.set_missing(account, &kinds)).await?;
        }
        self.discovery_error(account, cx.rev, broke_off).await?;
        drop(listing);
        self.with_rt(rec, |rt| rt.discovered = rt.discovered.max(number));
        let mut cols: Vec<_> = self
            .collections(tenant)
            .await?
            .into_iter()
            .filter(|c| c.account == account)
            .collect();
        // Calendars are queued first: the account's requests are spaced, so a
        // new account shows its events before its tasks and contacts are read.
        cols.sort_by_key(|c| c.remote.kind != EntityKind::Event);
        for col in cols.iter().filter(|c| c.gone) {
            // A job still on it: the next discovery drops it.
            let Ok(_lock) = self.lock(col.id).try_lock_owned() else {
                continue;
            };
            self.drop_collection(tenant, cx, col).await?;
        }
        // A reconnect since the job started activates it by its own discovery.
        if state == Some(AccountState::Connecting) {
            self.write_account(account, cx.rev, move |c, _| {
                c.set_account_state(account, AccountState::Active)
            })
            .await?;
        }
        let now = self.now();
        for col in cols.iter().filter(|c| !c.gone) {
            let kind = col.remote.kind;
            let scoped = col
                .status
                .error
                .as_ref()
                .filter(|e| e.message == MISSING_SCOPE)
                .map(|e| e.at);
            // Known to have permission back: the kind was listed this round
            // and was missing before, or the error is old enough to try again.
            let back = |at| {
                complete
                    && !keep.contains(&kind)
                    && (was_missing.contains(&kind) || after(at, MISSING_SCOPE_RETRY) <= now)
            };
            // Without permission, or not known to have it back: not retried.
            if missing.contains(&kind) || scoped.is_some_and(|at| !back(at)) {
                continue;
            }
            if scoped.is_some() {
                self.set_status(tenant, account, col.id, |s| s.error = None)
                    .await?;
            }
            self.enqueue(sync_job(tenant, account, col.id, Lane::Sync, now))
                .await?;
        }
        // A new sign-in or consent revives deliveries failed for its lack.
        self.wake_delivery(tenant);
        let c = &self.inner.config;
        // A kind skipped this round is asked again soon, not in hours.
        let every = if skipped {
            REDISCOVER_QUIET.min(c.rediscover_every)
        } else {
            c.rediscover_every
        };
        self.enqueue(discover_job(tenant, account, after(now, every)))
            .await?;
        self.enqueue(extend_job(tenant, after(now, c.extend_every)))
            .await?;
        self.enqueue(maintain_job(tenant, after(now, c.maintain_every)))
            .await
    }

    async fn drop_collection(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let id = col.id;
        let channels = self.collection_channels(tenant, cx.account, id).await?;
        self.drop_channels(Some(cx), &channels, Some(col)).await?;
        self.write(tenant, move |s| s.purge_collection(id)).await?;
        Ok(())
    }

    /// Push channel rows of one collection, pending and open.
    async fn collection_channels(
        &self,
        tenant: TenantId,
        account: AccountId,
        id: CollectionId,
    ) -> Result<Vec<ChannelRecord>, EngineError> {
        let mut channels = self.ctl(move |c| c.channels(tenant, Some(account))).await?;
        channels.retain(|c| c.collection == id);
        Ok(channels)
    }

    /// Stops push channels at the provider (best effort) and forgets them.
    /// A pending one is stopped by its id with the resource of an open channel
    /// of its collection in `chs` (Google accepts any watch's resource id of
    /// the calendar), else with `col`'s stored
    /// [`CollectionState::push_resource`]; without either, or without `cx`
    /// (an account that cannot sign in), it is only forgotten and expires there.
    pub(crate) async fn drop_channels(
        &self,
        cx: Option<&Cx>,
        chs: &[ChannelRecord],
        col: Option<&CollectionState>,
    ) -> Result<(), EngineError> {
        // Pending rows first: they borrow an open row's resource, so a crash
        // between the two must not leave a pending row behind alone.
        let (pending, open): (Vec<_>, Vec<_>) = chs.iter().partition(|ch| ch.open().is_none());
        for ch in pending.into_iter().chain(open) {
            let sub = match &ch.state {
                ChannelState::Open(s) => Some(s.clone()),
                ChannelState::Pending(id) => chs
                    .iter()
                    .filter(|o| o.collection == ch.collection)
                    .find_map(ChannelRecord::open)
                    .map(|known| pending_sub(id, known))
                    .or_else(|| {
                        let col = col.filter(|c| c.id == ch.collection)?;
                        let resource = col.push_resource.clone()?;
                        Some(Subscription::new(
                            id.clone(),
                            col.remote.remote.clone(),
                            resource,
                            SecretString::from(String::new()),
                            self.now(),
                        ))
                    }),
            };
            if let (Some(cx), Some(sub)) = (cx, sub)
                && let Some(push) = cx.provider.push()
                && let Err(e) = push.unsubscribe(cx, &sub).await
            {
                tracing::warn!(channel = %sub.channel.0, error = %e, "unsubscribe failed");
            }
            let id = ch.id().clone();
            self.ctl(move |c| c.delete_channel(&id)).await?;
        }
        Ok(())
    }

    /// Stops the pending channels among `chs` (left by a lost subscribe reply
    /// or a crash) with `known`'s resource and forgets them. One that cannot
    /// be stopped now stays for the next try.
    async fn stop_pending(
        &self,
        cx: &Cx,
        push: &dyn PushSource,
        chs: &[ChannelRecord],
        known: &Subscription,
    ) -> Result<(), EngineError> {
        for ch in chs {
            let ChannelState::Pending(id) = &ch.state else {
                continue;
            };
            if *id == known.channel {
                continue;
            }
            match push.unsubscribe(cx, &pending_sub(id, known)).await {
                Ok(()) => {
                    let id = id.clone();
                    self.ctl(move |c| c.delete_channel(&id)).await?;
                }
                Err(e) => {
                    tracing::warn!(channel = %id.0, error = %e, "pending channel not stopped");
                }
            }
        }
        Ok(())
    }

    /// Opens a channel under a fresh id that is stored as pending first, so a
    /// lost reply or a crash leaves a row to stop the channel by. On success
    /// the collection's earlier pending channels (`chs`) are stopped; on a
    /// refusal the new row is removed. The caller stores the open channel.
    async fn open_channel(
        &self,
        cx: &Cx,
        push: &dyn PushSource,
        callback: &http::Uri,
        tenant: TenantId,
        col: &CollectionState,
        chs: &[ChannelRecord],
    ) -> Result<Result<Subscription, SyncError>, EngineError> {
        let id = new_channel_id(col.id);
        let pending = ChannelRecord {
            tenant,
            account: col.account,
            collection: col.id,
            state: ChannelState::Pending(id.clone()),
        };
        self.ctl(move |c| c.put_channel(&pending)).await?;
        let res = push.subscribe(cx, &col.remote.remote, callback, &id).await;
        match &res {
            Ok(sub) => {
                // Kept for stopping a lone pending channel later (plan ch. 10 item 3).
                if col.push_resource.as_deref() != Some(sub.resource.as_str()) {
                    let (cid, resource) = (col.id, sub.resource.clone());
                    gone_ok(
                        self.write(tenant, move |s| s.set_push_resource(cid, &resource))
                            .await,
                    )?;
                }
                self.stop_pending(cx, push, chs, sub).await?
            }
            // Refused or not tried: no channel was made.
            Err(
                SyncError::Permanent(_)
                | SyncError::RateLimited { .. }
                | SyncError::ReauthRequired { .. }
                | SyncError::Unauthorized,
            ) => self.ctl(move |c| c.delete_channel(&id)).await?,
            // The channel may be open (lost reply, timeout, 5xx): the row
            // stays until it is stopped.
            Err(_) => {}
        }
        Ok(res)
    }

    /// The read state machine of one collection (plan ch. 5, proposal 3.1).
    ///
    /// A completed full read is finished first (guard, deletions). The sync
    /// lane runs the window read of a new collection and deltas; full reads
    /// run in the background lane, except the one replacing an expired cursor.
    async fn sync(
        &self,
        rec: &AccountRecord,
        cx: &Cx,
        id: CollectionId,
        lane: Lane,
    ) -> Result<(), EngineError> {
        let tenant = rec.tenant;
        let Some(col) = self.collection(tenant, id).await? else {
            return Ok(());
        };
        if col.gone {
            return Ok(());
        }
        let background = lane == Lane::Background;
        self.run_checks(tenant, cx, &col).await?;
        // A full-read-only collection skips the delta its provider would
        // refuse, until `DELTA_RETRY` has passed and a delta is tried again.
        let now = self.now();
        let no_delta = delta_support(&*cx.provider, &col) == Some(DeltaSupport::None);
        let full_only = |rt: &CollectionRt| no_delta || rt.full_only_until.is_some_and(|t| t > now);
        if let Some(r) = col.active_read {
            if col.read_complete {
                // The stored cursor is the end of that read: what changed
                // since does not wait for the direct reads of `finish`.
                let delta = !background && !self.with_col(id, |rt| full_only(rt));
                let newer = match delta {
                    true => match self
                        .read_pass(tenant, cx, &col, col.cursor.clone(), Start::Full, None)
                        .await
                    {
                        Err(EngineError::Sync(SyncError::CursorExpired)) => None,
                        res => res?,
                    },
                    false => None,
                };
                let r = newer.unwrap_or(r);
                return self.finish(rec, cx, &col, r, Ended::Full).await;
            }
            if background {
                let r = self.resume_full(tenant, cx, &col, r).await?;
                return self.finish(rec, cx, &col, r, Ended::Full).await;
            }
            if !crate::whole::keeps_delta(&col) || col.cursor.is_none() {
                return self.ensure_full(tenant, rec.id, id).await;
            }
            // Deltas go on beside the unfinished read.
        }
        let wants_full = col.cursor.is_none() || col.status.coverage != Coverage::Full;
        if background && (wants_full || self.whole_due(&col)) {
            let r = self.full_read(tenant, cx, &col).await?;
            return self.finish(rec, cx, &col, r, Ended::Full).await;
        }
        // A background job with no full read left is one whose finish
        // committed before a crash took its `synced`: the delta below
        // schedules what that would have.
        if wants_full {
            if col.status.coverage == Coverage::None {
                self.window_read(tenant, cx, &col).await?;
            }
            return self.ensure_full(tenant, rec.id, id).await;
        }
        let res = match self.with_col(id, |rt| full_only(rt)) {
            true => Err(EngineError::Sync(SyncError::CursorExpired)),
            false => {
                self.read_pass(tenant, cx, &col, col.cursor.clone(), Start::Full, None)
                    .await
            }
        };
        match res {
            // The unfinished full read gives the next cursor.
            Err(EngineError::Sync(SyncError::CursorExpired)) if col.active_read.is_some() => {
                self.ensure_full(tenant, rec.id, id).await
            }
            Err(EngineError::Sync(SyncError::CursorExpired)) => {
                // Expired right after the full read that issued it, twice in a
                // row (live: a Google holiday calendar answers every fresh token
                // with 410), or a cursor that says no delta is possible: the
                // provider gives no usable delta here, so every sync is a full
                // read. One expiry alone is an ordinary expired token.
                let (was, is) = self.with_col(id, |rt| {
                    let was = full_only(rt);
                    if !was && rt.full_reads > 1 {
                        rt.full_only_until = Some(after(now, DELTA_RETRY));
                    }
                    (was, full_only(rt))
                });
                match (was, is) {
                    (false, true) => {
                        tracing::info!(collection = %id, retry_in = ?DELTA_RETRY, "no usable delta cursor after a full read; full reads only, at the poll interval")
                    }
                    (false, false) => {
                        tracing::info!(collection = %id, "delta cursor expired; full read")
                    }
                    (true, _) => {
                        tracing::debug!(collection = %id, "full-read-only collection; full read")
                    }
                }
                let r = self.full_read(tenant, cx, &col).await?;
                self.finish(rec, cx, &col, r, Ended::Full).await
            }
            // The delta listed the whole collection (`Pass::Full`, a ctag
            // change): what it did not list is gone, as after a full read.
            Ok(Some(r)) => self.finish(rec, cx, &col, r, Ended::Listed).await,
            Ok(None) => {
                self.synced(rec, cx, &col, Ended::Delta).await?;
                self.whole_again(tenant, &col).await
            }
            Err(e) => Err(e),
        }
    }

    /// The window around today, read before the full read so the user sees
    /// current data early. It deletes nothing.
    async fn window_read(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<(), EngineError> {
        let now = self.now();
        let c = &self.inner.config;
        let start = now.saturating_sub(c.window_back).unwrap_or(Timestamp::MIN);
        let Some(w) = TimeWindow::new(start, after(now, c.window_forward)) else {
            return Ok(());
        };
        self.read_pass(tenant, cx, col, None, Start::Window(w), None)
            .await?;
        self.set_status(tenant, col.account, col.id, move |s| {
            s.coverage = Coverage::Window(w)
        })
        .await
    }

    /// A full read from scratch under a new read id.
    pub(crate) async fn full_read(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<ReadId, EngineError> {
        let last = col.active_read.max(col.last_read).map_or(0, |r| r.0);
        let r = ReadId(last + 1);
        self.read_pass(tenant, cx, col, None, Start::Full, Some(r))
            .await?;
        Ok(r)
    }

    /// Reads pages until the provider's last one; one transaction per page.
    /// Returns the read the pages were part of: `read`, or a new one started
    /// by a delta whose pages turned out a full listing (`Pass::Full`). Beside
    /// an unfinished full read such a delta is `CursorExpired`: the stored
    /// cursor may be a position inside that read (an older version stored it
    /// there), and what follows it is not the whole collection.
    ///
    /// shortcut: no pipelining, the next page is requested only after the
    /// previous one committed; overlap fetch and commit once full reads of
    /// large calendars are measured too slow.
    pub(crate) async fn read_pass(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        cursor: Option<Cursor>,
        start: Start,
        read: Option<ReadId>,
    ) -> Result<Option<ReadId>, EngineError> {
        // Whether the stored cursor is one inside a listing is known only of
        // what this process read.
        let ended = self.with_col(col.id, |rt| std::mem::take(&mut rt.listed));
        let resumed = read.is_some() && cursor.is_some();
        let mut listing = Listing {
            read,
            began: (cursor.is_none() || (ended && !resumed)).then(|| self.now()),
        };
        let mut hint = FetchHint::new(start);
        hint.page_size = self.inner.config.page_size;
        let mut pages = cx.provider.changes(cx, &col.remote.remote, cursor, hint);
        let mut exceptions = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            if listing.read.is_none() && page.pass == Pass::Full {
                if col.active_read.is_some() && !col.read_complete {
                    return Err(SyncError::CursorExpired.into());
                }
                let last = col.active_read.max(col.last_read).map_or(0, |r| r.0);
                listing.read = Some(ReadId(last + 1));
            }
            let last = page.last;
            self.ingest(tenant, cx, col, page, &listing, &mut exceptions)
                .await?;
            if last {
                self.with_col(col.id, |rt| rt.listed = true);
                break;
            }
        }
        Ok(listing.read)
    }

    /// Fetches the page's changed stubs (plan 3.4), decodes and expands the
    /// page off the runtime, then commits it with its cursor.
    ///
    /// A delta page adds its exceptions to `exceptions`; the delta's last
    /// page also removes those whose series is gone (`ingest::orphans`).
    async fn ingest(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        page: ChangePage,
        listing: &Listing,
        exceptions: &mut Vec<ingest::Exception>,
    ) -> Result<Seq, EngineError> {
        let ChangePage {
            pass,
            mut upserts,
            stubs,
            mut removals,
            cursor,
            last,
            ..
        } = page;
        let id = col.id;
        let hashed = upserts
            .iter()
            .map(|o| &o.validator)
            .chain(stubs.iter().filter_map(|s| s.validator.as_ref()))
            .any(|v| v.0.starts_with(HASH_VALIDATOR));
        let index = self.index();
        let storage = self.inner.storage.clone();
        let keys: Vec<RemoteKey> = upserts
            .iter()
            .map(|o| o.key.clone())
            .chain(stubs.iter().map(|s| s.key.clone()))
            .collect();
        let known = blocking(move || Ok(storage.open(tenant)?.items_by_remote(id, &keys)?)).await?;
        let mut unchanged = Vec::new();
        let mut direct = Vec::new();
        for stub in stubs {
            // An equal validator is unchanged whatever its versions: a stale
            // view is the re-decode's job, not a reason to download.
            let same = known.iter().any(|v| {
                v.key == stub.key && !v.tombstone && stub.validator.as_ref() == Some(&v.validator)
            });
            match same {
                true => unchanged.push(stub.key),
                false => direct.push(stub.key),
            }
        }
        // An object `fetch` does not return was deleted since the listing:
        // absence removes it after a full read, the next delta otherwise. One
        // the provider refuses is left for the next full read; where it
        // refuses every one of several, it is the request it refuses.
        let refs = asof::refs(col, direct.iter().cloned());
        let (found, refused) = self.fetch_each(cx, id, refs).await?;
        if refused.len() > 1 && refused.len() == direct.len() {
            let e = format!("the provider refuses all {} changed objects", refused.len());
            return Err(SyncError::Permanent(e.into()).into());
        }
        upserts.extend(found);
        let asof = AsOf::listing(listing.began, &known, direct, &removals);
        // A delta's exceptions, and the stored ones of the masters it removes.
        let delta = pass == Pass::Delta;
        let listed_keys: Vec<RemoteKey> = upserts.iter().map(|o| o.key.clone()).collect();
        if delta && !removals.is_empty() {
            let removed = removals.clone();
            let stored = self
                .read(tenant, move |s| s.exceptions_of(id, &removed))
                .await?;
            exceptions.extend(stored.into_iter().map(|(key, master)| ingest::Exception {
                key,
                master,
                seen: ingest::Seen::Stored,
            }));
        }
        let codecs = cx.codecs;
        let (upserts, more, listed) = blocking(move || {
            let listed = match pass {
                Pass::Delta => ingest::exceptions(&upserts, &codecs),
                _ => Vec::new(),
            };
            let (upserts, more) = ingest::prepare(upserts, known, &codecs, index);
            Ok((upserts, more, listed))
        })
        .await?;
        exceptions.extend(listed);
        unchanged.extend(more);
        // A delta that may go on where another one stopped has only its own
        // exceptions; the store has those of the pages before.
        if delta && last && listing.began.is_none() {
            self.strays(tenant, cx, col, exceptions).await?;
        }
        if delta && last && !exceptions.is_empty() {
            let orphans = self
                .orphans(tenant, id, exceptions, listed_keys, &removals)
                .await?;
            for k in orphans {
                if !removals.contains(&k) {
                    removals.push(k);
                }
            }
        }
        let changed = !upserts.is_empty() || !removals.is_empty();
        self.with_col(id, |rt| {
            rt.changed |= changed;
            rt.hashed |= hashed;
        });
        let end = (last && pass != Pass::Window).then(|| cursor.clone());
        // The end of a full listing is `finish`, once its deletions are done.
        // In the precision of the store, so that memory and row compare equal.
        let synced_at = (last && delta && listing.read.is_none()).then(|| {
            let now = self.now();
            now - SignedDuration::from_nanos(i64::from(now.subsec_nanosecond() % 1000))
        });
        let at = crate::whole::position(col, listing.read, last, &cursor);
        let cursor = if at.is_some() { None } else { cursor };
        if changed && listing.read.is_none() {
            // What is left of an unfinished listing may be older than this.
            self.with_col(id, |rt| rt.reading = None);
        }
        let w = PageWrite {
            collection: id,
            pass,
            read: listing.read,
            last,
            cursor,
            synced_at,
            upserts,
            unchanged,
            removals,
            conflicts: Vec::new(),
            merged: Vec::new(),
            versions: Vec::new(),
            exceptions: Vec::new(),
        };
        let seq = self.commit_page(tenant, cx, col, w, asof).await?.0;
        if listing.read.is_some() {
            self.with_col(id, |rt| rt.reading = at);
        }
        if synced_at.is_some() {
            self.with_col(id, |rt| rt.synced_at = synced_at);
        }
        if end.is_some() {
            self.with_col(id, |rt| rt.listed_to = end);
            self.listing_ended(tenant, id);
        }
        Ok(seq)
    }

    /// Adds to the delta's `exceptions` those that the store knows of series
    /// not live. One stored as not cancelled is read directly first, unless
    /// this delta listed it: a deletion took it, or it stays without its
    /// series (an invitation to one occurrence), and the store looks alike.
    async fn strays(
        &self,
        tenant: TenantId,
        cx: &Cx,
        col: &CollectionState,
        exceptions: &mut Vec<ingest::Exception>,
    ) -> Result<(), EngineError> {
        let id = col.id;
        let listed: HashSet<RemoteKey> = exceptions
            .iter()
            .filter(|e| e.seen == ingest::Seen::Live)
            .map(|e| e.key.clone())
            .collect();
        let unsure = self
            .read(tenant, move |s| {
                let views = s.stray_exceptions(id)?;
                let live = ingest::stored_exceptions(&views)?;
                let live = live.iter().filter(|e| e.seen == ingest::Seen::Live);
                let live: Vec<_> = live.filter(|e| !listed.contains(&e.key)).collect();
                let masters: Vec<_> = live.iter().map(|e| e.master.clone()).collect();
                // Without a master there was no deletion to miss.
                let masters = s.items_by_remote(id, &masters)?;
                let gone: HashSet<_> = masters.iter().map(|m| &m.key).collect();
                let keys = live.iter().filter(|e| gone.contains(&e.master));
                let keys: Vec<_> = keys.map(|e| e.key.clone()).collect();
                s.items_by_remote(id, &keys)
            })
            .await?;
        self.verify(tenant, cx, col, unsure, None).await?;
        let stored = self
            .read(tenant, move |s| {
                ingest::stored_exceptions(&s.stray_exceptions(id)?)
            })
            .await?;
        let cancelled = |e: &ingest::Exception| e.seen == ingest::Seen::Cancelled;
        exceptions.extend(stored.into_iter().filter(cancelled));
        Ok(())
    }

    /// The delta's `exceptions` whose series is gone, from whether each
    /// master is live once the last page is written: the store has the
    /// earlier pages, the last page lists `listed` and removes `removals`.
    async fn orphans(
        &self,
        tenant: TenantId,
        id: CollectionId,
        exceptions: &[ingest::Exception],
        listed: Vec<RemoteKey>,
        removals: &[RemoteKey],
    ) -> Result<Vec<RemoteKey>, EngineError> {
        let masters: Vec<RemoteKey> = exceptions.iter().map(|e| e.master.clone()).collect();
        let stored = self
            .read(tenant, move |s| s.items_by_remote(id, &masters))
            .await?;
        let mut live: std::collections::HashMap<RemoteKey, bool> =
            stored.into_iter().map(|s| (s.key, !s.tombstone)).collect();
        live.extend(listed.into_iter().map(|k| (k, true)));
        live.extend(removals.iter().map(|k| (k.clone(), false)));
        Ok(ingest::orphans(exceptions, &live))
    }

    /// Ends a completed full read: deletes what it did not see. Every missing
    /// item is read directly first: a listing may be short without an error,
    /// and the removal meets the edits still waiting for the item. Where a
    /// delta turned out a full listing ([`Ended::Listed`]), that is so above
    /// the guard threshold; below it, for the items a listing never overrules
    /// (`crate::asof`).
    async fn finish(
        &self,
        rec: &AccountRecord,
        cx: &Cx,
        col: &CollectionState,
        r: ReadId,
        ended: Ended,
    ) -> Result<(), EngineError> {
        let (tenant, id) = (rec.tenant, col.id);
        let missing = self.read(tenant, move |s| s.unseen_count(id, r)).await?;
        if missing > 0 {
            self.with_col(id, |rt| rt.changed = true);
        }
        let batch = self.inner.config.guard_batch.max(1);
        let all = ended == Ended::Full || missing > self.inner.config.guard_threshold;
        if all && missing > 0 {
            tracing::info!(collection = %id, missing, "verifying missing items before deletion");
        }
        let mut from: Option<RemoteKey> = None;
        let mut more = missing > 0;
        while more {
            let (keys, mut known) = self
                .read(tenant, move |s| {
                    let keys = s.unseen(id, r, from.as_ref(), batch)?;
                    let known = s.items_by_remote(id, &keys)?;
                    Ok((keys, known))
                })
                .await?;
            known.retain(|s| all || s.versions.is_some());
            self.verify(tenant, cx, col, known, Some(r)).await?;
            more = keys.len() >= batch as usize;
            from = keys.last().cloned();
        }
        self.write(tenant, move |s| s.finish_full_read(id, r))
            .await?;
        self.synced(rec, cx, col, ended).await
    }

    /// [`Provider::fetch`] in calls of at most `limits.max_batch` refs.
    pub(crate) async fn fetch(
        &self,
        cx: &Cx,
        refs: Vec<RemoteRef>,
    ) -> Result<Vec<RemoteObject>, EngineError> {
        let mut out = Vec::new();
        for chunk in refs.chunks(fetch_batch(cx)) {
            out.extend(cx.provider.fetch(cx, chunk).await?);
        }
        Ok(out)
    }

    /// [`Engine::fetch`] where one object must not hold the others: a batch
    /// that ends in a permanent error is read one by one. Returns what was
    /// found, and the keys the provider refuses, which says nothing about
    /// whether those objects exist. Any other error is of the whole call.
    pub(crate) async fn fetch_each(
        &self,
        cx: &Cx,
        id: CollectionId,
        refs: Vec<RemoteRef>,
    ) -> Result<(Vec<RemoteObject>, Vec<RemoteKey>), EngineError> {
        let (mut out, mut refused) = (Vec::new(), Vec::new());
        for chunk in refs.chunks(fetch_batch(cx)) {
            match cx.provider.fetch(cx, chunk).await {
                Err(SyncError::Permanent(_)) => {}
                found => {
                    out.extend(found?);
                    continue;
                }
            }
            for one in chunk {
                match cx.provider.fetch(cx, std::slice::from_ref(one)).await {
                    Err(SyncError::Permanent(e)) => {
                        // No key: a DAV path may name the user.
                        tracing::warn!(collection = %id, error = %e, "the provider refuses to give one item; it stays as it is stored");
                        refused.push(one.key.clone());
                    }
                    found => out.extend(found?),
                }
            }
        }
        Ok((out, refused))
    }

    /// Records a successful sync, makes sure a push channel exists and
    /// schedules the safety poll.
    async fn synced(
        &self,
        rec: &AccountRecord,
        cx: &Cx,
        col: &CollectionState,
        ended: Ended,
    ) -> Result<(), EngineError> {
        let now = self.now();
        let full = ended == Ended::Full;
        let c = &self.inner.config;
        let no_delta = delta_support(&*cx.provider, col) == Some(DeltaSupport::None);
        let (full_reads, full_only, quiet, hashed) = self.with_col(col.id, |rt| {
            rt.full_reads = if full { rt.full_reads + 1 } else { 0 };
            if !full {
                // A delta worked: the cursor is usable again.
                rt.full_only_until = None;
            }
            rt.quiet = match std::mem::take(&mut rt.changed) {
                true => 0,
                false => rt.quiet.saturating_add(1),
            };
            // Full-read-only until a delta works, also once the retry is due:
            // the read that ends past it is no reason to back off.
            let full_only = no_delta || rt.full_only_until.is_some();
            (rt.full_reads, full_only, rt.quiet, rt.hashed)
        });
        // A third full read without a delta between, on a collection not
        // known to be full-read-only: a guard against a cursor that keeps
        // expiring on some other path, so the collection cannot spin.
        let backed_off =
            (!full_only && full_reads > 2).then(|| backoff(c.poll_every, full_reads - 3));
        let error = backed_off.map(|wait| {
            tracing::warn!(collection = %col.id, full_reads, ?wait, "no usable delta cursor after a full read; backing off");
            CollectionError {
                message: format!(
                    "no usable delta cursor after {full_reads} full reads in a row; next read in {} s",
                    wait.as_secs()
                ),
                at: now,
                permanent: false,
            }
        });
        // A delta has no error to store: `full_reads` is 0 after it.
        if ended != Ended::Delta {
            self.set_status(rec.tenant, rec.id, col.id, move |s| {
                if full {
                    s.coverage = Coverage::Full;
                    s.full_read_at = Some(now);
                }
                s.synced_at = Some(now);
                s.error = error;
            })
            .await?;
        }
        let push = self.ensure_channel(rec, cx, col).await?;
        let adaptive = || self.adaptive(rec.tenant, quiet, hashed);
        let every = match push {
            _ if let Some(wait) = backed_off => wait,
            // No catch-up delta: each sync of such a collection is a full read.
            Push::Existing if full_only => c.poll_every_push,
            _ if full_only => adaptive(),
            // A full read ends at its own snapshot, and a sync job arriving
            // during it only deferred to it; a new channel missed what changed
            // before it existed. One delta now picks both up.
            _ if full => crate::COALESCE,
            Push::Opened => crate::COALESCE,
            Push::Existing => c.poll_every_push,
            Push::None => adaptive(),
        };
        let mut job = sync_job(rec.tenant, rec.id, col.id, Lane::Sync, now);
        let id = col.id;
        let check = self.read(rec.tenant, move |s| s.next_check(id)).await?;
        let due = after(now, every);
        job.due = check.map_or(due, |at| due.min(at.max(now)));
        self.enqueue(job).await
    }

    /// The adaptive poll interval of a collection without push (plan 7.2):
    /// `min · 2^quiet` within the bounds of the tenant's interest, ±10 %.
    fn adaptive(&self, tenant: TenantId, quiet: u32, hashed: bool) -> Duration {
        let c = &self.inner.config;
        let now = self.now();
        let touched = self
            .inner
            .interest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tenant)
            .copied();
        let bounds = match touched {
            // Every read of a hashed collection downloads every body: it does
            // not poll faster than normal, while sleeping it sleeps too.
            Some(t) if after(t, c.active_for) > now && hashed => c.poll_normal,
            Some(t) if after(t, c.active_for) > now => c.poll_active,
            // Interest before a restart is unknown: it counts from the start.
            t => {
                let since = t.map_or(self.inner.started, |t| t.max(self.inner.started));
                match after(since, c.sleep_after) <= now {
                    true => c.poll_sleeping,
                    false => c.poll_normal,
                }
            }
        };
        let base = bounds
            .min
            .saturating_mul(1 << quiet.min(20))
            .min(bounds.max)
            .max(bounds.min);
        use std::hash::BuildHasher;
        let r = std::hash::RandomState::new().hash_one(());
        let f = (r % 2001) as f64 / 1000.0 - 1.0;
        base.mul_f64(1.0 + 0.1 * f)
    }

    pub(crate) async fn ensure_full(
        &self,
        tenant: TenantId,
        account: AccountId,
        id: CollectionId,
    ) -> Result<(), EngineError> {
        let mut job = sync_job(tenant, account, id, Lane::Background, self.now());
        job.dedup = Some(format!("full:{id}"));
        self.enqueue(job).await
    }

    /// Opens a push channel for the collection unless one is open; failing
    /// to open one only means polling. Stops pending channels left behind.
    async fn ensure_channel(
        &self,
        rec: &AccountRecord,
        cx: &Cx,
        col: &CollectionState,
    ) -> Result<Push, EngineError> {
        let (Some(push), Some(callback)) = (cx.provider.push(), &self.inner.config.callback) else {
            return Ok(Push::None);
        };
        if push_support(&*cx.provider, col) == Some(PushSupport::None) {
            return Ok(Push::None);
        }
        let (tenant, account, id) = (rec.tenant, rec.id, col.id);
        let channels = self.collection_channels(tenant, account, id).await?;
        if let Some(open) = channels.iter().find_map(ChannelRecord::open) {
            self.stop_pending(cx, push, &channels, open).await?;
            return Ok(Push::Existing);
        }
        let now = self.now();
        if self.with_col(id, |rt| rt.push_refused_until.is_some_and(|t| t > now)) {
            return Ok(Push::None);
        }
        match self
            .open_channel(cx, push, callback, tenant, col, &channels)
            .await?
        {
            Ok(sub) => Ok(match self.put_channel(cx, tenant, id, sub).await? {
                true => Push::Opened,
                false => Push::None,
            }),
            Err(SyncError::Permanent(e)) => {
                self.refuse_push(id, &e);
                Ok(Push::None)
            }
            Err(e) => {
                tracing::warn!(collection = %id, error = %e, "push channel not opened; polling");
                Ok(Push::None)
            }
        }
    }

    /// The provider refused a push channel: poll only, ask again after [`PUSH_RETRY`].
    fn refuse_push(&self, id: CollectionId, e: &musubi_model::error::BoxError) {
        tracing::warn!(collection = %id, error = %e, retry_in = ?PUSH_RETRY, "push channel refused; polling only");
        let until = after(self.now(), PUSH_RETRY);
        self.with_col(id, |rt| rt.push_refused_until = Some(until));
    }

    /// Stores a new open channel (replacing its pending row) and schedules its
    /// renewal at two thirds of its life. Returns false, after stopping it, if
    /// the account is no longer syncing (a removal that started while it was
    /// being opened).
    async fn put_channel(
        &self,
        cx: &Cx,
        tenant: TenantId,
        collection: CollectionId,
        sub: Subscription,
    ) -> Result<bool, EngineError> {
        let account = cx.account;
        let state = self.account(account).await?.map(|r| r.state);
        let ch = ChannelRecord {
            tenant,
            account,
            collection,
            state: ChannelState::Open(sub.clone()),
        };
        if !matches!(state, Some(AccountState::Active | AccountState::Connecting)) {
            self.drop_channels(Some(cx), std::slice::from_ref(&ch), None)
                .await?;
            return Ok(false);
        }
        let now = self.now();
        let left = (sub.expiration.as_second() - now.as_second()).max(0);
        let renew = Timestamp::from_second(now.as_second() + (left * 2 / 3).max(60))
            .unwrap_or(sub.expiration);
        let job = JobSpec {
            tenant: ch.tenant,
            lane: Lane::Background,
            kind: JobKind::RenewChannel {
                channel: sub.channel.clone(),
            },
            priority: 0,
            due: renew,
            dedup: Some(format!("renew:{}", sub.channel.0)),
        };
        // The renewal job names the channel, so the channel row goes first.
        self.ctl(move |c| c.put_channel(&ch)).await?;
        self.enqueue(job).await?;
        Ok(true)
    }

    /// Replaces a channel before it expires, then stops the old one.
    async fn renew(&self, cx: &Cx, old: &ChannelRecord) -> Result<(), EngineError> {
        if let (Some(push), Some(callback)) = (cx.provider.push(), &self.inner.config.callback)
            && let Some(col) = self.collection(old.tenant, old.collection).await?
            && !col.gone
        {
            let channels = self
                .collection_channels(old.tenant, old.account, old.collection)
                .await?;
            let opened = self
                .open_channel(cx, push, callback, old.tenant, &col, &channels)
                .await?;
            let sub = match opened {
                Ok(sub) => sub,
                // Refused now: like a first refusal, the collection is polled
                // only. Its row would otherwise read as a live channel until
                // long after Google's has expired.
                Err(SyncError::Permanent(e)) => {
                    self.refuse_push(col.id, &e);
                    self.drop_channels(Some(cx), std::slice::from_ref(old), Some(&col))
                        .await?;
                    let now = self.now();
                    return self
                        .enqueue(sync_job(old.tenant, old.account, col.id, Lane::Sync, now))
                        .await;
                }
                Err(e) => return Err(e.into()),
            };
            self.put_channel(cx, old.tenant, old.collection, sub)
                .await?;
        }
        self.drop_channels(Some(cx), std::slice::from_ref(old), None)
            .await
    }

    /// Moves the occurrence index horizon of the tenant's series forward.
    /// A series that cannot be expanded keeps its rows and horizon and is
    /// reported by `range` as unindexed past it.
    async fn extend_index(&self, tenant: TenantId) -> Result<(), EngineError> {
        let c = &self.inner.config;
        let now = self.now();
        let until = after(now, c.index_forward);
        let row_limit = c.index_row_limit;
        let mut seen = HashSet::new();
        loop {
            let limit = u32::try_from(seen.len())
                .unwrap_or(u32::MAX)
                .saturating_add(EXTEND_BATCH);
            let refs = self
                .read(tenant, move |s| s.series_to_extend(until, limit))
                .await?;
            let more = refs.len() >= limit as usize;
            let fresh: Vec<_> = refs.into_iter().filter(|r| seen.insert(r.entity)).collect();
            if fresh.is_empty() {
                break;
            }
            let storage = self.inner.storage.clone();
            let extensions = blocking(move || {
                let store = storage.open(tenant)?;
                let mut out = Vec::new();
                for r in fresh {
                    let inc = Include {
                        placements: false,
                        raw: false,
                    };
                    let Some((kind, json)) = store
                        .entity(r.entity, inc)?
                        .and_then(|e| Some((e.kind, e.canonical?)))
                    else {
                        continue;
                    };
                    match ingest::extension(kind, json.get(), r.indexed_until, until, row_limit) {
                        Ok((rows, last)) => out.push(SeriesExtension {
                            entity: r.entity,
                            from: r.indexed_until,
                            rows,
                            indexed_until: until,
                            last,
                        }),
                        Err(e) => tracing::warn!(entity = %r.entity, error = %e, "series index not extended"),
                    }
                }
                Ok(out)
            })
            .await?;
            if !extensions.is_empty() {
                let w = OccurrenceWrite { extensions };
                self.write(tenant, move |s| s.extend_occurrences(&w))
                    .await?;
            }
            if !more {
                break;
            }
        }
        self.enqueue(extend_job(tenant, after(now, c.extend_every)))
            .await
    }

    /// Prunes what the tenant's store kept longer than [`Config::retention`]
    /// and asks for the next pass. The tenant's other writes run between its
    /// steps. A run whose clock is in doubt is skipped
    /// ([`TenantStore::prune_clock`]). SQLite reuses the freed pages, so
    /// `main.db` stops growing once a retention period is full; it never
    /// shrinks.
    ///
    /// [`Config::retention`]: crate::Config::retention
    async fn maintain(&self, tenant: TenantId) -> Result<(), EngineError> {
        let c = &self.inner.config;
        let now = self.now();
        // Out of range keeps everything.
        let cut = now.saturating_sub(c.retention).unwrap_or(Timestamp::MIN);
        match self.write(tenant, move |s| s.prune_clock(now, cut)).await? {
            PruneClock::Steady => {
                let mut p = PruneInfo::default();
                let mut next = Some(PruneStep::default());
                while let Some(step) = next {
                    p = p.and(self.write(tenant, move |s| s.prune(cut, step)).await?);
                    next = p.next;
                }
                tracing::info!(
                    %tenant,
                    changes = p.changes,
                    tombstones = p.tombstones,
                    raw = p.raw,
                    conflicts = p.conflicts,
                    mutations = p.mutations,
                    oldest = p.oldest.0,
                    "tenant pruned"
                );
            }
            PruneClock::Behind { newest } => {
                tracing::warn!(%tenant, %now, %newest, "pruning skipped once: the clock is behind what is stored")
            }
            PruneClock::Ahead { last } => {
                tracing::warn!(%tenant, %now, %last, "pruning skipped once: the clock is ahead by more than the retention, or the node was off that long")
            }
        }
        self.enqueue(maintain_job(tenant, after(now, c.maintain_every)))
            .await
    }

    /// Whether, once called, `account` has the reason of its mark
    /// `ReauthRequired` on its collections and was not reconnected since. Asked
    /// inside a write of `main.db`: a reason written later then wins, and one
    /// written before is seen.
    pub(crate) fn refused(&self, account: AccountId) -> impl Fn() -> bool + Send + 'static {
        let (rev, inner) = (self.revision(account), self.inner.clone());
        move || {
            let map = inner.accounts.lock().unwrap_or_else(|e| e.into_inner());
            let refused = map.get(&account).and_then(|rt| rt.refused);
            refused.is_some_and(|r| r >= rev)
        }
    }

    /// Changes the status of a collection of `account`. A refused account
    /// keeps the stored error, which says why it needs a new sign-in; only the
    /// `missing_scope` marker replaces it, as [`Engine::require_reauth`] keeps
    /// that one.
    async fn set_status(
        &self,
        tenant: TenantId,
        account: AccountId,
        id: CollectionId,
        f: impl FnOnce(&mut CollectionStatus) + Send + 'static,
    ) -> Result<(), EngineError> {
        let refused = self.refused(account);
        let seen = self.with_col(id, |rt| rt.synced_at);
        self.write(tenant, move |s| {
            let Some(col) = s.collections()?.into_iter().find(|c| c.id == id) else {
                return Ok(());
            };
            let mut status = col.status;
            status.synced_at = status.synced_at.max(seen);
            let stored = status.error.clone();
            f(&mut status);
            let marker = status
                .error
                .as_ref()
                .is_some_and(|e| e.message == MISSING_SCOPE);
            if !marker && refused() {
                status.error = stored;
            }
            s.set_collection_state(id, &status)
        })
        .await
    }

    pub(crate) async fn collections(
        &self,
        tenant: TenantId,
    ) -> Result<Vec<CollectionState>, EngineError> {
        self.read(tenant, |s| s.collections()).await
    }

    pub(crate) async fn collection(
        &self,
        tenant: TenantId,
        id: CollectionId,
    ) -> Result<Option<CollectionState>, EngineError> {
        Ok(self
            .collections(tenant)
            .await?
            .into_iter()
            .find(|c| c.id == id))
    }

    pub(crate) fn lock(&self, id: CollectionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.inner.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(id).or_default().clone()
    }

    pub(crate) fn account_lock(&self, id: AccountId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inner
            .account_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locks.entry(id).or_default().clone()
    }
}

/// The collection's delta support: its own, else its kind's default.
fn delta_support(provider: &dyn Provider, col: &CollectionState) -> Option<DeltaSupport> {
    col.remote.delta.or_else(|| {
        let d = provider.descriptor();
        d.kinds
            .iter()
            .find(|k| k.kind == col.remote.kind)
            .map(|k| k.delta)
    })
}

/// The collection's push support: its own, else its kind's default.
fn push_support(provider: &dyn Provider, col: &CollectionState) -> Option<PushSupport> {
    col.remote.push.or_else(|| {
        let d = provider.descriptor();
        d.kinds
            .iter()
            .find(|k| k.kind == col.remote.kind)
            .map(|k| k.push)
    })
}

/// A collection's push channel after [`Engine::ensure_channel`].
enum Push {
    /// None: the collection is polled.
    None,
    /// It had one already.
    Existing,
    /// Opened just now.
    Opened,
}

pub(crate) fn sync_job(
    tenant: TenantId,
    account: AccountId,
    collection: CollectionId,
    lane: Lane,
    due: Timestamp,
) -> JobSpec {
    JobSpec {
        tenant,
        lane,
        kind: JobKind::Sync {
            account,
            collection,
        },
        priority: 0,
        due,
        dedup: Some(sync_dedup(collection)),
    }
}

/// Spaces an account's requests by the provider's documented rate.
struct Pacer {
    spacing: Option<Duration>,
    next: tokio::sync::Mutex<tokio::time::Instant>,
}

impl Pacer {
    fn new(per_minute: Option<u32>) -> Self {
        Self {
            spacing: per_minute
                .filter(|&n| n > 0)
                .map(|n| Duration::from_secs(60) / n),
            next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }
}

#[async_trait]
impl Limiter for Pacer {
    async fn acquire(&self) {
        let Some(spacing) = self.spacing else { return };
        let mut next = self.next.lock().await;
        tokio::time::sleep_until(*next).await;
        *next = (*next).max(tokio::time::Instant::now()) + spacing;
    }
}

/// A fresh channel id: the collection and the wall-clock time in nanoseconds,
/// strictly increasing within the process. Ids of a crashed run differ by time.
/// 46 characters of `[0-9a-v-]`, within Google's 64 of `[A-Za-z0-9-_+/=]`.
fn new_channel_id(col: CollectionId) -> ChannelId {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let n = now.max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, n, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return ChannelId(format!("{col}-{n}")),
            Err(seen) => last = seen,
        }
    }
}

/// The subscription to stop a pending channel by: its id, with the resource
/// and collection of a known channel of the same collection.
fn pending_sub(id: &ChannelId, known: &Subscription) -> Subscription {
    let mut sub = known.clone();
    sub.channel = id.clone();
    sub
}
