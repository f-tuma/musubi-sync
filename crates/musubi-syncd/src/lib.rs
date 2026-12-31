//! `musubi-syncd`: the server (docs/plan/phase1.md K6, phase2.md K8).
//!
//! HTTP API (`openapi.yaml` next to this crate's `Cargo.toml`), caller
//! authentication, the OAuth flow, DAV connect (`dav`), the Google webhook,
//! the commit bus behind SSE, and the `backup` / `restore` operations. The binary in `main.rs` only
//! parses the command line.
//!
//! **Engine.** [`App::engine`] runs the sync engine over the same stores. Its
//! commits reach SSE through [`CommitBus::notify`]; the OAuth callback starts
//! a new account's discovery, the webhook enqueues the engine's push job, and
//! deleting a tenant removes its accounts through the engine first, so their
//! watch channels are stopped while their tokens still exist. Its registry
//! has the `google` instance (Calendar, Tasks, People), `dav` (CalDAV/CardDAV,
//! codecs of musubi-ical) and `icloud` (the same adapter with profile
//! `icloud`). Only `POST /v1/interest` raises a tenant's polling
//! ([`SyncEngine::touch`]); SSE and reads do not.
//!
//! **Callers.** Every `/v1` route except the OAuth callback, the webhook and
//! `/v1/health` needs `Authorization: Bearer <credential>`:
//!
//! - the instance admin key from the configuration: `/v1/admin/*` only;
//! - a tenant API key (`mk_…`, stored only as SHA-256): the tenant's routes up
//!   to its scope, and `POST /v1/tokens`;
//! - a short-lived token (`mt1.…`, [`crypto`]): like the key it was issued
//!   from, verified without a database lookup.
//!
//! Missing or unknown credentials, a revoked key and an expired or forged
//! token get `401`; a valid credential outside its scope gets `403`. Revoking
//! a key does not end the tokens issued from it: each stays valid until it
//! expires, at most 15 minutes after its issue. A tenant credential only
//! ever opens its own tenant's store, and ids of another tenant's objects
//! answer `404`.
//!
//! Stores are synchronous: handlers call them through [`App::run`]
//! (`spawn_blocking`). Every route except `/v1/stream`, `/v1/health`, `/v1/admin/backup`
//! and `DELETE /v1/admin/tenants/{id}` runs under one shared concurrency limit and a request timeout, so a flood
//! of unknown credentials or webhook calls queues instead of filling the
//! blocking pool; request bodies are capped. Errors, including rejected
//! extractors and unknown routes, are `{"error", "message"}` JSON.

mod admin;
mod clock;
mod codes;
pub mod config;
pub mod crypto;
mod dav;
mod descriptors;
pub mod env;
pub mod health;
mod oauth;
mod push;
mod read;
mod remove;
pub mod report;
mod reread;
mod write;

// Linked so that the dependency graph matches docs/plan/phase1.md chapter 2.
use musubi_recurrence as _;

use std::collections::{HashMap, HashSet};
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use jiff::Timestamp;
use musubi_dav::{DavConfig, DavProvider, DavSetup, Profile};
use musubi_engine::{
    Codecs, DecodeFn, Engine, Exception, Exceptions, Providers, Turn, TurnFn, WriteFn,
};
use musubi_google::{GoogleCodec, GoogleConfig, GoogleProvider, PeopleCodec, TasksCodec};
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::control::{ApiKeyHash, Scope};
use musubi_model::provider::Provider as _;
use musubi_model::{Chain, Contact, Event, Task};
use musubi_model::{ControlStore, Seq, Storage, StoreError, TenantId};
use musubi_store_sqlite::acceptlog::Acceptor;
use musubi_store_sqlite::{LockFile, SqliteControl, SqliteStorage};
use reqwest::Url;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::timeout::TimeoutLayer;

pub use admin::{accept_outbox_loss, backup, restore};
use codes::Code;
pub use codes::ERROR_CODES;
use config::{Config, key32};
use crypto::{Claims, Sealer, Signer, Vault, sha256};

/// Tenants kept open by the storage (LRU).
const OPEN_TENANTS: usize = 64;
/// Default and longest lifetime of a short-lived token.
const TOKEN_TTL: u64 = 900;
const TOKEN_TTL_MAX: u64 = 900;
/// Requests in flight at once (excluding SSE and backup), and their timeout.
const CONCURRENCY: usize = 256;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest request body; the API takes only small JSON objects.
const BODY_LIMIT: usize = 64 * 1024;

