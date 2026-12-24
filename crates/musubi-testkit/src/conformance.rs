//! Conformance scenarios and the provider side they run against (plan,
//! chapter 8.1).
//!
//! A [`Scenario`] is a language-neutral JSON file in
//! `crates/musubi-testkit/conformance/`. The runner
//! (`tests/conformance.rs`) starts `musubi-syncd` as a process, plays the
//! [`Step`]s against one [`Target`] (a provider: the fake Google, the fake
//! DAV server, Radicale) and checks each [`Expect`] over the node's HTTP API.
//!
//! # File format
//!
//! Every object rejects unknown fields: a scenario written for a newer
//! runner fails to load instead of passing with a step ignored.
//!
//! ```json
//! {
//!   "name": "initial_read",
//!   "description": "Initial read: the window first, then everything.",
//!   "kinds": ["event"],
//!   "steps": [
//!     { "op": "put", "ref": "near", "object": { "kind": "event", "title": "near", "day": 1 } },
//!     { "op": "put", "ref": "far", "object": { "kind": "event", "title": "far", "day": 200 } },
//!     { "op": "connect" },
//!     { "op": "expect", "converged": true, "window_first": ["near"] }
//!   ]
//! }
//! ```
//!
//! - `kinds`: the entity kinds the scenario covers. A target runs the
//!   scenario over the kinds it serves ([`Target::kinds`]): `put`s of other
//!   kinds, and every later use of their refs, are dropped before the run. A
//!   target that serves none of them skips the scenario with that reason.
//! - `only`: optional list of [`Target::name`]s the scenario applies to (the
//!   "—" cells of the plan's table); other targets do not run it and do not
//!   report it as skipped.
//! - `ref`: a scenario-local name of a provider object. The first `put` of a
//!   ref creates the object; a later `put` of the same ref replaces it;
//!   `delete` removes it. The runner keeps the expected live set from these.
//! - Times are relative to the run: `day` is a whole-day offset from today
//!   (UTC), so `day: 1` lies inside the engine's default window (30 days
//!   back, 90 forward) and `day: 200` outside it.
//!
//! # Skips
//!
//! A step the target cannot do returns [`Skip`] with a reason; the runner
//! stops that scenario, reports it as skipped with the reason and prints the
//! list of skipped scenarios at the end. There is no silent skip.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::harness::Api;

mod meeting;

pub use meeting::{At, Attendee, ME, Meeting, Reply};

/// One scenario file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// Short identifier; by convention the file name without `.json`.
    pub name: String,
    /// What the scenario proves, one or two sentences.
    pub description: String,
    /// Entity kinds the scenario needs.
    pub kinds: Vec<Kind>,
    /// Targets the scenario applies to ([`Target::name`]); all when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    /// Targets that skip the scenario, each with the reason (the "—" cells
    /// of the plan's write table, chapter 8): reported as skipped, not run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skip: BTreeMap<String, String>,
    /// The steps, in order.
    pub steps: Vec<Step>,
}

impl Scenario {
    /// Parses a scenario file.
    pub fn parse(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
}

/// An entity kind as the scenarios name it (the API's `kind`, with
/// `contact_group` shortened).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Calendar event (API `event`).
    Event,
    /// Task (API `task`).
    Task,
    /// Individual contact (API `contact`).
    Contact,
    /// Contact group (API `contact_group`).
    Group,
}

impl Kind {
    /// The API's `kind` string.
    pub fn api(self) -> &'static str {
        match self {
            Kind::Event => "event",
            Kind::Task => "task",
            Kind::Contact => "contact",
            Kind::Group => "contact_group",
        }
    }
}

