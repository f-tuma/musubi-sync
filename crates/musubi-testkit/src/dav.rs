//! Hermetic in-process fake CalDAV/CardDAV server (plan, chapter 8.2) for the
//! DAV adapter (K4, K7) and the conformance runner. Deviations from RFC 4918,
//! 4791, 6352, 6578 and from real servers are in
//! `crates/musubi-testkit/FIDELITY.md`.
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! use musubi_testkit::dav::{Config, FakeDav, Kind};
//! let dav = FakeDav::start(Config::default()).await?;
//! let cal = dav.add_collection(Kind::Calendar(&["VEVENT", "VTODO"]), "work", "Work");
//! dav.put(&cal, "a.ics", "BEGIN:VCALENDAR\r\n…\r\nEND:VCALENDAR\r\n");
//! let server_url = dav.server_url(); // http://127.0.0.1:<port>/ ; user "alice", password "secret"
//! # Ok(()) }
//! ```
//!
//! Every [`Host`] is its own loopback listener; all of them share one state.
//! Resources (paths with the default user `alice`):
//!
//! | Path | Resource |
//! | --- | --- |
//! | `/.well-known/caldav`, `/.well-known/carddav` | `301` to `/`, without authentication |
//! | `/` | root; `D:current-user-principal` |
//! | `/principals/alice/` | principal: `D:principal-URL`, `C:calendar-home-set`, `CR:addressbook-home-set` |
//! | `/calendars/alice/` | calendar home (schedule inbox and outbox are there from the start) |
//! | `/addressbooks/alice/` | address book home |
//! | `{home}{slug}/` | a collection, see [`Kind`] |
//! | `{home}{slug}/{name}` | an object (`GET`) |
//!
//! Methods: `PROPFIND` (Depth 0 and 1; `prop`, `allprop` or an empty body),
//! `REPORT` (`D:sync-collection`, `C:calendar-query`, `C:calendar-multiget`,
//! `CR:addressbook-multiget`), `GET`, `HEAD`, `OPTIONS`, and `PUT` and `DELETE`
//! of objects with `If-Match` / `If-None-Match` as the [`Profile`] treats
//! them. Anything else is `405`.
//! Every request except well-known needs `Authorization: Basic` with the
//! configured user and password, else `401` with `WWW-Authenticate: Basic`.
//!
//! Hrefs in responses are absolute paths. A home set on another host than the
//! principal (profile `icloud`: the partition hosts) is an absolute URL.
//! Must run inside a tokio runtime.

#![allow(
    clippy::result_large_err,
    reason = "handlers short-circuit with the HTTP error response itself; size is irrelevant in a test fake"
)]

mod faults;
mod props;
mod range;
mod report;
mod serve;
mod state;
mod xml;

pub use self::xml::{El, parse};
pub use faults::set_property;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use tokio::task::JoinHandle;

use self::serve::handle;
use self::state::{same_path, split_object};

/// `DAV:` namespace.
pub const NS_DAV: &str = "DAV:";
/// CalDAV namespace (RFC 4791).
pub const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
/// CardDAV namespace (RFC 6352).
pub const NS_CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
/// Apple's calendarserver namespace (`getctag`, `subscribed`).
pub const NS_CS: &str = "http://calendarserver.org/ns/";
/// Prefix of every sync token; the collection path and a version follow.
pub const SYNC_TOKEN_PREFIX: &str = "http://musubi.test/sync";

/// Server configuration. All fields have working defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Basic auth user; also the last segment of the principal and home paths.
    pub user: String,
    /// Basic auth password (change it later with [`FakeDav::set_password`]).
    pub password: String,
    /// Server behaviour.
    pub profile: Profile,
    /// CardDAV on its own host ([`Host::Carddav`]) with its own principal, as
    /// a generic server with separate `caldav_url` and `carddav_url`.
    /// Profile `icloud` is always split.
    pub split: bool,
    /// Delay before every response (benchmark D1 uses 50 ms).
    pub latency: Duration,
    /// Spread of the delay: each response waits `latency ± jitter`, drawn
    /// uniformly and deterministically.
    pub jitter: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            user: "alice".into(),
            password: "secret".into(),
            profile: Profile::Generic,
            split: false,
            latency: Duration::ZERO,
            jitter: Duration::ZERO,
        }
    }
}

