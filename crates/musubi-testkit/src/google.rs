//! Hermetic in-process fake of Google Calendar API v3, Tasks API v1, People
//! API v1 and Google's OAuth token endpoint (plan, K3, 6.2 and 6.4). Deviations from Google's documentation are in
//! `crates/musubi-testkit/FIDELITY.md`.
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! use musubi_testkit::google::{Config, FakeGoogle, Seed};
//! let g = FakeGoogle::start(Config { seed: Seed { seed: 7, calendars: 2, events: 50 }, ..Config::default() }).await?;
//! // Point the adapter at these instead of www.googleapis.com / oauth2.googleapis.com:
//! let api = g.calendar_api(); // http://127.0.0.1:<port>/calendar/v3
//! let token = g.token_url();  // http://127.0.0.1:<port>/token
//! let refresh = g.refresh_token();
//! # Ok(()) }
//! ```
//!
//! Routes (paths relative to [`FakeGoogle::base_url`]):
//!
//! | Route | Google |
//! | --- | --- |
//! | `GET /calendar/v3/users/me/calendarList` | `calendarList.list` |
//! | `GET /calendar/v3/calendars/{cal}/events` | `events.list` |
//! | `GET /calendar/v3/calendars/{cal}/events/{id}` | `events.get` |
//! | `POST /calendar/v3/calendars/{cal}/events/watch` | `events.watch` |
//! | `POST /calendar/v3/channels/stop` | `channels.stop` |
//! | `GET /tasks/v1/users/@me/lists` | `tasklists.list` |
//! | `GET /tasks/v1/lists/{list}/tasks` | `tasks.list` |
//! | `GET /tasks/v1/lists/{list}/tasks/{task}` | `tasks.get` |
//! | `GET /people/v1/people/me/connections` | `people.connections.list` |
//! | `GET /people/v1/people/{id}` | `people.get` |
//! | `GET /o/oauth2/v2/auth` | `https://accounts.google.com/o/oauth2/v2/auth` (consent granted at once) |
//! | `POST /token` | `https://oauth2.googleapis.com/token` (`refresh_token` and `authorization_code` grants) |
//!
//! Every API route needs `Authorization: Bearer <token>` with a token issued by
//! `/token` or [`FakeGoogle::access_token`], and the permission of the route
//! when the token came from a consent. Must run inside a tokio runtime.

#![allow(
    clippy::result_large_err,
    reason = "handlers short-circuit with the HTTP error response itself; size is irrelevant in a test fake"
)]

mod answer;
mod calendar;
mod faults;
mod instance;
mod oauth;
mod people;
mod push;
mod scopes;
mod seed;
mod state;
mod tasks;
mod write;

pub use self::faults::{Endpoint, Fault, Quirk};
pub use people::MAX_CONNECTIONS_PAGE;
pub use tasks::{MAX_TASK_LISTS_PAGE, MAX_TASKS_PAGE};

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::Uri;
use axum::routing::{get, post};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use self::answer::fallback;
use self::calendar::{calendar_list, events_get, events_list};
use self::oauth::{authorize, token};
use self::push::{deliver, stop, watch};
use self::scopes::Grant;
use self::seed::seed;
use self::state::hold_answer;

/// Google's hard cap on `maxResults` for `events.list`.
pub const MAX_EVENTS_PAGE: u32 = 2500;
/// Google's default `maxResults` for `events.list`.
pub const DEFAULT_EVENTS_PAGE: u32 = 250;
/// Default `params.ttl` of `events.watch` (604 800 s, 7 days).
pub const DEFAULT_WATCH_TTL: Duration = Duration::from_secs(604_800);