/// The sync engine as the node runs it.
pub type SyncEngine = Engine<SqliteStorage>;

/// The running node: stores, adapter, engine, keys and the commit bus.
pub struct App {
    control: Arc<SqliteControl>,
    storage: Arc<SqliteStorage>,
    google: Arc<GoogleProvider>,
    dav: Arc<DavProvider>,
    icloud: Arc<DavProvider>,
    /// `DavSetup::icloud()`, or `dav.icloud_test_entries`.
    icloud_entry: DavSetup,
    engine: SyncEngine,
    /// The accept log: every mutation and delivery record goes through it.
    acceptor: Arc<Acceptor>,
    oauth: oauth::Client,
    http: reqwest::Client,
    signer: Signer,
    sealer: Arc<Sealer>,
    admin_hash: [u8; 32],
    bus: Arc<CommitBus>,
    /// Tenants being deleted: an OAuth callback does not add accounts to them.
    deleting: Mutex<HashSet<TenantId>>,
    /// Held by the one tenant deletion that runs: a second one of the same
    /// tenant finds it done, not half its files.
    removing: tokio::sync::Mutex<()>,
    /// Read while a tenant is created or its rows and data are deleted,
    /// written for a whole backup: `control.db` and `tenants/` name the same
    /// tenants, and one backup runs at a time.
    tenant_set: RwLock<()>,
    data_dir: PathBuf,
    lock: Arc<LockFile>,
    /// Set by [`App::serving`], for the health check.
    workers: OnceLock<health::Workers>,
}