/// Server behaviour (plan, chapter 5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// A standards-following server (Radicale, Baïkal, Nextcloud).
    Generic,
    /// iCloud as T11 measured it: CalDAV and CardDAV on separate entry
    /// hosts, home sets as absolute URLs on the partition hosts, T11's
    /// privilege sets, no `CR:supported-address-data` (`404`), vCard 3.0
    /// only, a notifications collection in the calendar home. A bad
    /// `sync-collection` token is `412` on address books (`403` on
    /// calendars); an initial `sync-collection` lists the collection itself
    /// (`200`, address books without the trailing slash); an
    /// `addressbook-multiget` naming the collection fails whole with `400`.
    ///
    /// Writes as T14 measured them (docs/research/phase3/live-t14.md):
    /// calendars ignore `If-None-Match: *` and `If-Match: *` (a create
    /// overwrites, an update of a missing object creates it); address books
    /// answer `If-None-Match: *` on an existing card with `403` and
    /// `If-Match: *` with `412` (existing) or `404` (missing). `If-Match` with
    /// an ETag is enforced on `PUT` everywhere and on calendar `DELETE`; a
    /// card `DELETE` ignores it and answers `204` even for a missing card. A
    /// calendar `PUT` replaces every `VTIMEZONE` without `X-LIC-LOCATION` by
    /// a longer one of its own, moved to the end; a card `201` has the body
    /// `Created`.
    Icloud,
}

/// One listener of the fake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Host {
    /// CalDAV entry (`caldav.icloud.com`); the only entry when not split.
    Caldav,
    /// CardDAV entry (`contacts.icloud.com`); used when split.
    Carddav,
    /// Calendar home sets in profile `icloud` (`pNN-caldav.icloud.com`).
    CaldavPartition,
    /// Address book home sets in profile `icloud` (`pNN-contacts.icloud.com`).
    CarddavPartition,
    /// A host outside the account: answers `404` to everything and only logs
    /// requests, so a test can prove nothing (no password) was sent there.
    Outside,
}

const HOSTS: [Host; 5] = [
    Host::Caldav,
    Host::Carddav,
    Host::CaldavPartition,
    Host::CarddavPartition,
    Host::Outside,
];

/// Collection type. Calendars and inbox, outbox, notifications and
/// subscriptions live in the calendar home, address books in the address book home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `C:calendar` with these `C:supported-calendar-component-set` entries;
    /// an empty slice leaves the property out (RFC 4791: all components).
    Calendar(&'static [&'static str]),
    /// `CR:addressbook`.
    AddressBook,
    /// `C:schedule-inbox`.
    ScheduleInbox,
    /// `C:schedule-outbox`.
    ScheduleOutbox,
    /// `CS:notification` (iCloud, calendarserver).
    Notifications,
    /// `CS:subscribed` (a calendar subscription).
    Subscribed,
}

/// A way one collection departs from normal behaviour, for [`FakeDav::quirk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    /// No `CS:getctag`.
    NoCtag,
    /// No `D:sync-token`, no `sync-collection` in `D:supported-report-set`;
    /// `REPORT sync-collection` answers `403` with `D:supported-report`.
    NoSync,
    /// `D:getetag` is weak (`W/"…"`).
    WeakEtag,
    /// No `D:getetag` (a `404` propstat) and no `ETag` header.
    NoEtag,
    /// `D:current-user-privilege-set` has only `D:read`.
    ReadOnly,
    /// `D:owner` is the user's own principal.
    OwnedByUser,
    /// `D:owner` is somebody else's principal.
    OwnedByOther,
    /// `D:resourcetype` has `CS:shared` (somebody shared it with the user),
    /// as caldav-sharing marks it.
    SharedToUser,
    /// `A:calendar-color` in Apple's form with the alpha part.
    Colored,
}