/// A logical provider object. Each target renders it in its own format
/// (Google event JSON, iCalendar, vCard).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Object {
    /// A calendar event.
    Event {
        /// Title (`SUMMARY`, Google `summary`); also the identity the runner
        /// compares against the API's canonical `title`.
        title: String,
        /// Start day, offset from today (UTC).
        day: i64,
        /// Start hour, UTC (timed events).
        #[serde(default = "ten")]
        hour: u8,
        /// Duration in minutes (timed events).
        #[serde(default = "sixty")]
        minutes: u32,
        /// An all-day event on `day` (hour and minutes are ignored).
        #[serde(default)]
        all_day: bool,
        /// A value of a property the codecs do not know (an `X-` property in
        /// iCalendar, an extra member at Google). The raw layer must keep it
        /// byte for byte.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unknown: Option<String>,
        /// The organizer's address (`ORGANIZER`, Google `organizer`); `{me}`
        /// is the account's own ([`Target::me`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        organizer: Option<String>,
        /// The attendees (`ATTENDEE`, Google `attendees`), in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attendees: Vec<Attendee>,
    },
    /// A task (`VTODO`).
    Task {
        /// Title (`SUMMARY`), compared against the canonical `title`.
        title: String,
        /// Due day, offset from today (UTC); none = no due date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_day: Option<i64>,
        /// Completed.
        #[serde(default)]
        done: bool,
        /// See [`Object::Event`]'s `unknown`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unknown: Option<String>,
    },
    /// An individual contact.
    Contact {
        /// Full name (`FN`), compared against the canonical `name.full`.
        name: String,
        /// One e-mail address.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        /// See [`Object::Event`]'s `unknown`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unknown: Option<String>,
    },
    /// A contact group. The target picks the group format it supports (vCard
    /// 4 `KIND:group`, or Apple's `X-ADDRESSBOOKSERVER-KIND:group` where
    /// only vCard 3 exists).
    Group {
        /// Group name (`FN`), compared against the canonical `name`.
        name: String,
        /// Refs of member contacts put earlier in the scenario.
        #[serde(default)]
        members: Vec<String>,
        /// Apple's form (vCard 3, `X-ADDRESSBOOKSERVER-KIND:group` and
        /// `X-ADDRESSBOOKSERVER-MEMBER`) even where vCard 4 exists.
        #[serde(default)]
        apple: bool,
    },
}

fn ten() -> u8 {
    10
}

fn sixty() -> u32 {
    60
}

impl Object {
    /// The object's kind.
    pub fn kind(&self) -> Kind {
        match self {
            Object::Event { .. } => Kind::Event,
            Object::Task { .. } => Kind::Task,
            Object::Contact { .. } => Kind::Contact,
            Object::Group { .. } => Kind::Group,
        }
    }

    /// The text the runner matches against the canonical form: an event's or
    /// task's title, a contact's full name, a group's name.
    pub fn label(&self) -> &str {
        match self {
            Object::Event { title, .. } | Object::Task { title, .. } => title,
            Object::Contact { name, .. } | Object::Group { name, .. } => name,
        }
    }

    /// See [`Object::label`].
    pub fn label_mut(&mut self) -> &mut String {
        match self {
            Object::Event { title, .. } | Object::Task { title, .. } => title,
            Object::Contact { name, .. } | Object::Group { name, .. } => name,
        }
    }
}

/// One step of a scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Create or replace an object at the provider ([`Target::put`]).
    Put {
        /// Scenario-local name of the object.
        #[serde(rename = "ref")]
        reference: String,
        /// Collection (by the name given to `add_collection`); the target's
        /// default collection for the object's kind when absent. Ignored when
        /// replacing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        collection: Option<String>,
        /// The object's new content.
        object: Object,
        /// Put this many objects instead: refs `<ref>.1`, `<ref>.2`, … with
        /// labels `<label> 1`, `<label> 2`, … (pagination, crash tests).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        copies: Option<u32>,
    },
    /// Delete an object at the provider ([`Target::delete`]).
    Delete {
        /// Scenario-local name of the object.
        #[serde(rename = "ref")]
        reference: String,
    },
    /// Connect the account to the node ([`Target::connect`]); once per
    /// scenario, usually after the provider holds the initial data.
    Connect,
    /// Fix the account after `401` (a changed password, revoked tokens) and
    /// let the node resume ([`Target::reconnect`]).
    Reconnect,
    /// Invalidate the provider's sync cursors ([`Target::expire_cursor`]).
    ExpireCursor {
        /// Collection by name; all collections when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        collection: Option<String>,
    },
    /// Make the provider misbehave ([`Target::inject`]).
    Inject {
        /// The fault.
        fault: Fault,
        /// How many requests get it.
        #[serde(default = "one")]
        times: u32,
    },
    /// Add a collection the next discovery finds ([`Target::add_collection`]).
    AddCollection {
        /// Scenario-local name.
        name: String,
        /// Kinds it holds.
        kinds: Vec<Kind>,
    },
    /// Remove a collection with its objects ([`Target::remove_collection`]).
    RemoveCollection {
        /// Scenario-local name.
        name: String,
    },
    /// SIGKILL `musubi-syncd` and start it again over the same data.
    Kill,
    /// Sleep.
    Wait {
        /// Milliseconds.
        ms: u64,
    },
    /// A mutation through the node's write API (`POST /v1/mutations`).
    Write(Write),
    /// The provider holds every write until [`Step::Release`]
    /// ([`Target::hold`]).
    Hold,
    /// Lets held writes go on ([`Target::release`]).
    Release,
    /// Wait until every given condition holds (or fail at the timeout).
    Expect(Expect),
}