impl App {
    /// Opens the data directory (taking its lock: one node per directory) and
    /// builds everything the routes need. The engine's scheduler is not
    /// started: call [`SyncEngine::start`] and keep its handle.
    pub fn open(c: &Config) -> Result<Arc<Self>, String> {
        c.check()?;
        let data = |e: std::io::Error| format!("{}: {e}", c.data_dir.display());
        musubi_store_sqlite::datadir::private_dir_all(&c.data_dir).map_err(data)?;
        // An existing directory keeps its mode otherwise; it holds every secret.
        musubi_store_sqlite::datadir::set_mode(&c.data_dir, 0o700).map_err(data)?;
        let lock = Arc::new(lock_data_dir(&c.data_dir)?);
        musubi_store_sqlite::datadir::check_start(&c.data_dir, &c.accept_log_dir()).map_err(err)?;
        let control = Arc::new(SqliteControl::open(&c.data_dir.join("control.db")).map_err(err)?);
        // The lock makes this the only node on the directory: leases left by a
        // killed run would hold their jobs for the rest of their term.
        let released = control.release_leases().map_err(err)?;
        if released > 0 {
            tracing::info!(released, "released job leases of a previous run");
        }
        let storage = Arc::new(SqliteStorage::new(&c.data_dir, OPEN_TENANTS).map_err(err)?);
        let url = |name: &str, v: &str| Url::parse(v).map_err(|e| format!("{name}: {e}"));
        let g = &c.google;
        let clock = Arc::new(clock::SystemClock);
        let google = Arc::new(
            GoogleProvider::new(
                GoogleConfig {
                    client_id: g.client_id.clone(),
                    client_secret: SecretString::from(g.client_secret.clone()),
                    api_base: url("google.api_base", &g.api_base)?,
                    token_url: url("google.token_url", &g.token_url)?,
                    tasks_base: url("google.tasks_api_base", &g.tasks_api_base)?,
                    people_base: url("google.people_api_base", &g.people_api_base)?,
                    discover_tasks_people: true,
                    requests_per_minute: Some(g.requests_per_minute),
                },
                clock.clone(),
                {
                    let control = control.clone();
                    move |a| {
                        let account = control.account(a)?.ok_or(StoreError::NotFound)?;
                        Ok(account.subject)
                    }
                },
            )
            .map_err(err)?,
        );
        let dav_config = DavConfig {
            allow_private: c.dav.allow_private,
        };
        let dav = Arc::new(DavProvider::new(dav_config).map_err(err)?);
        let icloud = Arc::new(DavProvider::with_profile(dav_config, Profile::Icloud).map_err(err)?);
        let icloud_entry = dav::icloud_entry(&c.dav)?;
        // GoogleProvider::new installed the ring provider reqwest needs.
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(err)?;
        let public = base_url(url("public_url", &c.public_url)?);
        let sealer = Arc::new(Sealer::new(&key32("token_key", &c.token_key)?));
        let bus = Arc::new(CommitBus::default());
        let sink = bus.clone();
        let callback = public.join("v1/webhooks/google").map_err(err)?;
        let turns: TurnFn = {
            let google = google.clone();
            Arc::new(move |account, kind| {
                let google = google.clone();
                Box::pin(async move {
                    let turn = google.turn(account, kind).await?;
                    Ok(turn.map(|t| Box::new(t) as Turn))
                })
            })
        };
        let engine = Engine::new(
            storage.clone(),
            Providers::new()
                .with_turns(google.descriptor().id.clone(), turns)
                .with(
                    google.clone(),
                    Codecs {
                        event: Some(DecodeFn::of::<GoogleCodec>()),
                        task: Some(DecodeFn::of::<TasksCodec>()),
                        contact: Some(DecodeFn::of::<PeopleCodec>()),
                        contact_group: None,
                        event_write: Some(WriteFn::of::<Event, GoogleCodec>()),
                        task_write: Some(WriteFn::of::<Task, TasksCodec>()),
                        contact_write: Some(WriteFn::of::<Contact, PeopleCodec>()),
                        created_key: Some(musubi_google::created_key),
                        exceptions: Some(google_exceptions()),
                        own_address: Some(musubi_google::own_address),
                        excerpt: Some(musubi_google::excerpt),
                    },
                )
                .with(dav.clone(), dav_codecs())
                .with(icloud.clone(), dav_codecs()),
            control.clone(),
            Arc::new(Vault {
                control: control.clone(),
                sealer: sealer.clone(),
            }),
            clock,
            Arc::new(move |tenant, head| {
                // Committed, not yet announced on `/v1/stream`.
                #[cfg(feature = "crash-points")]
                musubi_store_sqlite::crash::point("commit-sse", true);
                sink.notify(tenant, head)
            }),
            c.sync.engine(musubi_engine::Config {
                callback: Some(callback.as_str().parse().map_err(err)?),
                ..Default::default()
            })?,
        );
        let acceptor = write::open_acceptor(c, &control, &storage, &engine)?;
        Ok(Arc::new(Self {
            control,
            storage,
            google,
            dav,
            icloud,
            icloud_entry,
            engine,
            acceptor,
            oauth: oauth::Client {
                client_id: g.client_id.clone(),
                client_secret: SecretString::from(g.client_secret.clone()),
                auth_url: url("google.auth_url", &g.auth_url)?,
                token_url: url("google.token_url", &g.token_url)?,
                revoke_url: url("google.revoke_url", &g.revoke_url)?,
                redirect_uri: public
                    .join("v1/oauth/google/callback")
                    .map_err(err)?
                    .to_string(),
            },
            http,
            signer: Signer::new(&key32("signing_key", &c.signing_key)?)?,
            sealer,
            admin_hash: sha256(c.admin_key.as_bytes()),
            bus,
            deleting: Mutex::default(),
            removing: tokio::sync::Mutex::default(),
            tenant_set: RwLock::default(),
            data_dir: c.data_dir.clone(),
            lock,
            workers: OnceLock::new(),
        }))
    }