/// A scripted misbehaviour, for [`FakeDav::fail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// `status` with an empty body and `Retry-After: <s>` when set; `401`
    /// also carries `WWW-Authenticate: Basic`. Covers `401`, `403`, `404`,
    /// `405`, `429`, `500`, `501`, `503`.
    Status {
        /// HTTP status.
        status: u16,
        /// `Retry-After` in seconds.
        retry_after: Option<u64>,
    },
    /// `status` (`403` as Radicale and iCloud CalDAV, `409`, or `412` as
    /// iCloud CardDAV) with
    /// `<D:error><D:valid-sync-token/></D:error>`, whatever the token.
    InvalidSyncToken {
        /// HTTP status.
        status: u16,
    },
    /// A `sync-collection` answer keeps at most this many members: `207`
    /// with a `D:response` for the collection href in status `507` and a
    /// token that continues after the last member kept (RFC 6578, 3.6).
    /// Applies only to `REPORT sync-collection`.
    Truncate(usize),
    /// Waits this long, then answers normally.
    Delay(Duration),
    /// `status` (`301`, `302`, `307`, `308`) with `Location` set to the same
    /// path and query on `to`.
    Redirect {
        /// HTTP status.
        status: u16,
        /// Target listener.
        to: Host,
    },
    /// Every object a multiget names changes (new ETag, same body) just
    /// before the answer, as if written between listing and fetching.
    /// Applies only to multiget reports.
    ChangeBeforeMultiget,
    /// Every object a multiget names is deleted just before the answer
    /// (per-href `404`). Applies only to multiget reports.
    DeleteBeforeMultiget,
    /// `207 Multi-Status` with a body that is not well-formed XML.
    Garbage,
    /// The write is done, then the connection closes without an answer, as
    /// a timeout after the server committed. Applies only to `PUT` and
    /// `DELETE`.
    TimeoutAfterCommit,
    /// Just before the precondition check, the object the request names
    /// gets `property` set to `value` as a new version (a concurrent edit):
    /// the client's validator is stale, so a conditional write answers `412`.
    /// Applies only to `PUT` and `DELETE` of an existing object.
    StaleValidator {
        /// Property name (`SUMMARY`, `FN`, `DESCRIPTION`, …).
        property: String,
        /// Its new value.
        value: String,
    },
    /// After a successful `PUT` the server sets `property` to `value` in
    /// what it stored, as a new version, while the answer carries the ETag
    /// of the body as sent: the plan's `Rewrite` (8), which acts as another
    /// party's edit right after the write. (Measured iCloud answers the
    /// ETag of the rewritten body and rewrites only `VTIMEZONE`, T14.)
    /// Applies only to `PUT`.
    Rewrite {
        /// Property name.
        property: String,
        /// Its new value.
        value: String,
    },
}

/// Which requests a [`Fault`] applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Req {
    /// Every request to every host.
    Any,
    /// One method (`PROPFIND`, `REPORT`, `GET`, …).
    Method(&'static str),
    /// One report by root element name (`sync-collection`, `calendar-query`,
    /// `calendar-multiget`, `addressbook-multiget`).
    Report(&'static str),
    /// Every request to exactly this path (a collection path with its
    /// trailing slash; the slash is optional in the request).
    Path(String),
}

impl Req {
    /// A request of `method` to `path` (a `REPORT` with root element
    /// `report`) matches `self`.
    fn matches(&self, method: &str, path: &str, report: Option<&str>) -> bool {
        match self {
            Req::Any => true,
            Req::Method(m) => *m == method,
            Req::Report(r) => report == Some(r),
            Req::Path(p) => same_path(p, path),
        }
    }
}

/// One logged request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Listener it arrived at.
    pub host: Host,
    /// Method.
    pub method: String,
    /// Path and query.
    pub path: String,
    /// `Depth` header.
    pub depth: Option<String>,
    /// Root element name of a `REPORT` body.
    pub report: Option<String>,
    /// An `Authorization` header was present.
    pub auth: bool,
    /// `If-Match` header.
    pub if_match: Option<String>,
    /// `If-None-Match` header.
    pub if_none_match: Option<String>,
}

impl Request {
    /// `METHOD`, or `REPORT <root element>`: the key of [`FakeDav::count`].
    pub fn label(&self) -> String {
        match &self.report {
            Some(r) => format!("{} {r}", self.method),
            None => self.method.clone(),
        }
    }
}

/// The running fake server. Dropping it stops accepting connections;
/// connections a client already holds open are answered until it closes them.
pub struct FakeDav {
    inner: Arc<Inner>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for FakeDav {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        self.inner.served.check_on_drop();
    }
}

struct Inner {
    config: Config,
    bases: BTreeMap<Host, String>,
    state: Mutex<State>,
    gate: faults::Gate,
    served: crate::served::Log,
}

#[derive(Default)]
struct State {
    version: u64,
    password: String,
    latency: Duration,
    jitter: Duration,
    /// `latency ± jitter` per kind of request, before `latency`: the first
    /// that matches ([`FakeDav::set_latency_for`]).
    latencies: Vec<(Req, Duration, Duration)>,
    /// Delays drawn so far, the input of `google::jittered`.
    draws: u64,
    collections: BTreeMap<String, Collection>,
    faults: Vec<(Req, Fault, u32)>,
    /// Requests still to be held ([`FakeDav::hold_next`]); dropping the
    /// sender lets the held ones go on.
    hold_next: Option<(Req, u32, tokio::sync::watch::Sender<()>)>,
    requests: Vec<Request>,
}