fn one() -> u32 {
    1
}

/// See [`Step::Write`]. The runner keeps the ref's entity id and base
/// revision; `create` and a patch with `title` (or `name.full`) set the
/// ref's label. A ref `put` at the provider is found by its label. In the
/// patch's keys and string values `{me}` is the account's own address
/// ([`Target::me`]) and `{day:N}` the date `N` days from today (UTC,
/// `YYYY-MM-DD`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    /// What the mutation does.
    pub action: Action,
    /// Scenario-local name of the entity; a `create` binds it.
    #[serde(rename = "ref")]
    pub reference: String,
    /// `create`: the content, rendered to the canonical form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<Object>,
    /// `create`: canonical fields added to the rendered object (a
    /// recurrence rule). `update`: the patch (keys are JSON pointers
    /// without the leading `/`, `null` removes).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub patch: Map<String, Value>,
    /// `update`: the patch is for one occurrence of the series, the one on
    /// this day (offset from today) at the series' hour: it is sent as the
    /// whole `recurrenceOverrides` member with that key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<i64>,
    /// `Idempotency-Key`; a fresh one when absent. A key used before must
    /// give the same mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The HTTP status the API must answer; any `2xx` when absent. A
    /// refused write leaves the ref as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// The `error` code a refusal must carry (`not_own_attendee`, …); needs
    /// `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `update` with a `title`: post it this many times, the title
    /// suffixed with ` 1`, ` 2`, … (coalescing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
}

/// The kind of a [`Write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// A new entity in the default collection of its kind.
    Create,
    /// A patch of the ref's entity at its current revision.
    Update,
    /// Deletion of the ref's entity at its current revision.
    Delete,
}

/// Conditions over the node's API. Each given field must hold; the runner
/// polls until all hold at once or `timeout_ms` passes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// The node shows exactly the live objects the steps left at the
    /// provider (by kind and [`Object::label`], from `/v1/changes` and
    /// `/v1/entities/{id}`), and every collection is fully read
    /// (`coverage.type == "full"`) without an error. Not met before the
    /// first collection is discovered.
    #[serde(default)]
    pub converged: bool,
    /// These refs entered the journal before every other ref (the window
    /// is read before the rest).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub window_first: Vec<String>,
    /// The account's state (`GET /v1/accounts/{id}`), e.g. `active` or
    /// `reauth_required`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_state: Option<String>,
    /// No entity entry in the journal since the previous `expect` step (or
    /// since `connect`), checked after two more complete syncs of every
    /// collection, as the node reports them (`synced_at`). So it holds for the
    /// polls of an unchanged account, on a foreign server too; it says nothing
    /// about what a later poll or a timer longer than that does. Collection
    /// entries (sync state) do not count.
    #[serde(default)]
    pub unchanged: bool,
    /// Requests ([`Target::requests`] labels, e.g. `REPORT calendar-multiget`)
    /// the provider must not have received since the previous `expect`
    /// step (or since `connect`), checked when `unchanged` is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_requests: Vec<String>,
    /// The raw provider bytes of a ref's item (`/v1/items/{id}?include=raw`)
    /// contain a text, typically an object's `unknown` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_contains: Option<RawContains>,
    /// The account's `missing` kinds (`GET /v1/accounts/{id}`) are exactly
    /// these. `converged` then accepts the `missing_scope` error on the
    /// collections of these kinds, which the node keeps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<Kind>,
    /// The expected labels of these refs from now on (what a merge, a
    /// rollback or a winning provider change leaves), for `converged` and
    /// `remote`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// The last mutation of each ref (`GET /v1/mutations/{id}`) is in this
    /// state, with this reason when given.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mutations: BTreeMap<String, Outcome>,
    /// What the provider holds, read without the node ([`Target::find`],
    /// [`Target::remote`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote: Vec<Remote>,
    /// The number of open conflicts of each ref's entity (`GET
    /// /v1/conflicts?entity=`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conflicts: BTreeMap<String, usize>,
    /// At most this many requests with each label ([`Target::requests`];
    /// `WRITE` counts every write) since the previous `expect` step.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub max_requests: BTreeMap<String, usize>,
    /// At least this many writes reached the provider since [`Step::Hold`]
    /// (`WRITE` requests, all of them waiting there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<usize>,
    /// Give up after this many milliseconds (default 20000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// See [`Expect::mutations`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    /// `synced`, `failed`, `uncertain`, `conflict`, …
    pub state: String,
    /// The reason of the delivery in that state (`rejected`,
    /// `remote_id_collision`, `ambiguous`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The delivery names this many candidates, and they are exactly the
    /// provider's live objects with the ref's label ([`Target::find`]),
    /// compared by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<usize>,
}