    /// The HTTP API.
    pub fn router(self: Arc<Self>) -> Router {
        let bounded = Router::new()
            .route("/v1/accounts", post(oauth::start))
            .route("/v1/accounts/dav", post(dav::connect))
            .route(
                "/v1/accounts/{id}",
                get(read::account).delete(remove::remove_account),
            )
            .route("/v1/interest", post(interest))
            .route("/v1/collections", get(read::collections))
            .route("/v1/reread", post(reread::reread))
            .route("/v1/entities", get(read::entities))
            .route("/v1/entities/{id}", get(read::entity))
            .route("/v1/items", get(read::items))
            .route("/v1/items/{id}", get(read::item))
            .route("/v1/changes", get(read::changes))
            .route("/v1/mutations/{id}", get(write::mutation))
            .route("/v1/mutations/{id}/resolve", post(write::resolve))
            .route("/v1/conflicts", get(write::conflicts))
            .route("/v1/conflicts/{id}/resolve", post(write::resolve_conflict))
            .route("/v1/tokens", post(tokens))
            .route("/v1/oauth/google/callback", get(oauth::callback))
            .route("/v1/webhooks/google", post(push::google))
            .route("/v1/admin/tenants", post(admin::create_tenant))
            .route("/v1/admin/tenants/{id}/keys", post(admin::create_key))
            .route("/v1/admin/tenants/{id}/stats", get(admin::stats))
            .route("/v1/admin/keys/{id}", delete(admin::revoke_key))
            .layer(GlobalConcurrencyLimitLayer::new(CONCURRENCY))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::SERVICE_UNAVAILABLE,
                REQUEST_TIMEOUT,
            ));
        // A mutation may wait up to `write::WAIT_MAX` for its deliveries.
        let mutate = Router::new()
            .route("/v1/mutations", post(write::mutate))
            .layer(GlobalConcurrencyLimitLayer::new(CONCURRENCY))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::SERVICE_UNAVAILABLE,
                write::WAIT_MAX + REQUEST_TIMEOUT,
            ));
        // Long-lived: the stream has its own per-tenant cap (`read::stream`),
        // a backup and a tenant deletion take as long as the data needs. The
        // health check does not wait behind the requests of a busy node.
        Router::new()
            .route("/v1/health", get(health::health))
            .route("/v1/stream", get(read::stream))
            .route("/v1/admin/backup", post(admin::backup_route))
            .route("/v1/admin/tenants/{id}", delete(admin::delete_tenant))
            .merge(bounded)
            .merge(mutate)
            .fallback(|| async { ApiError::not_found() })
            .layer(axum::middleware::map_response(json_errors))
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state(self)
    }

    /// Keeps the data directory locked until this process is gone, not only
    /// until the node is dropped: a delivery or a store call the engine still
    /// runs then must not meet the next node's.
    pub fn lock_until_exit(&self) {
        // Never dropped, so never unlocked: the kernel does it at the exit.
        std::mem::forget(self.lock.clone());
    }

    /// The control store (shared with the engine).
    pub fn control(&self) -> &Arc<SqliteControl> {
        &self.control
    }

    /// Tenant storage (shared with the engine).
    pub fn storage(&self) -> &SqliteStorage {
        &self.storage
    }

    /// The Google adapter (shared with the engine).
    pub fn google(&self) -> &GoogleProvider {
        &self.google
    }

    /// `500`, naming the state, for a tenant the storage refuses:
    /// `tenant_damaged` for its lost outbox, `tenant_too_new` for the `main.db`
    /// of a newer binary. Not logged here: the storage did once, when it found it.
    fn usable(&self, tenant: TenantId) -> Result<(), ApiError> {
        self.storage.check_tenant(tenant).map_err(|e| match e {
            StoreError::Corrupt(why) => {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, Code::TenantDamaged, why)
            }
            e => e.into(),
        })
    }

    /// The tenants with a store on disk that are not refused ([`App::usable`]),
    /// each looked at, so a refused one is logged by the first call.
    pub fn tenants(&self) -> Result<Vec<TenantId>, String> {
        let dir = self.data_dir.join("tenants");
        let mut all = musubi_store_sqlite::datadir::tenant_dirs(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        // Another error is left to the use of the tenant.
        all.retain(|&t| {
            let too_new = matches!(
                self.storage.probe_tenant(t),
                Err(StoreError::SchemaTooNew { .. })
            );
            !too_new && !matches!(self.storage.check_tenant(t), Err(StoreError::Corrupt(_)))
        });
        Ok(all)
    }

    /// The sync engine over this node's stores.
    pub fn engine(&self) -> &SyncEngine {
        &self.engine
    }

    /// Commit notifications for SSE.
    pub fn bus(&self) -> &CommitBus {
        &self.bus
    }

    /// The engine's view of account tokens.
    pub fn vault(&self) -> Vault {
        Vault {
            control: self.control.clone(),
            sealer: self.sealer.clone(),
        }
    }

    /// Signs a short-lived token (what `POST /v1/tokens` returns).
    pub fn issue_token(&self, c: &Claims) -> String {
        self.signer.issue(c)
    }

    /// Tenants being deleted; held while an OAuth callback adds an account.
    pub(crate) fn deleting(&self) -> std::sync::MutexGuard<'_, HashSet<TenantId>> {
        self.deleting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs blocking store work off the async workers.
    pub(crate) async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&App) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let app = self.clone();
        tokio::task::spawn_blocking(move || f(&app))
            .await
            .map_err(|e| ApiError::internal(&e))?
    }
}