struct Collection {
    kind: Kind,
    name: String,
    quirks: Vec<Quirk>,
    objects: BTreeMap<String, Obj>,
    /// Sync tokens below this version are invalid.
    min_sync: u64,
    /// Version of the last change (the ctag).
    changed: u64,
}

struct Obj {
    /// `None` is a tombstone, kept for `sync-collection`.
    body: Option<String>,
    version: u64,
}

impl Collection {
    fn has(&self, q: Quirk) -> bool {
        self.quirks.contains(&q)
    }

    fn syncs(&self) -> bool {
        matches!(self.kind, Kind::Calendar(_) | Kind::AddressBook) && !self.has(Quirk::NoSync)
    }

    fn etag(&self, o: &Obj) -> Option<String> {
        if self.has(Quirk::NoEtag) {
            None
        } else if self.has(Quirk::WeakEtag) {
            Some(format!("W/\"e{}\"", o.version))
        } else {
            Some(format!("\"e{}\"", o.version))
        }
    }

    fn data_prop(&self) -> (&'static str, &'static str) {
        if self.kind == Kind::AddressBook {
            (NS_CARDDAV, "address-data")
        } else {
            (NS_CALDAV, "calendar-data")
        }
    }
}

impl FakeDav {
    /// Binds one `127.0.0.1:0` listener per [`Host`] and starts serving.
    pub async fn start(config: Config) -> std::io::Result<Self> {
        let mut listeners = Vec::new();
        let mut bases = BTreeMap::new();
        for host in HOSTS {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            bases.insert(host, format!("http://{}", l.local_addr()?));
            listeners.push((host, l));
        }
        let mut state = State {
            password: config.password.clone(),
            latency: config.latency,
            jitter: config.jitter,
            ..State::default()
        };
        let cal_home = format!("/calendars/{}/", config.user);
        let mut seed = vec![
            ("inbox", Kind::ScheduleInbox),
            ("outbox", Kind::ScheduleOutbox),
        ];
        if config.profile == Profile::Icloud {
            seed.push(("notification", Kind::Notifications));
        }
        for (slug, kind) in seed {
            state.add(format!("{cal_home}{slug}/"), kind, slug);
        }
        let inner = Arc::new(Inner {
            config,
            bases,
            state: Mutex::new(state),
            gate: faults::Gate::default(),
            served: crate::served::Log::default(),
        });
        let mut tasks = Vec::new();
        for (host, listener) in listeners {
            let app = Router::new()
                .fallback(handle)
                .layer(axum::middleware::from_fn_with_state(
                    inner.served.clone(),
                    crate::served::record,
                ))
                .with_state((inner.clone(), host));
            tasks.push(tokio::spawn(crate::served::serve(
                listener,
                app,
                inner.served.clone(),
            )));
        }
        Ok(Self { inner, tasks })
    }

    /// `http://127.0.0.1:<port>` of a listener.
    pub fn url(&self, host: Host) -> String {
        self.inner.bases[&host].clone()
    }

    /// The address a user enters: the CalDAV entry with an empty path.
    pub fn server_url(&self) -> String {
        format!("{}/", self.url(Host::Caldav))
    }

    /// `server_url`, or the CardDAV entry when split.
    pub fn carddav_url(&self) -> String {
        if self.inner.split() {
            format!("{}/", self.url(Host::Carddav))
        } else {
            self.server_url()
        }
    }

    /// Principal path (the same on both entries when split).
    pub fn principal(&self) -> String {
        self.inner.principal()
    }

    /// Calendar home path.
    pub fn calendar_home(&self) -> String {
        self.inner.home(true)
    }

    /// Address book home path.
    pub fn addressbook_home(&self) -> String {
        self.inner.home(false)
    }

    /// Creates a collection in its home; returns its path (with a trailing slash).
    ///
    /// # Panics
    /// If it exists.
    pub fn add_collection(&self, kind: Kind, slug: &str, displayname: &str) -> String {
        let path = format!("{}{slug}/", self.inner.home(kind != Kind::AddressBook));
        let mut s = self.inner.lock();
        assert!(!s.collections.contains_key(&path), "{path} exists");
        s.add(path.clone(), kind, displayname);
        path
    }

    /// Removes a collection with its objects.
    pub fn remove_collection(&self, path: &str) {
        self.inner.lock().collections.remove(path);
    }