/// See [`Expect::remote`]: the provider's live objects of the ref's kind
/// with the ref's label.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    /// The object.
    #[serde(rename = "ref")]
    pub reference: String,
    /// How many there are (default 1; 0 after a deletion).
    #[serde(default = "one_usize")]
    pub count: usize,
    /// Texts every one of them contains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contains: Vec<String>,
    /// Texts none of them contains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lacks: Vec<String>,
    /// Check the exception of the ref's occurrence on this day (an event
    /// ref, `Write::occurrence`) instead of the object itself: it must be
    /// there ([`Target::occurrence`]), and `contains` and `lacks` hold for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<i64>,
    /// The event starts at this time ([`Target::meeting`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<At>,
    /// The event's attendees are exactly these addresses (`{me}` the
    /// account's own), with these replies ([`Target::meeting`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attendees: Option<BTreeMap<String, Reply>>,
}

fn one_usize() -> usize {
    1
}

/// See [`Expect::raw_contains`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawContains {
    /// The object.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The text.
    pub text: String,
}

/// A provider fault a scenario injects. Targets map it to their own error
/// shape (Google's JSON errors, plain DAV statuses).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fault {
    /// `429` or `503`, optionally with `Retry-After` in seconds.
    RateLimited {
        /// HTTP status (`429` or `503`).
        status: u16,
        /// `Retry-After` in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after: Option<u64>,
    },
    /// The credentials stop working (`401`) until [`Step::Reconnect`].
    Unauthorized,
    /// The account loses the authorization for one kind (a scope the user
    /// did not grant) while the rest keeps working.
    UnauthorizedKind {
        /// The kind.
        kind: Kind,
    },
    /// Every response is delayed.
    Slow {
        /// Delay in milliseconds.
        ms: u64,
    },
    /// Every response is delayed by `ms` plus up to `jitter_ms`, a share
    /// that varies by request (plan Z2).
    Latency {
        /// Base delay in milliseconds.
        ms: u64,
        /// Extra delay of at most this many milliseconds.
        jitter_ms: u64,
    },
    /// The next writes are done, then the connection closes without an
    /// answer (a timeout after the provider committed).
    TimeoutAfterCommit,
    /// The next conditional write of an object of `kind` finds the object
    /// changed at the provider just before its precondition check: `field`
    /// set to `value`. Its validator is stale, so the provider refuses it
    /// (`412`; Google People `400 FAILED_PRECONDITION`).
    StaleValidator {
        /// Kind of the object written.
        kind: Kind,
        /// The field the concurrent edit sets.
        field: Field,
        /// Its value.
        value: String,
    },
    /// After the next `PUT` of an object of `kind`, the server sets `field`
    /// to `value` in what it stored, while its answer carries the ETag of
    /// the body as sent (iCloud, T14).
    Rewrite {
        /// Kind of the object written.
        kind: Kind,
        /// The field the server sets.
        field: Field,
        /// Its value.
        value: String,
    },
    /// The next writes that carry content are refused with `status`
    /// (`400` or `403`, not a scope or rate error).
    Rejected {
        /// HTTP status.
        status: u16,
    },
    /// Every write fails as the account lacks the write scope.
    MissingWriteScope,
    /// The next creates that choose the remote id find it taken by an
    /// object with other content.
    RemoteIdTaken,
}