/// How Google keeps the changed occurrences of a series: each an event of its
/// own.
pub fn google_exceptions() -> Exceptions {
    Exceptions {
        of: |req| {
            let list = musubi_google::exceptions(req).into_iter();
            list.map(|(key, occurrence, wanted)| Exception {
                key,
                occurrence,
                wanted,
            })
            .collect()
        },
        holds: musubi_google::holds,
    }
}

/// Codecs of a DAV instance: iCalendar for events and tasks, vCard for
/// contacts and groups.
fn dav_codecs() -> Codecs {
    Codecs {
        event: Some(DecodeFn::of::<IcalCodec>()),
        task: Some(DecodeFn::of::<IcalCodec>()),
        contact: Some(DecodeFn::of::<VCardCodec>()),
        contact_group: Some(DecodeFn::of::<VCardCodec>()),
        event_write: Some(WriteFn::of::<Event, IcalCodec>()),
        task_write: Some(WriteFn::of::<Task, IcalCodec>()),
        contact_write: Some(WriteFn::of::<Contact, VCardCodec>()),
        created_key: Some(musubi_dav::created_key),
        exceptions: None,
        // shortcut: the account's calendar-user-address-set (RFC 6638) is not
        // discovered, so no CalDAV reply is written yet; store it per account
        // when CalDAV RSVP is verified live (T14).
        own_address: None,
        excerpt: Some(musubi_ical::excerpt),
    }
}

/// `public_url` as a base to join relative paths to: `Url::join` replaces
/// the last path segment of a base without a trailing `/`.
fn base_url(mut u: Url) -> Url {
    if !u.path().ends_with('/') {
        u.set_path(&format!("{}/", u.path()));
    }
    u
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Takes `<data>/musubi.lock` exclusively; held for the life of the returned lock.
pub(crate) fn lock_data_dir(dir: &Path) -> Result<LockFile, String> {
    let path = dir.join("musubi.lock");
    LockFile::try_lock(&path).map_err(|e| match e {
        TryLockError::WouldBlock => format!(
            "{} is in use by a running node (lock {} held)",
            dir.display(),
            path.display()
        ),
        TryLockError::Error(e) => format!("{}: {e}", path.display()),
    })
}

/// In-memory notification of committed journal positions: the seam between
/// the tenant writer (engine) and SSE. One `watch` per tenant holds the latest
/// head: a slow subscriber skips to it, and a commit wakes only that tenant's
/// streams. Its receivers are the open streams, so their count is the cap.
#[derive(Default)]
pub struct CommitBus(Mutex<HashMap<TenantId, watch::Sender<Seq>>>);

impl CommitBus {
    /// Announces that `tenant`'s journal head is now `head`. Call after the
    /// commit returned.
    pub fn notify(&self, tenant: TenantId, head: Seq) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let tx = map.entry(tenant).or_insert_with(|| watch::channel(head).0);
        tx.send_if_modified(|h| (head > *h).then(|| *h = head).is_some());
    }

    /// Drops a deleted tenant's channel; its open streams end.
    pub(crate) fn remove(&self, tenant: TenantId) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tenant);
    }

    /// A receiver of `tenant`'s heads, unless it already has `max` of them.
    pub(crate) fn subscribe(&self, tenant: TenantId, max: usize) -> Option<watch::Receiver<Seq>> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let tx = map
            .entry(tenant)
            .or_insert_with(|| watch::channel(Seq(0)).0);
        (tx.receiver_count() < max).then(|| tx.subscribe())
    }
}