/// Server configuration. All fields have working defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Initial data, generated deterministically.
    pub seed: Seed,
    /// Base of the logical clock: seeded events lie around it and `created` /
    /// `updated` are `epoch + version` milliseconds, so bodies are reproducible.
    pub epoch: Timestamp,
    /// Delay before every response (benchmarks B1/B2 use 150 ms).
    pub latency: Duration,
    /// Spread of the delay: each response waits `latency ± jitter`, drawn
    /// uniformly and deterministically.
    pub jitter: Duration,
    /// Server-side page cap below `maxResults` (Google may return fewer).
    pub max_page_size: u32,
    /// The first response of every `events.list` pass is an empty page with
    /// `nextPageToken` (Google does this; a client must not stop there).
    pub empty_first_page: bool,
    /// After every this many pages with items, one empty page with
    /// `nextPageToken` (0 = never). With a small `max_page_size` this puts
    /// empty pages in the middle of a read, as Google does.
    pub empty_page_every: u32,
    /// The account's valid refresh token.
    pub refresh_token: String,
    /// `/token` returns a new refresh token and revokes the old one.
    pub rotate_refresh_tokens: bool,
    /// Google account id (`sub` of the `id_token`) the authorization-code grant reports.
    pub subject: String,
    /// Channel lifetime when the watch request sets neither `expiration` nor `params.ttl`.
    pub default_watch_ttl: Duration,
    /// Longest channel lifetime the server grants (Google's maximum is undocumented, T8).
    pub max_watch_ttl: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            seed: Seed::default(),
            epoch: "2026-11-11T00:00:00Z".parse().expect("valid constant"),
            latency: Duration::ZERO,
            jitter: Duration::ZERO,
            max_page_size: MAX_EVENTS_PAGE,
            empty_first_page: false,
            empty_page_every: 0,
            refresh_token: "1//fake-refresh-token".into(),
            rotate_refresh_tokens: false,
            subject: "100000000000000000001".into(),
            default_watch_ttl: DEFAULT_WATCH_TTL,
            max_watch_ttl: DEFAULT_WATCH_TTL,
        }
    }
}

/// Deterministic initial data: the same seed gives byte-identical state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Seed {
    /// PRNG seed.
    pub seed: u64,
    /// Secondary calendars besides the primary one.
    pub calendars: u32,
    /// Top-level events per calendar. Every tenth is a weekly series with one
    /// moved and one cancelled instance (two extra exception events).
    pub events: u32,
}

/// `latency ± jitter` for the `n`-th draw: uniform over the range and the
/// same for the same `n` (a splitmix64 step), so a run is reproducible.
pub(crate) fn jittered(latency: Duration, jitter: Duration, n: u64) -> Duration {
    if jitter.is_zero() {
        return latency;
    }
    let mut z = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let span = jitter.as_micros() as u64 * 2 + 1;
    (latency + Duration::from_micros(z % span)).saturating_sub(jitter)
}

/// A change to the fake's data; also the JSON form of scripted scenarios.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    /// Insert or replace an event; see [`FakeGoogle::put_event`].
    Put {
        /// Calendar id.
        calendar: String,
        /// Event fields as Google would accept them.
        event: Value,
    },
    /// Delete an event; see [`FakeGoogle::delete_event`].
    Delete {
        /// Calendar id.
        calendar: String,
        /// Event id.
        id: String,
    },
    /// Invalidate every sync token of a calendar issued so far (next use gets `410`).
    ExpireSyncTokens {
        /// Calendar id.
        calendar: String,
    },
    /// Add a calendar list entry (`id` required, other fields defaulted).
    AddCalendar {
        /// The entry.
        entry: Value,
    },
    /// Remove a calendar with its events and channels.
    RemoveCalendar {
        /// Calendar id.
        id: String,
    },
}

/// One step of a script: apply `change` `at_ms` after the script starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// Offset from the start of the script in milliseconds.
    pub at_ms: u64,
    /// What happens.
    #[serde(flatten)]
    pub change: Change,
}

/// One webhook delivery attempt, in order of sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// `X-Goog-Channel-ID`.
    pub channel: String,
    /// `X-Goog-Resource-State`: `sync` or `exists`.
    pub state: String,
    /// `X-Goog-Message-Number`.
    pub number: u64,
    /// Callback status, or the transport error.
    pub result: Result<u16, String>,
}

/// The running fake server. Dropping it stops accepting connections and
/// sending notifications; connections a client already holds open
/// (keep-alive) are still answered until the client closes them.
pub struct FakeGoogle {
    inner: Arc<Inner>,
    addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for FakeGoogle {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        self.inner.served.check_on_drop();
    }
}

struct Inner {
    config: Config,
    state: Mutex<State>,
    notices: mpsc::UnboundedSender<Notice>,
    gate: Gate,
    served: crate::served::Log,
}