/// A field a provider-side edit changes ([`Fault::StaleValidator`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// The label: a title (`SUMMARY`, Google `summary`/`title`), a
    /// contact's full name (`FN`, People `names`).
    Label,
    /// The note: `DESCRIPTION`, vCard `NOTE`, Google `description`/`notes`,
    /// People `biographies`.
    Note,
}

/// Why a target cannot run a step; the scenario is reported as skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip(pub String);

impl Skip {
    /// A skip with this reason.
    pub fn because(reason: impl Into<String>) -> Self {
        Skip(reason.into())
    }
}

/// A provider the scenarios run against. One value serves one scenario run:
/// the runner creates a fresh target per scenario.
///
/// Handles are the target's own ids of objects and collections (an event id,
/// an object path); the runner only stores and passes them back.
#[async_trait]
pub trait Target: Send {
    /// Short name used in `only` and in the report (`google`, `dav-generic`,
    /// `dav-icloud`, `radicale`).
    fn name(&self) -> &str;

    /// Entity kinds this target serves.
    fn kinds(&self) -> &[Kind];

    /// The `musubi-syncd` configuration for a node listening on `listen` with
    /// its data in `data` (provider settings included).
    fn config(&self, listen: SocketAddr, data: &Path) -> Value;

    /// Connects the account through the node's API with the tenant's admin
    /// key; returns the account id. Called once, at [`Step::Connect`].
    async fn connect(&mut self, api: &Api, admin: &str) -> Result<String, Skip>;

    /// Creates (`handle` none) or replaces (`handle` from an earlier `put`)
    /// an object. `collection` is a handle from [`Target::add_collection`],
    /// or none for the default collection of the object's kind. `refs` maps
    /// the scenario's refs to handles (group members). Returns the handle.
    async fn put(
        &mut self,
        handle: Option<&str>,
        collection: Option<&str>,
        object: &Object,
        refs: &BTreeMap<String, String>,
    ) -> Result<String, Skip>;

    /// Deletes an object.
    async fn delete(&mut self, handle: &str) -> Result<(), Skip>;

    /// Invalidates the sync cursors of one collection (handle) or all.
    async fn expire_cursor(&mut self, collection: Option<&str>) -> Result<(), Skip>;

    /// Injects a fault.
    async fn inject(&mut self, fault: &Fault, times: u32) -> Result<(), Skip>;

    /// Undoes [`Fault::Unauthorized`] and lets the node use the account again.
    async fn reconnect(&mut self, _api: &Api, _admin: &str) -> Result<(), Skip> {
        Err(Skip::because(format!("{} cannot reconnect", self.name())))
    }

    /// Adds a collection holding `kinds`; returns its handle.
    async fn add_collection(&mut self, name: &str, _kinds: &[Kind]) -> Result<String, Skip> {
        Err(Skip::because(format!(
            "{} cannot add collection {name}",
            self.name()
        )))
    }

    /// Removes a collection by handle.
    async fn remove_collection(&mut self, _handle: &str) -> Result<(), Skip> {
        Err(Skip::because(format!(
            "{} cannot remove collections",
            self.name()
        )))
    }

    /// How many requests with this label the provider has received (for
    /// [`Expect::no_requests`] and [`Expect::max_requests`]; `WRITE` counts
    /// every write).
    fn requests(&self, label: &str) -> Result<usize, Skip> {
        Err(Skip::because(format!(
            "{} does not count {label} requests",
            self.name()
        )))
    }

    /// The provider's current body of an object (a handle from [`Target::find`]
    /// or [`Target::put`]), read without the node; `None` when it is gone.
    async fn remote(&mut self, handle: &str) -> Result<Option<String>, Skip> {
        Err(Skip::because(format!(
            "{} cannot read {handle} directly",
            self.name()
        )))
    }

    /// A changed occurrence becomes an event of its own at the provider
    /// (Google's instance), which the node shows as its own entity; on
    /// iCalendar it stays in the series' resource.
    fn exceptions_apart(&self) -> bool {
        false
    }