/// Gives every error response without a JSON body (rejected extractors,
/// unknown routes, body limit, timeout) the `{"error", "message"}` shape.
async fn json_errors(r: Response) -> Response {
    let s = r.status();
    let is_json = r
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|c| c.as_bytes().starts_with(b"application/json"));
    if !(s.is_client_error() || s.is_server_error()) || is_json {
        return r;
    }
    let (parts, body) = r.into_parts();
    let text = axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .unwrap_or_default();
    let reason = s.canonical_reason().unwrap_or("error");
    let message = match String::from_utf8_lossy(&text).trim() {
        "" => reason.to_lowercase(),
        m => m.to_owned(),
    };
    let code = Code::of_status(s).as_str();
    let mut out = (s, Json(json!({ "error": code, "message": message }))).into_response();
    for (k, v) in &parts.headers {
        if k != header::CONTENT_TYPE && k != header::CONTENT_LENGTH {
            out.headers_mut().insert(k, v.clone());
        }
    }
    out
}

/// An API error: status and `{"error": code, "message": …}`.
#[derive(Debug)]
pub(crate) struct ApiError {
    status: StatusCode,
    code: Code,
    message: String,
    /// A field of the body beyond `error` and `message` (`oldest`, `current`, `fields`).
    extra: Option<Box<(&'static str, serde_json::Value)>>,
    /// `Retry-After` in seconds.
    retry_after: Option<u64>,
    /// What the user should do, beyond the message (`musubi_dav::Profile::reauth_hint`).
    hint: Option<&'static str>,
}

impl ApiError {
    fn new(status: StatusCode, code: Code, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            extra: None,
            retry_after: None,
            hint: None,
        }
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            Code::Unauthorized,
            "missing or invalid credential",
        )
    }

    fn forbidden(why: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, Code::Forbidden, why)
    }

    fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, Code::NotFound, "not found")
    }

    /// A sign-in that finds its account being removed (`DELETE /v1/accounts/{id}`).
    fn account_removing() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            Code::AccountRemoving,
            "the account is being removed; connect it again once it is gone",
        )
    }

    /// A revocation asked for a grant that another account of the node
    /// also holds (`DELETE /v1/accounts/{id}?revoke=true`).
    fn grant_shared() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            Code::GrantShared,
            "another account of this node uses the same Google sign-in, and revoking would end its access too; remove the account without revoke",
        )
    }

    fn too_many(why: &str) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, Code::TooManyRequests, why)
    }

    fn bad_request(why: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, Code::BadRequest, why)
    }

    fn internal(e: &dyn std::fmt::Display) -> Self {
        tracing::error!(error = %e, "internal error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            Code::Internal,
            "internal error",
        )
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => Self::not_found(),
            StoreError::AlreadyExists => {
                Self::new(StatusCode::CONFLICT, Code::Conflict, "already exists")
            }
            StoreError::CursorTooOld { oldest } => Self {
                extra: Some(Box::new(("oldest", json!(oldest)))),
                ..Self::new(
                    StatusCode::GONE,
                    Code::CursorTooOld,
                    "new initial sync required: the journal no longer reaches this cursor",
                )
            },
            StoreError::Busy => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Code::Busy,
                "store busy, retry",
            ),
            // Logged by the storage, once for the tenant.
            e @ StoreError::SchemaTooNew { .. } => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::TenantTooNew,
                e.to_string(),
            ),
            e => Self::internal(&Chain(&e)),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.code.as_str(), "message": self.message });
        if let Some((k, v)) = self.extra.map(|b| *b) {
            body[k] = v;
        }
        if let Some(h) = self.hint {
            body["hint"] = json!(h);
        }
        let mut r = (self.status, Json(body)).into_response();
        if let Some(s) = self.retry_after {
            r.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        if self.status == StatusCode::UNAUTHORIZED {
            r.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        r
    }
}

/// The authenticated caller.
#[derive(Clone, Copy)]
pub(crate) enum Caller {
    /// The instance admin key.
    Admin,
    /// A tenant API key.
    Key {
        tenant: TenantId,
        scope: Scope,
        hash: ApiKeyHash,
    },
    /// A short-lived token, valid until `exp` (Unix seconds).
    Token {
        tenant: TenantId,
        scope: Scope,
        exp: i64,
    },
}

impl Caller {
    /// The caller's tenant, if its scope covers `need`.
    fn tenant(self, need: Scope) -> Result<TenantId, ApiError> {
        match self {
            Caller::Admin => Err(ApiError::forbidden("the admin key has no tenant")),
            Caller::Key { tenant, scope, .. } | Caller::Token { tenant, scope, .. } => {
                if scope == Scope::Admin || need == Scope::Read {
                    Ok(tenant)
                } else {
                    Err(ApiError::forbidden("needs admin scope"))
                }
            }
        }
    }