    /// Creates or replaces an object; returns its path. The body is served
    /// byte for byte.
    ///
    /// # Panics
    /// If the collection does not exist, or (profile `icloud`) a vCard is
    /// not version 3.0.
    pub fn put(&self, collection: &str, name: &str, body: &str) -> String {
        let mut s = self.inner.lock();
        let c = s.collections.get(collection).expect("unknown collection");
        if c.kind == Kind::AddressBook && self.inner.config.profile == Profile::Icloud {
            assert!(body.contains("VERSION:3.0"), "iCloud serves vCard 3.0 only");
        }
        s.store(collection, name, body.to_owned());
        format!("{collection}{name}")
    }

    /// Deletes an object (a tombstone stays for `sync-collection`). Deleting
    /// a missing object does nothing.
    pub fn delete(&self, path: &str) {
        let mut s = self.inner.lock();
        let (col, name) = split_object(path);
        if s.collections
            .get(col)
            .and_then(|c| c.objects.get(name)?.body.as_ref())
            .is_some()
        {
            s.tombstone(col, name);
        }
    }

    /// Changes `collection`'s behaviour from now on. Unknown collections are ignored.
    pub fn quirk(&self, collection: &str, quirk: Quirk) {
        if let Some(c) = self.inner.lock().collections.get_mut(collection) {
            c.quirks.push(quirk);
        }
    }

    /// Invalidates every sync token of a collection issued so far: the next
    /// `sync-collection` with one answers `403` with `D:valid-sync-token`.
    pub fn expire_sync_tokens(&self, collection: &str) {
        let mut s = self.inner.lock();
        let v = s.version + 1;
        s.version = v;
        if let Some(c) = s.collections.get_mut(collection) {
            c.min_sync = v;
        }
    }

    /// The token `sync-collection` would return now for a full read.
    pub fn sync_token(&self, collection: &str) -> String {
        format!(
            "{SYNC_TOKEN_PREFIX}{collection}{}",
            self.inner.lock().version
        )
    }

    /// The `D:getetag` value served for an object, raw (quotes, `W/`).
    pub fn etag(&self, path: &str) -> Option<String> {
        let s = self.inner.lock();
        let (col, name) = split_object(path);
        let c = s.collections.get(col)?;
        let o = c.objects.get(name).filter(|o| o.body.is_some())?;
        c.etag(o)
    }

    /// The live objects of `collection` (no tombstones): name → body.
    /// Empty for an unknown collection.
    pub fn bodies(&self, collection: &str) -> BTreeMap<String, String> {
        let s = self.inner.lock();
        s.collections
            .get(collection)
            .map(|c| {
                c.objects
                    .iter()
                    .filter_map(|(n, o)| Some((n.clone(), o.body.clone()?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Makes the next `times` matching requests misbehave as `fault`. Faults
    /// are checked in the order they were added; [`Fault::Truncate`] and the
    /// multiget faults skip requests they do not apply to.
    pub fn fail(&self, req: Req, fault: Fault, times: u32) {
        self.inner.lock().faults.push((req, fault, times));
    }

    /// Changes the password (the old one then gets `401`).
    pub fn set_password(&self, password: &str) {
        self.inner.lock().password = password.to_owned();
    }

    /// Changes the per-response delay.
    pub fn set_latency(&self, latency: Duration) {
        self.inner.lock().latency = latency;
    }

    /// Makes requests matching `req` wait `latency ± jitter` instead of
    /// the general delay; the first matching call wins.
    pub fn set_latency_for(&self, req: Req, latency: Duration, jitter: Duration) {
        self.inner.lock().latencies.push((req, latency, jitter));
    }

    /// Waits until no request is in the fake, then takes the requests
    /// answered since the last call, on every host, with the time each spent in the fake.
    pub async fn served(&self) -> Vec<crate::served::Served> {
        self.inner.served.take().await
    }

    /// Requests received so far, in order.
    pub fn requests(&self) -> Vec<Request> {
        self.inner.lock().requests.clone()
    }

    /// Requests whose method or [`Request::label`] is `label` (`"PROPFIND"`,
    /// `"REPORT"`, `"REPORT calendar-multiget"`).
    pub fn count(&self, label: &str) -> usize {
        let s = self.inner.lock();
        s.requests
            .iter()
            .filter(|r| r.method == label || r.label() == label)
            .count()
    }

    /// Forgets the logged requests.
    pub fn clear_requests(&self) {
        self.inner.lock().requests.clear();
    }
}

struct Cx<'a> {
    inner: &'a Inner,
    host: Host,
}