    /// The provider's body of the exception of the series `handle` (from
    /// [`Target::find`]) whose original start is `start` (UTC,
    /// `YYYYMMDDTHHMMSSZ`), read without the node; `None` when there is no
    /// such exception. By default the series' own body when it has a
    /// `RECURRENCE-ID` at `start` (iCalendar keeps exceptions in the series'
    /// resource).
    async fn occurrence(&mut self, handle: &str, start: &str) -> Result<Option<String>, Skip> {
        let at = &start[..start.len().min(15)];
        Ok(self.remote(handle).await?.filter(|b| {
            b.lines()
                .any(|l| l.starts_with("RECURRENCE-ID") && l.contains(at))
        }))
    }

    /// The address the account answers invitations under at the provider,
    /// what a scenario's `{me}` stands for.
    fn me(&self) -> String;

    /// What the provider's body of an event (from [`Target::remote`]) says
    /// about the meeting. By default the body is iCalendar.
    fn meeting(&self, body: &str) -> Result<Meeting, String> {
        Meeting::of_ical(body)
    }

    /// Handles of the provider's live objects of `kind` labelled `label`
    /// ([`Object::label`]), read without the node.
    async fn find(&mut self, kind: Kind, label: &str) -> Result<Vec<String>, Skip> {
        Err(Skip::because(format!(
            "{} cannot list {kind:?} {label:?} directly",
            self.name()
        )))
    }

    /// Makes the provider hold every write until [`Target::release`].
    async fn hold(&mut self) -> Result<(), Skip> {
        Err(Skip::because(format!("{} cannot hold writes", self.name())))
    }

    /// Lets held writes go on.
    async fn release(&mut self) -> Result<(), Skip> {
        Err(Skip::because(format!("{} cannot hold writes", self.name())))
    }

    /// The default collection of `kind` as the end of the node's remote
    /// collection reference (`GET /v1/collections`), where [`Step::Write`]
    /// creates.
    fn home(&self, kind: Kind) -> Result<String, Skip> {
        Err(Skip::because(format!(
            "{} has no home for {kind:?}",
            self.name()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenarios_parse_and_reject_unknown_fields() {
        let s = Scenario::parse(
            r#"{"name":"n","description":"d","kinds":["event","group"],"steps":[
                {"op":"put","ref":"a","object":{"kind":"event","title":"t","day":-3}},
                {"op":"inject","fault":{"type":"rate_limited","status":429,"retry_after":2}},
                {"op":"expect","converged":true,"window_first":["a"]}]}"#,
        )
        .expect("parse");
        assert_eq!(
            s.steps[0],
            Step::Put {
                reference: "a".into(),
                collection: None,
                object: Object::Event {
                    title: "t".into(),
                    day: -3,
                    hour: 10,
                    minutes: 60,
                    all_day: false,
                    unknown: None,
                    organizer: None,
                    attendees: Vec::new(),
                },
                copies: None,
            }
        );
        assert!(matches!(s.steps[1], Step::Inject { times: 1, .. }));
        let Step::Expect(e) = &s.steps[2] else {
            panic!("expect")
        };
        assert!(e.converged && e.window_first == ["a"] && e.timeout_ms.is_none());
        let invited = Scenario::parse(
            r#"{"name":"n","description":"d","kinds":["event"],"steps":[
                {"op":"put","ref":"m","object":{"kind":"event","title":"t","day":1,
                 "organizer":"o@x.test","attendees":[{"email":"{me}"},{"email":"a@x.test","status":"accepted"}]}}]}"#,
        )
        .expect("parse");
        let Step::Put {
            object: Object::Event { attendees, .. },
            ..
        } = &invited.steps[0]
        else {
            panic!("put")
        };
        assert_eq!(
            attendees.iter().map(|a| a.status).collect::<Vec<_>>(),
            [Reply::NeedsAction, Reply::Accepted]
        );
        for bad in [
            r#"{"name":"n","description":"d","kinds":[],"steps":[],"extra":1}"#,
            r#"{"name":"n","description":"d","kinds":[],"steps":[{"op":"expect","eventually":true}]}"#,
            r#"{"name":"n","description":"d","kinds":[],"steps":[{"op":"teleport"}]}"#,
        ] {
            assert!(Scenario::parse(bad).is_err(), "{bad}");
        }
    }
}