    fn admin(self) -> Result<(), ApiError> {
        match self {
            Caller::Admin => Ok(()),
            _ => Err(ApiError::forbidden("needs the instance admin key")),
        }
    }
}

/// A tenant's key or token is good only while the tenant is usable
/// ([`App::usable`]), whatever the route.
impl FromRequestParts<Arc<App>> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, ApiError> {
        let cred = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, cred)| cred.trim())
            .ok_or_else(ApiError::unauthorized)?;
        if cred.starts_with("mt1.") {
            let c = app
                .signer
                .verify(cred, Timestamp::now())
                .ok_or_else(ApiError::unauthorized)?;
            let tenant = c.tenant;
            app.run(move |a| a.usable(tenant)).await?;
            return Ok(Caller::Token {
                tenant: c.tenant,
                scope: c.scope,
                exp: c.exp,
            });
        }
        let hash = sha256(cred.as_bytes());
        if crypto::same(&hash, &app.admin_hash) {
            return Ok(Caller::Admin);
        }
        let key = app
            .run(move |a| {
                let k = a.control.find_api_key(&ApiKeyHash(hash))?;
                if let Some(k) = k.as_ref().filter(|k| k.revoked.is_none()) {
                    a.usable(k.tenant)?;
                }
                Ok(k)
            })
            .await?;
        match key {
            Some(k) if k.revoked.is_none() => Ok(Caller::Key {
                tenant: k.tenant,
                scope: k.scope,
                hash: k.hash,
            }),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    scope: Option<Scope>,
    ttl: Option<u64>,
}

/// `POST /v1/interest`: the user is looking at the tenant's data; speeds up
/// its adaptive polling (plan 7.3). The only caller of [`SyncEngine::touch`]:
/// SSE and reads are not interest.
async fn interest(State(app): State<Arc<App>>, caller: Caller) -> Result<StatusCode, ApiError> {
    let tenant = caller.tenant(Scope::Read)?;
    app.run(move |a| Ok(a.storage.open(tenant).map(drop)?))
        .await?;
    app.engine
        .touch(tenant)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/tokens`: a short-lived token for the presenting API key.
async fn tokens(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(req): Json<TokenRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let Caller::Key { tenant, scope, .. } = caller else {
        return Err(ApiError::forbidden(
            "tokens are issued for tenant API keys only",
        ));
    };
    let want = req.scope.unwrap_or(scope);
    if want == Scope::Admin && scope == Scope::Read {
        return Err(ApiError::forbidden(
            "a read key cannot issue an admin token",
        ));
    }
    let ttl = req.ttl.unwrap_or(TOKEN_TTL);
    if !(1..=TOKEN_TTL_MAX).contains(&ttl) {
        return Err(ApiError::bad_request(format!(
            "ttl must be 1..={TOKEN_TTL_MAX} seconds"
        )));
    }
    let iat = Timestamp::now().as_second();
    let claims = Claims {
        tenant,
        scope: want,
        iat,
        exp: iat + ttl as i64,
    };
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": app.issue_token(&claims),
            "scope": want,
            "expires": Timestamp::from_second(claims.exp).map_err(|e| ApiError::internal(&e))?,
        })),
    ))
}

/// Installs ring as the process's rustls provider: reqwest is built without
/// one (`rustls-no-provider`). Err only means a provider is installed already.
pub(crate) fn install_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_url_keeps_its_path() {
        let join = |public: &str| {
            base_url(Url::parse(public).unwrap())
                .join("v1/webhooks/google")
                .unwrap()
                .to_string()
        };
        assert_eq!(join("https://h/sync"), "https://h/sync/v1/webhooks/google");
        assert_eq!(join("https://h/sync/"), "https://h/sync/v1/webhooks/google");
        assert_eq!(join("https://h"), "https://h/v1/webhooks/google");
    }

    /// A lock file that cannot be opened names the I/O error, not a running
    /// node. A directory in its place fails the open even for root.
    #[test]
    fn a_lock_file_that_cannot_be_opened_is_not_in_use() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("musubi.lock")).unwrap();
        let e = lock_data_dir(d.path()).expect_err("refused");
        assert!(!e.contains("in use"), "{e}");
        assert!(e.contains("musubi.lock: "), "{e}");
    }
}