/// Requests waiting in [`Inner::enter`] (latency or a hold), for
/// concurrency checks.
struct Gate {
    in_flight: watch::Sender<usize>,
    max_in_flight: std::sync::atomic::AtomicUsize,
    held: watch::Sender<bool>,
    /// Requests waiting for [`FakeGoogle::release`] or
    /// [`FakeGoogle::release_next`].
    waiting: watch::Sender<usize>,
    /// Held requests end unanswered on release ([`FakeGoogle::drop_held`]).
    dropping: std::sync::atomic::AtomicBool,
    /// Answers wait after their handler ran ([`FakeGoogle::hold_answers`]).
    answers: watch::Sender<bool>,
    /// Handled writes whose answer waits for [`FakeGoogle::release_answers`].
    answering: watch::Sender<usize>,
}

/// Counts one request in flight until dropped (a cancelled handler included).
struct InFlight<'a>(&'a Gate);

impl<'a> InFlight<'a> {
    fn enter(gate: &'a Gate) -> Self {
        gate.in_flight.send_modify(|n| {
            *n += 1;
            gate.max_in_flight
                .fetch_max(*n, std::sync::atomic::Ordering::SeqCst);
        });
        InFlight(gate)
    }
}

/// Counts one write in `waiting` or `answering` until dropped.
struct Waiting<'a>(&'a watch::Sender<usize>);

impl<'a> Waiting<'a> {
    fn enter(count: &'a watch::Sender<usize>) -> Self {
        count.send_modify(|n| *n += 1);
        Waiting(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.send_modify(|n| *n -= 1);
    }
}

#[derive(Default)]
struct State {
    version: u64,
    primary: String,
    calendars: BTreeMap<String, Calendar>,
    channels: BTreeMap<String, Channel>,
    refresh_tokens: BTreeMap<String, Grant>,
    access_tokens: BTreeMap<String, Grant>,
    /// Unredeemed authorization codes.
    codes: BTreeMap<String, AuthCode>,
    issued: u64,
    faults: Vec<(Endpoint, Fault, u32)>,
    /// Calls still to be held ([`FakeGoogle::hold_next`]); dropping the
    /// sender lets the held ones go on.
    hold_next: Option<(Endpoint, u32, watch::Sender<()>)>,
    /// Writes whose answer is dropped or garbled after the commit.
    lost: Vec<(Endpoint, write::Spoil, u32)>,
    /// Changes a write finds applied just before its precondition check.
    stale: Vec<(Endpoint, Value, u32)>,
    /// Inserts with a client id that find the id taken.
    occupied: u32,
    latency: Duration,
    jitter: Duration,
    /// `latency ± jitter` per endpoint, before `latency`: the first that
    /// covers a request ([`FakeGoogle::set_endpoint_latency`]).
    latencies: Vec<(Endpoint, Duration, Duration)>,
    /// Delays drawn so far, the input of [`jittered`].
    draws: u64,
    requests: Vec<String>,
    deliveries: Vec<Delivery>,
    task_lists: BTreeMap<String, tasks::TaskList>,
    people: people::People,
}

struct AuthCode {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scopes: BTreeSet<String>,
    /// `include_granted_scopes=true`: earlier consents count too.
    incremental: bool,
}

struct Calendar {
    entry: Value,
    events: BTreeMap<String, Ev>,
    /// Sync tokens below this version are expired.
    min_sync: u64,
    quirks: Vec<Quirk>,
    /// Version of the last change (calendar etag, `updated`).
    changed: u64,
    resource_id: String,
}

struct Ev {
    body: Value,
    version: u64,
    /// `[start, end)`; `None` end is unbounded (series). Kept after deletion.
    span: Option<(Timestamp, Option<Timestamp>)>,
}

struct Channel {
    calendar: String,
    address: Uri,
    token: Option<String>,
    resource_id: String,
    expiration: Timestamp,
    number: u64,
}

struct Notice {
    channel: String,
    address: Uri,
    headers: Vec<(&'static str, String)>,
    state: &'static str,
    number: u64,
}

impl FakeGoogle {
    /// Binds `127.0.0.1:0`, seeds the data and starts serving.
    pub async fn start(config: Config) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = State {
            latency: config.latency,
            jitter: config.jitter,
            refresh_tokens: BTreeMap::from([(config.refresh_token.clone(), Grant::All)]),
            ..State::default()
        };
        seed(&mut state, &config);
        let inner = Arc::new(Inner {
            config,
            state: Mutex::new(state),
            notices: tx,
            gate: Gate {
                in_flight: watch::Sender::new(0),
                max_in_flight: 0.into(),
                held: watch::Sender::new(false),
                waiting: watch::Sender::new(0),
                dropping: false.into(),
                answers: watch::Sender::new(false),
                answering: watch::Sender::new(0),
            },
            served: crate::served::Log::default(),
        });
        let app = Router::new()
            .route("/calendar/v3/users/me/calendarList", get(calendar_list))
            .route(
                "/calendar/v3/calendars/{cal}/events",
                get(events_list).post(write::events_insert),
            )
            .route(
                "/calendar/v3/calendars/{cal}/events/{id}",
                get(events_get)
                    .patch(write::events_patch)
                    .delete(write::events_delete),
            )
            .route("/calendar/v3/calendars/{cal}/events/watch", post(watch))
            .route("/calendar/v3/channels/stop", post(stop))
            .route("/tasks/v1/users/@me/lists", get(tasks::task_lists))
            .route(
                "/tasks/v1/lists/{list}/tasks",
                get(tasks::tasks_list).post(write::tasks_insert),
            )
            .route(
                "/tasks/v1/lists/{list}/tasks/{task}",
                get(tasks::tasks_get)
                    .patch(write::tasks_patch)
                    .delete(write::tasks_delete),
            )
            .route("/people/v1/people/me/connections", get(people::connections))
            .route(
                "/people/v1/people:createContact",
                post(write::create_contact),
            )
            .route(
                "/people/v1/people/{id}",
                get(people::person)
                    .patch(write::person_write)
                    .delete(write::person_write),
            )
            .route("/o/oauth2/v2/auth", get(authorize))
            .route("/token", post(token))
            .fallback(fallback)
            .method_not_allowed_fallback(fallback)
            .layer(axum::middleware::from_fn_with_state(
                inner.clone(),
                hold_answer,
            ))
            .layer(axum::middleware::from_fn_with_state(
                inner.served.clone(),
                crate::served::record,
            ))
            .with_state(inner.clone());
        let server = tokio::spawn(crate::served::serve(listener, app, inner.served.clone()));
        let notifier = {
            let inner = inner.clone();
            tokio::spawn(async move {
                let log = inner.served.clone();
                crate::served::guard(&log, "the notifier", deliver(inner, rx)).await;
            })
        };
        Ok(Self {
            inner,
            addr,
            tasks: vec![server, notifier],
        })
    }

    /// `http://127.0.0.1:<port>`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Replacement for `https://www.googleapis.com/calendar/v3`.
    pub fn calendar_api(&self) -> String {
        format!("{}/calendar/v3", self.base_url())
    }

    /// Replacement for `https://oauth2.googleapis.com/token`.
    pub fn token_url(&self) -> String {
        format!("{}/token", self.base_url())
    }

    /// Replacement for `https://accounts.google.com/o/oauth2/v2/auth`.
    pub fn auth_url(&self) -> String {
        format!("{}/o/oauth2/v2/auth", self.base_url())
    }

    /// The currently valid refresh token (changes when rotation is on).
    pub fn refresh_token(&self) -> String {
        let s = self.inner.lock();
        s.refresh_tokens.keys().next().cloned().unwrap_or_default()
    }

    /// Issues a valid access token without going through `/token`; it covers
    /// every route.
    pub fn access_token(&self) -> String {
        self.inner.lock().issue_access(Grant::All)
    }

    /// Id of the primary calendar (also reachable as `primary`).
    pub fn primary(&self) -> String {
        self.inner.lock().primary.clone()
    }

    /// Calendar ids in list order (primary first).
    pub fn calendars(&self) -> Vec<String> {
        let s = self.inner.lock();
        let mut ids: Vec<_> = s.calendars.keys().cloned().collect();
        ids.sort_by_key(|id| *id != s.primary);
        ids
    }

    /// Inserts or replaces an event and notifies the calendar's channels.
    ///
    /// The server sets `kind`, `etag`, `created`, `updated`, `iCalUID` and the
    /// usual defaults; `id` is generated when missing. A body with
    /// `"status": "cancelled"` is stored as Google's minimal tombstone (a
    /// cancelled instance needs `recurringEventId` and `originalStartTime`).
    /// Returns the event id.
    ///
    /// # Panics
    /// If the calendar does not exist or `event` is not an object.
    pub fn put_event(&self, calendar: &str, event: Value) -> String {
        self.inner.put_event(calendar, event)
    }

    /// Deletes an event (it stays as a `cancelled` tombstone for deltas and
    /// `showDeleted`) and notifies. Deleting a deleted event does nothing.
    ///
    /// # Panics
    /// If the calendar or the event does not exist.
    pub fn delete_event(&self, calendar: &str, id: &str) {
        self.inner.delete_event(calendar, id);
    }

    /// Applies one change.
    pub fn apply(&self, change: &Change) {
        self.inner.apply(change);
    }

    /// Runs a script in the background; the handle finishes after the last step
    /// (and returns `Err` if a step panicked).
    pub fn run_script(&self, steps: Vec<Step>) -> JoinHandle<()> {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            for step in steps {
                tokio::time::sleep_until(start + Duration::from_millis(step.at_ms)).await;
                inner.apply(&step.change);
            }
        })
    }

    /// Makes the next `times` requests to `endpoint` fail with `fault`.
    /// Faults are checked in the order they were added.
    pub fn fail(&self, endpoint: Endpoint, fault: Fault, times: u32) {
        self.inner.lock().faults.push((endpoint, fault, times));
    }

    /// Drops every fault [`FakeGoogle::fail`] added: a withdrawn scope is granted again.
    pub fn clear_faults(&self) {
        self.inner.lock().faults.clear();
    }

    /// Makes `calendar` behave as `quirk` from now on. Unknown calendars are ignored.
    pub fn quirk(&self, calendar: &str, quirk: Quirk) {
        let mut s = self.inner.lock();
        let id = s.resolve(calendar);
        if let Some(c) = s.calendars.get_mut(&id) {
            c.quirks.push(quirk);
        }
    }

    /// Makes `calendar` behave normally again.
    pub fn clear_quirks(&self, calendar: &str) {
        let mut s = self.inner.lock();
        let id = s.resolve(calendar);
        if let Some(c) = s.calendars.get_mut(&id) {
            c.quirks.clear();
        }
    }

    /// Changes the per-response delay.
    pub fn set_latency(&self, latency: Duration) {
        self.inner.lock().latency = latency;
    }

    /// Changes the spread of the delay: each response waits
    /// `latency ± jitter` from now on (`google::jittered`).
    pub fn set_jitter(&self, jitter: Duration) {
        self.inner.lock().jitter = jitter;
    }

    /// Makes requests to `endpoint` wait `latency ± jitter` instead of the
    /// general delay; the first matching call wins.
    pub fn set_endpoint_latency(&self, endpoint: Endpoint, latency: Duration, jitter: Duration) {
        self.inner
            .lock()
            .latencies
            .push((endpoint, latency, jitter));
    }

    /// Makes every write ([`Endpoint::AnyWrite`]) wait before it is
    /// answered, counted in flight, until [`FakeGoogle::release`]; reads go
    /// on, as the fake DAV's gate does.
    pub fn hold(&self) {
        self.inner.gate.held.send_replace(true);
    }

    /// Lets held requests go on.
    pub fn release(&self) {
        self.inner.gate.held.send_replace(false);
    }

    /// Makes the next `n` requests to `endpoint` wait before they are
    /// answered, until [`FakeGoogle::release_next`]; other requests go on.
    pub fn hold_next(&self, endpoint: Endpoint, n: u32) {
        self.inner.lock().hold_next = Some((endpoint, n, watch::Sender::new(())));
    }

    /// Lets the requests held by [`FakeGoogle::hold_next`] go on and holds no
    /// more of them.
    pub fn release_next(&self) {
        self.inner.lock().hold_next = None;
    }

    /// Ends the held requests without doing them, as if they never arrived
    /// (they answer `503` to a client that is gone, in a power-loss test),
    /// and stops holding. Returns once none is in flight.
    pub async fn drop_held(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.inner.gate.dropping.store(true, SeqCst);
        self.release();
        self.reached_zero().await;
        self.inner.gate.dropping.store(false, SeqCst);
    }

    async fn reached_zero(&self) {
        let mut rx = self.inner.gate.in_flight.subscribe();
        rx.wait_for(|c| *c == 0).await.expect("gate alive");
    }

    /// Makes every answer wait after its request was done (a write is in
    /// the fake, its answer not yet sent), until [`FakeGoogle::release_answers`].
    pub fn hold_answers(&self) {
        self.inner.gate.answers.send_replace(true);
    }

    /// Sends the held answers.
    pub fn release_answers(&self) {
        self.inner.gate.answers.send_replace(false);
    }

    /// Waits until `n` writes are done in the fake and their answers held by
    /// [`FakeGoogle::hold_answers`].
    pub async fn answering(&self, n: usize) {
        let mut rx = self.inner.gate.answering.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
    }

    /// Waits until `n` requests are in flight (in the latency or held).
    pub async fn reached(&self, n: usize) {
        let mut rx = self.inner.gate.in_flight.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
    }

    /// Waits until `n` requests are held by [`FakeGoogle::hold`] or
    /// [`FakeGoogle::hold_next`]; others never count, unlike in
    /// [`FakeGoogle::reached`].
    pub async fn holding(&self, n: usize) {
        let mut rx = self.inner.gate.waiting.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
    }

    /// The most requests in flight at once so far.
    pub fn max_in_flight(&self) -> usize {
        self.inner
            .gate
            .max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Revokes a refresh token: `/token` answers `invalid_grant`.
    pub fn revoke_refresh_token(&self, token: &str) {
        self.inner.lock().refresh_tokens.remove(token);
    }

    /// Makes `token` a valid refresh token, the one the next sign-in hands
    /// out when no other is valid (the user consents again after a revoke).
    /// It covers every route until that sign-in.
    pub fn grant_refresh_token(&self, token: &str) {
        self.inner
            .lock()
            .refresh_tokens
            .insert(token.to_owned(), Grant::All);
    }

    /// Moves the logical clock forward: later writes get an `updated` that
    /// much later (the clock is `Config::epoch` plus one millisecond per write).
    pub fn advance(&self, by: Duration) {
        let mut s = self.inner.lock();
        s.version = s
            .version
            .saturating_add(u64::try_from(by.as_millis()).unwrap_or(u64::MAX));
    }

    /// Invalidates every issued access token: API calls answer `401`.
    pub fn expire_access_tokens(&self) {
        self.inner.lock().access_tokens.clear();
    }

    /// Every event of a calendar by id, tombstones included, exactly as served.
    /// This is the truth crash tests compare against.
    ///
    /// # Panics
    /// If the calendar does not exist.
    pub fn snapshot(&self, calendar: &str) -> BTreeMap<String, Value> {
        let s = self.inner.lock();
        let cal = s.calendar(calendar).expect("unknown calendar");
        cal.events
            .iter()
            .map(|(id, e)| (id.clone(), e.body.clone()))
            .collect()
    }

    /// Requests received so far, as `METHOD /path?query`.
    pub fn requests(&self) -> Vec<String> {
        self.inner.lock().requests.clone()
    }

    /// Waits until no request is in the fake, then takes the requests
    /// answered since the last call, with the time each spent in the fake.
    pub async fn served(&self) -> Vec<crate::served::Served> {
        self.inner.served.take().await
    }

    /// Webhook deliveries attempted so far, in sending order.
    pub fn deliveries(&self) -> Vec<Delivery> {
        self.inner.lock().deliveries.clone()
    }

    /// Ids of the live (neither stopped nor expired) channels.
    pub fn channels(&self) -> Vec<String> {
        let mut s = self.inner.lock();
        s.prune_channels();
        s.channels.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_in_range_and_spreads() {
        let (l, j) = (Duration::from_millis(150), Duration::from_millis(50));
        let d: Vec<Duration> = (1..=2000).map(|n| jittered(l, j, n)).collect();
        assert!(d.iter().all(|&d| d >= l - j && d <= l + j));
        assert!(d.iter().any(|&d| d < Duration::from_millis(110)));
        assert!(d.iter().any(|&d| d > Duration::from_millis(190)));
        assert_eq!(jittered(l, j, 7), jittered(l, j, 7));
        assert_eq!(jittered(l, Duration::ZERO, 7), l);
    }
}
