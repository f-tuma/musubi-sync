//! Writes (docs/plan/phase3.md 5.2, 5.3, 5.5, checkpoint K5) to Calendar,
//! Tasks and People, after the T13 live run
//! (docs/research/phase3/live-t13.md).
//!
//! - **Calendar:** `events.insert` with an id derived from the client key
//!   ([`event_id`]), `events.patch` and `events.delete` with `If-Match`.
//!   `sendUpdates` is always the request's `all` or `externalOnly`, never
//!   `none` (5.5): without attendees it notifies nobody anyway. A changed
//!   occurrence of a series is its own Google event (the instance
//!   `<series id>_<original start>`): an update `patch`es the series, then
//!   each changed instance with `If-Match` of its etag from `events.get`;
//!   `412` or a gone instance is a `Conflict` like the series' own, and a
//!   lost answer after the first write is `Uncertain`.
//! - **Tasks:** `tasks.insert` without an id (Google assigns it), `patch`
//!   and `delete` with `If-Match`. `locate` of a create searches by content
//!   from `sent_at` on.
//! - **People:** `createContact` with the client key in `clientData`,
//!   `updateContact` with the etag in the body and `updatePersonFields`,
//!   `deleteContact` (no etag: compared by a `get` first). One contact is
//!   delivered at a time per Google user, whichever accounts are theirs: the
//!   caller takes [`GoogleProvider::turn`] before it records a write as sent.
//!
//! An update sends only the top-level fields that differ from the base, and
//! `null` for a removed one: Google keeps everything else as stored. The
//! response (the full resource with its new etag) is the new base.
//!
//! Once a request is out, a lost answer (timeout, reset, an unreadable body,
//! a `2xx` whose body does not parse) and every `5xx` is
//! [`ApplyOutcome::Uncertain`] (K1). `401`, `429` and a
//! rate-limit or missing-scope `403` are errors: Google refused before
//! applying anything.
//!
//! **Derived event ids.** The id is the base32hex form (lower case, no
//! padding, 52 characters) of SHA-256 over the collection and the client
//! key, so the same delivery always names the same id and `locate` finds it
//! again. A deleted event keeps its id as a `cancelled` tombstone (T13 9):
//! the engine must give a re-created placement a new client key (a new
//! generation). If one comes again, `insert` answers `409` over a tombstone
//! and the write is [`Rejection::RemoteIdCollision`], never an overwrite.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, Weak};

use jiff::{SignedDuration, Timestamp};
use musubi_model::provider::Provider;
use musubi_model::remote::RemoteRef;
use musubi_model::store::CanonicalJson;
use musubi_model::{
    AccountCx, AccountId, ApplyOutcome, CollectionRef, EntityKind, Located, PlacementId,
    ProviderWrite, Raw, Rejection, RemoteKey, RemoteObject, SendUpdates, StoreError, SyncError,
    Validator, WriteOp, WriteRequest,
};
use reqwest::header::{IF_MATCH, RETRY_AFTER};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tokio::sync::OwnedMutexGuard;

use crate::encode::{INSTANCES, event_view, same_task};
use crate::people::{PERSON_FIELDS, written};
use crate::provider::{
    GoogleProvider, Target, body, classify, join, permanent, raw_object, retry_after,
};
use crate::tasks::list_error;

/// `clientData` key of the People marker; its value is the client key, the
/// placement id in text form (plan 5.3).
pub const PEOPLE_MARKER: &str = "musubi.placement";

/// How long a new contact may be missing from `connections.list` (plan 5.3).
const PEOPLE_DELAY: SignedDuration = SignedDuration::from_mins(10);

/// Clock skew allowed when searching Tasks by `updated` from `sent_at`.
const SKEW: SignedDuration = SignedDuration::from_secs(60);

/// Person fields an update may change; the rest are output only.
const UPDATABLE: &[&str] = &[
    "addresses",
    "biographies",
    "birthdays",
    "clientData",
    "emailAddresses",
    "names",
    "nicknames",
    "organizations",
    "phoneNumbers",
    "urls",
];

/// The Google user (`sub`) an account belongs to.
/// It reads a store, so it runs on the blocking pool.
pub(crate) type UserOf = Arc<dyn Fn(AccountId) -> Result<String, StoreError> + Send + Sync>;

/// The locks that are held or waited for.
type Locks<K> = Mutex<HashMap<K, Weak<tokio::sync::Mutex<()>>>>;

/// Who delivers a contact: Google asks for one mutate request at a time per
/// user (O8), and two tenants may connect the same one. The node is the only
/// process on its accounts (`musubi-syncd` holds the data directory's lock),
/// so the order lives in memory. The accounts of a user take turns, each with
/// the first of its own queue: a tenant that writes a thousand contacts does
/// not make another wait for them.
pub(crate) struct PeopleLocks {
    user_of: UserOf,
    accounts: Locks<AccountId>,
    users: Locks<String>,
}

/// The turn to deliver one contact, until dropped ([`GoogleProvider::turn`]).
#[derive(Debug)]
pub struct PeopleTurn {
    _user: OwnedMutexGuard<()>,
    _account: OwnedMutexGuard<()>,
}

/// The lock of `key`; waiters get it in the order of asking.
async fn acquire<K: Eq + Hash>(locks: &Locks<K>, key: K) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = locks.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, l| l.strong_count() > 0);
        let known = map.get(&key).and_then(Weak::upgrade);
        known.unwrap_or_else(|| {
            let new = Arc::default();
            map.insert(key, Arc::downgrade(&new));
            new
        })
    };
    lock.lock_owned().await
}

impl PeopleLocks {
    pub(crate) fn new(user_of: UserOf) -> Self {
        Self {
            user_of,
            accounts: Mutex::default(),
            users: Mutex::default(),
        }
    }

    /// Waits for the account's turn. An unknown user is an error, not a write
    /// out of turn.
    async fn turn(&self, account: AccountId) -> Result<PeopleTurn, SyncError> {
        let of_account = acquire(&self.accounts, account).await;
        let user_of = self.user_of.clone();
        let user = match tokio::task::spawn_blocking(move || user_of(account)).await {
            Ok(user) => user.map_err(|e| SyncError::Transient(e.into()))?,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => return Err(SyncError::Transient(e.into())),
        };
        Ok(PeopleTurn {
            _user: acquire(&self.users, user).await,
            _account: of_account,
        })
    }
}

/// The Calendar event id of a create: the client key itself, which is the
/// reserved key of the created placement (plan 4.1; 26 characters of
/// lowercase base32hex, an id Google accepts). The echo of the create in a
/// delta then lands on the provisional item's key. `None` for any other key:
/// the engine never makes one, so the write is rejected.
pub fn event_id(client_key: &RemoteKey) -> Option<String> {
    client_key
        .0
        .parse::<PlacementId>()
        .is_ok()
        .then(|| client_key.0.clone())
}

/// The key of the object a create in `collection` makes under `client_key`:
/// [`event_id`] for an event; `None` where Google names the object itself
/// (Tasks, People) or for a key that is no reserved key.
pub fn created_key(
    collection: &CollectionRef,
    _kind: EntityKind,
    client_key: &RemoteKey,
) -> Option<RemoteKey> {
    event_id(client_key)
        .filter(|_| matches!(Target::of(collection), Target::Calendar))
        .map(RemoteKey)
}

/// The address the account answers invitations under in `collection`: a
/// calendar's id. Google marks the attendee whose e-mail is the calendar's id
/// as `self` (the copy of the event in that calendar); for the primary
/// calendar it is the account's e-mail. `None` outside calendars.
pub fn own_address(collection: &CollectionRef) -> Option<String> {
    matches!(Target::of(collection), Target::Calendar).then(|| collection.0.clone())
}

fn not_reserved() -> SyncError {
    permanent("client key is not a reserved key")
}

/// A response read to the end.
struct Reply {
    status: StatusCode,
    retry_after: Option<std::time::Duration>,
    body: Vec<u8>,
}

impl Reply {
    /// `error.status` of a `google.rpc.Status` body (People has no reasons).
    fn rpc_status(&self) -> Option<String> {
        let v: Value = serde_json::from_slice(&self.body).ok()?;
        v["error"]["status"].as_str().map(str::to_owned)
    }
}

/// Where and what a request names.
struct Op<'a> {
    collection: &'a CollectionRef,
    target: Target<'a>,
}

fn op(req: &WriteRequest) -> Result<Op<'_>, SyncError> {
    let collection = match &req.op {
        WriteOp::Create { collection, .. } => collection,
        WriteOp::Update { target, .. } | WriteOp::Delete { target, .. } => &target.collection,
        _ => return Err(permanent("unknown write operation")),
    };
    let target = Target::of(collection);
    let expected = match target {
        Target::Calendar => EntityKind::Event,
        Target::Tasks(_) => EntityKind::Task,
        Target::People => EntityKind::Contact,
    };
    if req.kind != expected {
        return Err(permanent(format!(
            "{:?} cannot be written to this collection",
            req.kind
        )));
    }
    // `url::Url` drops `.` and `..` segments; People keys are checked by `person_id`.
    if let WriteOp::Update { target: t, .. } | WriteOp::Delete { target: t, .. } = &req.op
        && !matches!(target, Target::People)
        && (matches!(t.key.0.as_str(), "" | "." | "..") || t.key.0.contains('/'))
    {
        return Err(permanent("not a Google resource id"));
    }
    Ok(Op { collection, target })
}

/// A JSON object body, or a permanent error.
fn object(raw: &Raw) -> Result<Map<String, Value>, SyncError> {
    match serde_json::from_slice(&raw.body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(permanent("write body is not a JSON object")),
    }
}

/// The JSON Merge Patch (RFC 7386, Google's `patch` semantics) from `old`
/// to `new`: changed fields, nested objects as their own patch, `null` for a
/// removed field (an all-day `start` that becomes timed loses its `date`).
pub(crate) fn changes(old: &Map<String, Value>, new: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in new {
        match (old.get(k), v) {
            (Some(o), _) if o == v => {}
            (Some(Value::Object(o)), Value::Object(n)) => {
                out.insert(k.clone(), Value::Object(changes(o, n)));
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for k in old.keys().filter(|k| !new.contains_key(*k)) {
        out.insert(k.clone(), Value::Null);
    }
    out
}

/// One changed occurrence of an event body ([`INSTANCES`]).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Instance {
    /// Suffix of the instance event id.
    id: String,
    /// The original start of the occurrence, as `recurrenceOverrides` has it.
    recurrence_id: String,
    patch: Map<String, Value>,
    /// Comparable views of the occurrence, unchanged and changed.
    before: Map<String, Value>,
    after: Map<String, Value>,
    /// The unchanged occurrence and the patch of it as the series has them
    /// before its write, for a write of the instance first. A body encoded
    /// without them meets the instance as changed: a conflict, and the merge
    /// encodes it anew.
    #[serde(default)]
    was: Option<Map<String, Value>>,
    #[serde(default)]
    was_patch: Option<Map<String, Value>>,
}

/// What Google holds of an [`Instance`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// The occurrence as the series has it.
    Unchanged,
    /// What we write.
    Ours,
    /// Anything else: changed or cancelled by someone, or nothing.
    Changed,
}

impl Instance {
    /// What Google holds of it as `now`, written before the series when
    /// `first`.
    fn seen(&self, now: Option<&RemoteObject>, first: bool) -> Seen {
        let now = now.and_then(|o| object(&o.raw).ok());
        let before = match first {
            true => self.was.as_ref().unwrap_or(&self.before),
            false => &self.before,
        };
        match now.and_then(|m| content(&m)) {
            Some(c) if c == self.after => Seen::Ours,
            Some(c) if c == *before => Seen::Unchanged,
            _ => Seen::Changed,
        }
    }

    /// The patch of it, written before the series when `first`.
    fn patch(&self, first: bool) -> &Map<String, Value> {
        match (first, &self.was_patch) {
            (true, Some(p)) => p,
            _ => &self.patch,
        }
    }

    /// `out`, a refusal naming the occurrence.
    fn named(&self, out: ApplyOutcome) -> ApplyOutcome {
        match out {
            ApplyOutcome::Rejected {
                rejection: Rejection::Other(why),
                ..
            } => ApplyOutcome::rejected(Rejection::Other(format!(
                "occurrence {}: {why}",
                self.recurrence_id
            ))),
            out => out,
        }
    }
}

/// The occurrences the series update `req` makes events of their own
/// ([`INSTANCES`]): the engine's `Exceptions::of`, each the event's key, the
/// `recurrenceOverrides` member it takes over from the series and the content
/// it is to have, as [`holds`] compares it.
pub fn exceptions(req: &WriteRequest) -> Vec<(RemoteKey, String, CanonicalJson)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        id: String,
        recurrence_id: String,
        after: Map<String, Value>,
    }
    let WriteOp::Update { target, body, .. } = &req.op else {
        return Vec::new();
    };
    let Ok(mut m) = object(body) else {
        return Vec::new();
    };
    let entries: Vec<Entry> = m
        .remove(INSTANCES)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    entries
        .into_iter()
        .map(|e| {
            let key = RemoteKey(format!("{}_{}", target.key.0, e.id));
            let after = serde_json::value::to_raw_value(&e.after).expect("a JSON object");
            (key, e.recurrence_id, after)
        })
        .collect()
}

/// Whether the event `raw` has the content `wanted` of [`exceptions`]. A
/// cancelled one has none.
pub fn holds(raw: &Raw, wanted: &CanonicalJson) -> bool {
    let wanted = serde_json::from_str::<Map<String, Value>>(wanted.get());
    object(raw).is_ok_and(|m| wanted.is_ok_and(|w| content(&m) == Some(w)))
}

/// The comparable view of an instance ([`event_view`]), none once cancelled.
fn content(m: &Map<String, Value>) -> Option<Map<String, Value>> {
    let cancelled = m.get("status").and_then(Value::as_str) == Some("cancelled");
    (!cancelled).then(|| event_view(m)).flatten()
}

/// The outcome of a write of a delivery that already wrote (`wrote`) the
/// series or an instance: anything but `Applied` or a `Conflict` (which the engine
/// merges and resends) is `Uncertain`, since an error or a rejection would
/// claim nothing was applied.
fn after_write(
    out: Result<ApplyOutcome, SyncError>,
    wrote: bool,
) -> Result<ApplyOutcome, SyncError> {
    match out {
        Ok(out @ (ApplyOutcome::Applied { .. } | ApplyOutcome::Conflict { .. })) => Ok(out),
        out if !wrote => out,
        _ => {
            tracing::warn!("Google write failed after a part of it was written");
            Ok(ApplyOutcome::Uncertain)
        }
    }
}

/// A series update on its way: the series, the etag it has after our last
/// write of it or of one of its instances, whether anything was written yet
/// and whether instances Google refuses are skipped ([`GoogleProvider::patch_instances`]).
struct Written {
    at: RemoteRef,
    expect: Validator,
    wrote: bool,
    go_on: bool,
}

impl Written {
    /// `None` once `out` applied a write, whose etag is expected from now;
    /// else the outcome of the delivery (`Uncertain` for a write without an
    /// etag).
    fn took(&mut self, out: ApplyOutcome) -> Option<ApplyOutcome> {
        match out {
            ApplyOutcome::Applied {
                validator: Some(v), ..
            } => {
                (self.expect, self.wrote) = (v, true);
                None
            }
            // Written, but nothing that follows can be conditional on it.
            ApplyOutcome::Applied { .. } => Some(ApplyOutcome::Uncertain),
            out => Some(out),
        }
    }
}

/// The stored object from a write response, keyed by `id` or `resourceName`;
/// an occurrence that is an event of its own names its series.
fn stored(kind: EntityKind, body: &[u8]) -> Result<RemoteObject, SyncError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Meta {
        id: Option<String>,
        resource_name: Option<String>,
        etag: Option<String>,
        recurring_event_id: Option<String>,
    }
    let raw: Box<RawValue> =
        serde_json::from_slice(body).map_err(|e| permanent(format!("write response: {e}")))?;
    let meta: Meta =
        serde_json::from_str(raw.get()).map_err(|e| permanent(format!("write response: {e}")))?;
    let key = match kind {
        EntityKind::Contact => meta.resource_name,
        _ => meta.id,
    }
    .ok_or_else(|| permanent("write response without a key"))?;
    let mut object = raw_object(&raw, &key, kind, meta.etag.as_deref());
    object.master = meta.recurring_event_id.map(RemoteKey);
    Ok(object)
}

/// A `2xx` write answer: the stored object, or `Uncertain` when the body does
/// not parse, since Google applied the write and `locate` finds it.
fn applied(kind: EntityKind, body: &[u8]) -> ApplyOutcome {
    match stored(kind, body) {
        Ok(o) => ApplyOutcome::applied(o),
        Err(e) => {
            tracing::warn!(error = %e, "Google write answer unreadable");
            ApplyOutcome::Uncertain
        }
    }
}

impl GoogleProvider {
    /// Sends a write. `None`: the request may have reached Google and its
    /// answer is lost.
    async fn transmit(
        &self,
        cx: &AccountCx,
        req: RequestBuilder,
    ) -> Result<Option<Reply>, SyncError> {
        let resp = match self.dispatch(cx, req).await? {
            Ok(r) => r,
            // Connect, DNS and TLS failures happen before anything is sent.
            Err(e) if e.is_connect() => return Err(SyncError::Transient(e.into())),
            Err(e) => {
                tracing::warn!(error = %e, "Google write answer lost");
                return Ok(None);
            }
        };
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| retry_after(v, cx.clock.now()));
        match resp.bytes().await {
            Ok(body) => Ok(Some(Reply {
                status,
                retry_after,
                body: body.into(),
            })),
            Err(e) => {
                tracing::warn!(error = %e, %status, "Google write answer lost");
                Ok(None)
            }
        }
    }

    /// The object as Google holds it now; `None` when it is gone (a
    /// `cancelled` event included).
    async fn current(
        &self,
        cx: &AccountCx,
        r: RemoteRef,
    ) -> Result<Option<RemoteObject>, SyncError> {
        Ok(self.fetch(cx, &[r]).await?.pop())
    }

    fn request(
        &self,
        method: Method,
        url: Url,
        body: Option<&Map<String, Value>>,
    ) -> RequestBuilder {
        let req = self.http.request(method, url);
        match body {
            Some(b) => req.json(b),
            None => req,
        }
    }
}

/// An answer every operation reads the same way: `401`, `429` and a
/// rate-limit or missing-scope `403` are errors, every `5xx` is uncertain
/// (a gateway may fail after the backend stored the write), anything else is
/// a rejection.
fn common(r: &Reply, kind: EntityKind, what: &str) -> Result<ApplyOutcome, SyncError> {
    if r.status.is_server_error() {
        return Ok(ApplyOutcome::Uncertain);
    }
    match classify(r.status, r.retry_after, &r.body, Some(kind)) {
        e @ (SyncError::Unauthorized
        | SyncError::RateLimited { .. }
        | SyncError::MissingScope { .. }) => Err(e),
        _ => {
            // The status name only: messages may quote personal data.
            let detail = r.rpc_status().unwrap_or_default();
            Ok(ApplyOutcome::rejected(Rejection::Other(format!(
                "Google {what} answered {} {detail}",
                r.status.as_u16()
            ))))
        }
    }
}

fn send_updates(req: &WriteRequest) -> &'static str {
    match req.send_updates {
        SendUpdates::ExternalOnly => "externalOnly",
        _ => "all",
    }
}

#[async_trait::async_trait]
impl ProviderWrite for GoogleProvider {
    async fn apply(&self, cx: &AccountCx, req: &WriteRequest) -> Result<ApplyOutcome, SyncError> {
        let o = op(req)?;
        match o.target {
            Target::Calendar => self.apply_event(cx, req, o.collection).await,
            Target::Tasks(list) => self.apply_task(cx, req, list).await,
            Target::People => self.apply_person(cx, req).await,
        }
    }

    async fn locate(&self, cx: &AccountCx, req: &WriteRequest) -> Result<Located, SyncError> {
        let o = op(req)?;
        let found = |obj: Option<RemoteObject>| obj.map_or(Located::Absent, Located::found);
        match (&req.op, o.target) {
            // shortcut: a series update with instances is located by the series alone, so a lost answer is resent and the resend finds its instances ours (`patch_instances`); locate the instances too if a resend ever costs more than one read each.
            (WriteOp::Update { target, .. } | WriteOp::Delete { target, .. }, _) => {
                Ok(found(self.current(cx, target.clone()).await?))
            }
            (
                WriteOp::Create {
                    collection,
                    client_key,
                    ..
                },
                Target::Calendar,
            ) => {
                let key = RemoteKey(event_id(client_key).ok_or_else(not_reserved)?);
                let r = RemoteRef {
                    collection: collection.clone(),
                    key,
                };
                Ok(found(self.current(cx, r).await?))
            }
            (WriteOp::Create { body, .. }, Target::Tasks(list)) => {
                self.locate_task(cx, o.collection, list, body, req.sent_at)
                    .await
            }
            (WriteOp::Create { client_key, .. }, Target::People) => {
                self.locate_person(cx, client_key, req.sent_at).await
            }
            _ => Err(permanent("unknown write operation")),
        }
    }
}

impl GoogleProvider {
    /// Waits for the account's turn to deliver an entity of `kind`: one
    /// contact at a time per Google user, `None` for the other kinds. Held
    /// from before a write is recorded as sent until its answer, `locate`
    /// included: `locate` takes a lost create for absent some minutes after
    /// `sent_at`, so the time in the queue must not count.
    pub async fn turn(
        &self,
        account: AccountId,
        kind: EntityKind,
    ) -> Result<Option<PeopleTurn>, SyncError> {
        match kind {
            EntityKind::Contact => self.people_locks.turn(account).await.map(Some),
            _ => Ok(None),
        }
    }

    async fn apply_event(
        &self,
        cx: &AccountCx,
        req: &WriteRequest,
        col: &CollectionRef,
    ) -> Result<ApplyOutcome, SyncError> {
        let kind = EntityKind::Event;
        let notify = send_updates(req);
        match &req.op {
            WriteOp::Create {
                client_key, body, ..
            } => {
                let id = event_id(client_key).ok_or_else(not_reserved)?;
                let mut sent = object(body)?;
                sent.insert("id".into(), id.clone().into());
                let mut url = self.url(&["calendars", &col.0, "events"]);
                url.query_pairs_mut().append_pair("sendUpdates", notify);
                let Some(r) = self
                    .transmit(cx, self.request(Method::POST, url, Some(&sent)))
                    .await?
                else {
                    return Ok(ApplyOutcome::Uncertain);
                };
                match r.status.as_u16() {
                    200..=299 => Ok(applied(kind, &r.body)),
                    // The id is taken: our earlier send, someone else's event
                    // (the engine compares), or a tombstone (no live holder).
                    409 => match self
                        .current(
                            cx,
                            RemoteRef {
                                collection: col.clone(),
                                key: RemoteKey(id),
                            },
                        )
                        .await
                    {
                        Ok(Some(now)) => Ok(ApplyOutcome::key_taken(Some(now))),
                        Ok(None) => Ok(ApplyOutcome::rejected(Rejection::RemoteIdCollision)),
                        // The insert was answered 409, so nothing was applied:
                        // `KeyTaken` without content, as DAV's 412 (K1); the engine locates.
                        Err(e) => {
                            tracing::warn!(error = %e, "get after events.insert 409 failed");
                            Ok(ApplyOutcome::key_taken(None))
                        }
                    },
                    404 => Err(SyncError::Rediscover),
                    _ => common(&r, kind, "events.insert"),
                }
            }
            WriteOp::Update {
                target, base, body, ..
            } => {
                let mut new = object(body)?;
                let instances: Vec<Instance> = match new.remove(INSTANCES) {
                    Some(v) => serde_json::from_value(v)
                        .map_err(|e| permanent(format!("{INSTANCES}: {e}")))?,
                    None => Vec::new(),
                };
                let patch = changes(&object(&base.raw)?, &new);
                let at = RemoteRef {
                    collection: col.clone(),
                    key: target.key.clone(),
                };
                // A move of the series (another start or rule) drops its
                // instances at Google and names them anew (measured M1, M3,
                // M5): the series goes first, then every instance is put back,
                // one Google refuses too. Any other edit writes the instances
                // first, so that one refused leaves the series as it is. Each
                // write gives the series and all its instances one new etag
                // (measured E1, E2): the next write is conditional on the etag
                // of our own last one, so whatever changed in between is a
                // conflict, never written over.
                let moves = ["start", "end", "recurrence"]
                    .iter()
                    .any(|k| patch.contains_key(*k));
                let mut series = Written {
                    at,
                    expect: base.validator.clone(),
                    wrote: false,
                    go_on: moves,
                };
                if moves || instances.is_empty() {
                    match self.patch_series(cx, &mut series, &patch, notify).await? {
                        Some(out) => return Ok(out),
                        None if instances.is_empty() => {}
                        None => {
                            if let Some(out) = self
                                .patch_instances(cx, req, &mut series, &instances)
                                .await?
                            {
                                return Ok(out);
                            }
                        }
                    }
                } else {
                    if let Some(out) = self
                        .patch_instances(cx, req, &mut series, &instances)
                        .await?
                    {
                        return Ok(out);
                    }
                    if !patch.is_empty() {
                        if let Some(out) =
                            self.patch_series(cx, &mut series, &patch, notify).await?
                        {
                            return Ok(out);
                        }
                    }
                }
                // The engine reads the series back at the etag of our last
                // write, or keeps it as written where Google lets nothing be
                // read; a resend that found everything ours wrote nothing.
                let wrote = series.wrote.then_some(series.expect);
                Ok(ApplyOutcome::applied_without_body(wrote))
            }
            WriteOp::Delete {
                target, validator, ..
            } => {
                let mut url = self.url(&["calendars", &col.0, "events", &target.key.0]);
                url.query_pairs_mut().append_pair("sendUpdates", notify);
                let req = self
                    .request(Method::DELETE, url, None)
                    .header(IF_MATCH, &validator.0);
                self.finish_delete(cx, req, kind, "events.delete").await
            }
            _ => Err(permanent("unknown write operation")),
        }
    }

    async fn apply_task(
        &self,
        cx: &AccountCx,
        req: &WriteRequest,
        list: &str,
    ) -> Result<ApplyOutcome, SyncError> {
        let kind = EntityKind::Task;
        let url = |rest: &[&str]| {
            let mut s = vec!["lists", list, "tasks"];
            s.extend_from_slice(rest);
            join(&self.config.tasks_base, &s)
        };
        match &req.op {
            WriteOp::Create { body, .. } => {
                let mut sent = object(body)?;
                sent.remove("id");
                let rb = self.request(Method::POST, url(&[]), Some(&sent));
                let Some(r) = self.transmit(cx, rb).await? else {
                    return Ok(ApplyOutcome::Uncertain);
                };
                match r.status.as_u16() {
                    200..=299 => Ok(applied(kind, &r.body)),
                    404 => Err(SyncError::Rediscover),
                    _ => common(&r, kind, "tasks.insert"),
                }
            }
            WriteOp::Update {
                target, base, body, ..
            } => {
                let patch = changes(&object(&base.raw)?, &object(body)?);
                let rb = self
                    .request(Method::PATCH, url(&[&target.key.0]), Some(&patch))
                    .header(IF_MATCH, &base.validator.0);
                self.finish_update(cx, rb, kind, "tasks.patch").await
            }
            WriteOp::Delete {
                target, validator, ..
            } => {
                let rb = self
                    .request(Method::DELETE, url(&[&target.key.0]), None)
                    .header(IF_MATCH, &validator.0);
                self.finish_delete(cx, rb, kind, "tasks.delete").await
            }
            _ => Err(permanent("unknown write operation")),
        }
    }

    async fn apply_person(
        &self,
        cx: &AccountCx,
        req: &WriteRequest,
    ) -> Result<ApplyOutcome, SyncError> {
        let kind = EntityKind::Contact;
        let base = &self.config.people_base;
        match &req.op {
            WriteOp::Create {
                client_key, body, ..
            } => {
                let mut sent = object(body)?;
                sent.remove("resourceName");
                sent.remove("etag");
                let mut data: Vec<Value> = match sent.remove("clientData") {
                    Some(Value::Array(d)) => d,
                    _ => Vec::new(),
                };
                data.retain(|d| d["key"] != PEOPLE_MARKER);
                data.push(serde_json::json!({ "key": PEOPLE_MARKER, "value": client_key.0 }));
                sent.insert("clientData".into(), data.into());
                let mut url = join(base, &["people:createContact"]);
                url.query_pairs_mut()
                    .append_pair("personFields", PERSON_FIELDS);
                let Some(r) = self
                    .transmit(cx, self.request(Method::POST, url, Some(&sent)))
                    .await?
                else {
                    return Ok(ApplyOutcome::Uncertain);
                };
                match r.status.as_u16() {
                    200..=299 => Ok(applied(kind, &r.body)),
                    _ => common(&r, kind, "people.createContact"),
                }
            }
            WriteOp::Update {
                target,
                base: b,
                body,
                ..
            } => {
                let id = person_id(&target.key)?;
                // `updateContact` replaces each masked field whole.
                let new = object(body)?;
                let mut patch: Map<String, Value> = changes(&object(&b.raw)?, &new)
                    .into_iter()
                    .filter(|(k, _)| UPDATABLE.contains(&k.as_str()))
                    .map(|(k, _)| {
                        let v = written(&k, new.get(&k));
                        (k, v)
                    })
                    .collect();
                let fields: Vec<String> = patch.keys().cloned().collect();
                if fields.is_empty() {
                    // Nothing People stores changed; the base stays.
                    return Ok(ApplyOutcome::applied(RemoteObject::new(
                        target.key.clone(),
                        kind,
                        b.validator.clone(),
                        b.raw.clone(),
                    )));
                }
                let mut url = join(base, &["people", &format!("{id}:updateContact")]);
                url.query_pairs_mut()
                    .append_pair("updatePersonFields", &fields.join(","))
                    .append_pair("personFields", PERSON_FIELDS);
                patch.insert("etag".into(), b.validator.0.clone().into());
                let rb = self.request(Method::PATCH, url, Some(&patch));
                let Some(r) = self.transmit(cx, rb).await? else {
                    return Ok(ApplyOutcome::Uncertain);
                };
                match r.status.as_u16() {
                    200..=299 => Ok(applied(kind, &r.body)),
                    // A stale etag (T13: no reasons, only the status).
                    400 if r.rpc_status().as_deref() == Some("FAILED_PRECONDITION") => {
                        Ok(ApplyOutcome::conflict(None))
                    }
                    404 => Ok(ApplyOutcome::conflict(None)),
                    _ => common(&r, kind, "people.updateContact"),
                }
            }
            WriteOp::Delete {
                target, validator, ..
            } => {
                let id = person_id(&target.key)?;
                // `deleteContact` takes no etag: compare first.
                // shortcut: a change between this get and the delete is lost (risk R5), upgrade if People ever takes an etag on delete.
                match self.current(cx, target.clone()).await? {
                    Some(now) if &now.validator == validator => {}
                    now => return Ok(ApplyOutcome::conflict(now)),
                }
                let url = join(base, &["people", &format!("{id}:deleteContact")]);
                let rb = self.request(Method::DELETE, url, None);
                let Some(r) = self.transmit(cx, rb).await? else {
                    return Ok(ApplyOutcome::Uncertain);
                };
                match r.status.as_u16() {
                    200..=299 => Ok(ApplyOutcome::deleted()),
                    404 => Ok(ApplyOutcome::conflict(None)),
                    _ => common(&r, kind, "people.deleteContact"),
                }
            }
            _ => Err(permanent("unknown write operation")),
        }
    }

    /// `events.patch` of the series `s` with `patch`, conditional on the etag
    /// expected of it. `None` once applied (the etag is then expected); else
    /// the outcome of the delivery.
    async fn patch_series(
        &self,
        cx: &AccountCx,
        s: &mut Written,
        patch: &Map<String, Value>,
        notify: &str,
    ) -> Result<Option<ApplyOutcome>, SyncError> {
        let col = &s.at.collection;
        let mut url = self.url(&["calendars", &col.0, "events", &s.at.key.0]);
        url.query_pairs_mut().append_pair("sendUpdates", notify);
        let rb = self
            .request(Method::PATCH, url, Some(patch))
            .header(IF_MATCH, &s.expect.0);
        let out = self
            .finish_update(cx, rb, EntityKind::Event, "events.patch")
            .await;
        Ok(s.took(after_write(out, s.wrote)?))
    }

    /// `events.patch` of each changed occurrence of the series `s`, only
    /// while it is no exception yet: the instance as `events.get` gives it
    /// (Google has one for every occurrence, changed or not) must still be
    /// the unchanged occurrence, or already ours (a resend). Anything else is
    /// never written over ([`Self::instance_conflict`]). The `If-Match` is
    /// the instance read's etag. A refusal names the occurrence; where the
    /// series moved ([`Written::go_on`]) the others are written all the same
    /// and the first refusal is the outcome. `None` once all are applied;
    /// else the outcome of the delivery.
    async fn patch_instances(
        &self,
        cx: &AccountCx,
        req: &WriteRequest,
        s: &mut Written,
        instances: &[Instance],
    ) -> Result<Option<ApplyOutcome>, SyncError> {
        let col = s.at.collection.clone();
        let mut refused = None;
        let first = !s.wrote;
        for i in instances.iter().filter(|i| !i.patch(first).is_empty()) {
            let at = RemoteRef {
                collection: col.clone(),
                key: RemoteKey(format!("{}_{}", s.at.key.0, i.id)),
            };
            let now = match self.current(cx, at.clone()).await {
                Ok(now) => now,
                Err(e) => return after_write(Err(e), s.wrote).map(Some),
            };
            let seen = i.seen(now.as_ref(), first);
            if seen == Seen::Ours {
                continue;
            }
            let out = match (&now, seen) {
                (Some(now), Seen::Unchanged) => {
                    let mut url = self.url(&["calendars", &col.0, "events", &at.key.0]);
                    url.query_pairs_mut()
                        .append_pair("sendUpdates", send_updates(req));
                    let rb = self
                        .request(Method::PATCH, url, Some(i.patch(first)))
                        .header(IF_MATCH, &now.validator.0);
                    let mut out = self
                        .finish_update(cx, rb, EntityKind::Event, "events.patch")
                        .await;
                    if matches!(out, Ok(ApplyOutcome::Conflict { .. })) {
                        // It changed since the read above.
                        out = match self.current(cx, at).await {
                            Ok(now) if i.seen(now.as_ref(), first) == Seen::Changed => {
                                self.instance_conflict(cx, s, i, now).await
                            }
                            Ok(_) => out,
                            Err(e) => Err(e),
                        };
                    }
                    out.map(|out| i.named(out))
                }
                _ => self.instance_conflict(cx, s, i, now).await,
            };
            match out? {
                out @ ApplyOutcome::Rejected { .. } if s.go_on => {
                    refused.get_or_insert(out);
                }
                out => {
                    if let Some(out) = s.took(after_write(Ok(out), s.wrote)?) {
                        return Ok(Some(out));
                    }
                }
            }
        }
        refused.map(|out| after_write(Ok(out), s.wrote)).transpose()
    }

    /// The outcome for the occurrence `i` that Google holds as `now`, neither
    /// unchanged nor ours: a `Conflict` with the series when that moved past
    /// the etag of our last write of it (the merge computes the occurrence
    /// anew over the series as it is), else with the
    /// occurrence's own event, under its own key (someone changed or
    /// cancelled it: the engine takes it over from the series). `Rejected`
    /// when Google has no such occurrence.
    async fn instance_conflict(
        &self,
        cx: &AccountCx,
        s: &Written,
        i: &Instance,
        now: Option<RemoteObject>,
    ) -> Result<ApplyOutcome, SyncError> {
        Ok(match self.current(cx, s.at.clone()).await? {
            Some(series) if series.validator == s.expect => match now {
                Some(now) => ApplyOutcome::conflict(Some(now)),
                None => i.named(ApplyOutcome::rejected(Rejection::Other(
                    "Google has no such occurrence".into(),
                ))),
            },
            series => ApplyOutcome::conflict(series),
        })
    }

    /// Calendar and Tasks `patch` with `If-Match`.
    async fn finish_update(
        &self,
        cx: &AccountCx,
        rb: RequestBuilder,
        kind: EntityKind,
        what: &str,
    ) -> Result<ApplyOutcome, SyncError> {
        let Some(r) = self.transmit(cx, rb).await? else {
            return Ok(ApplyOutcome::Uncertain);
        };
        match r.status.as_u16() {
            200..=299 => Ok(applied(kind, &r.body)),
            404 | 410 | 412 => Ok(ApplyOutcome::conflict(None)),
            _ => common(&r, kind, what),
        }
    }

    /// Calendar and Tasks `delete` with `If-Match`.
    async fn finish_delete(
        &self,
        cx: &AccountCx,
        rb: RequestBuilder,
        kind: EntityKind,
        what: &str,
    ) -> Result<ApplyOutcome, SyncError> {
        let Some(r) = self.transmit(cx, rb).await? else {
            return Ok(ApplyOutcome::Uncertain);
        };
        match r.status.as_u16() {
            200..=299 => Ok(ApplyOutcome::deleted()),
            404 | 410 | 412 => Ok(ApplyOutcome::conflict(None)),
            _ => common(&r, kind, what),
        }
    }

    /// Tasks with the sent content, changed from `sent_at` on.
    async fn locate_task(
        &self,
        cx: &AccountCx,
        col: &CollectionRef,
        list: &str,
        sent: &Raw,
        sent_at: Timestamp,
    ) -> Result<Located, SyncError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            items: Vec<Box<RawValue>>,
            next_page_token: Option<String>,
        }
        #[derive(Deserialize)]
        struct Meta {
            id: String,
            etag: Option<String>,
        }
        let since = (sent_at - SKEW).to_string();
        let mut hits = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut url = join(&self.config.tasks_base, &["lists", list, "tasks"]);
            {
                let mut p = url.query_pairs_mut();
                p.append_pair("maxResults", "100");
                p.append_pair("showCompleted", "true");
                p.append_pair("showHidden", "true");
                p.append_pair("showAssigned", "true");
                p.append_pair("updatedMin", &since);
                if let Some(t) = &page {
                    p.append_pair("pageToken", t);
                }
            }
            let resp = self.send(cx, self.http.get(url)).await?;
            if !resp.status().is_success() {
                return Err(list_error(resp, cx.clock.now()).await);
            }
            let resp: Page = serde_json::from_slice(&body(resp).await?)
                .map_err(|e| permanent(format!("tasks.list: {e}")))?;
            for item in resp.items {
                let raw = Raw {
                    media_type: sent.media_type,
                    body: item.get().as_bytes().to_vec(),
                };
                if same_task(&raw, sent) {
                    let m: Meta = serde_json::from_str(item.get())
                        .map_err(|e| permanent(format!("task: {e}")))?;
                    hits.push(raw_object(
                        &item,
                        &m.id,
                        EntityKind::Task,
                        m.etag.as_deref(),
                    ));
                }
            }
            match resp.next_page_token {
                Some(next) => page = Some(next),
                None => break,
            }
        }
        Ok(match hits.len() {
            0 => Located::Absent,
            1 => Located::found(hits.remove(0)),
            _ => Located::ambiguous(
                hits.into_iter()
                    .map(|o| RemoteRef {
                        collection: col.clone(),
                        key: o.key,
                    })
                    .collect(),
            ),
        })
    }

    /// The contact with our `clientData` marker.
    async fn locate_person(
        &self,
        cx: &AccountCx,
        key: &RemoteKey,
        sent_at: Timestamp,
    ) -> Result<Located, SyncError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            connections: Vec<Box<RawValue>>,
            next_page_token: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Meta {
            resource_name: String,
            etag: Option<String>,
            #[serde(default)]
            client_data: Vec<Data>,
        }
        #[derive(Deserialize)]
        struct Data {
            key: Option<String>,
            value: Option<String>,
        }
        let mut hits = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut url = join(&self.config.people_base, &["people", "me", "connections"]);
            {
                let mut p = url.query_pairs_mut();
                p.append_pair("personFields", PERSON_FIELDS);
                p.append_pair("pageSize", "1000");
                if let Some(t) = &page {
                    p.append_pair("pageToken", t);
                }
            }
            let body = self
                .call(cx, self.http.get(url), Some(EntityKind::Contact))
                .await?;
            let resp: Page = serde_json::from_slice(&body)
                .map_err(|e| permanent(format!("people.connections.list: {e}")))?;
            for item in resp.connections {
                let m: Meta = serde_json::from_str(item.get())
                    .map_err(|e| permanent(format!("person: {e}")))?;
                let ours = m.client_data.iter().any(|d| {
                    d.key.as_deref() == Some(PEOPLE_MARKER) && d.value.as_deref() == Some(&key.0)
                });
                if ours {
                    hits.push(raw_object(
                        &item,
                        &m.resource_name,
                        EntityKind::Contact,
                        m.etag.as_deref(),
                    ));
                }
            }
            match resp.next_page_token {
                Some(next) => page = Some(next),
                None => break,
            }
        }
        Ok(match hits.len() {
            0 if cx.clock.now() < sent_at + PEOPLE_DELAY => Located::NotVisibleYet,
            0 => Located::Absent,
            1 => Located::found(hits.remove(0)),
            _ => Located::ambiguous(
                hits.into_iter()
                    .map(|o| RemoteRef {
                        collection: CollectionRef(crate::people::COLLECTION.into()),
                        key: o.key,
                    })
                    .collect(),
            ),
        })
    }
}

/// `c123` of `people/c123`.
fn person_id(key: &RemoteKey) -> Result<&str, SyncError> {
    key.0
        .strip_prefix("people/")
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| permanent("not a person resource name"))
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    /// Without it the answer to a write of a changed occurrence takes the
    /// event out of its series, which then shows the occurrence too.
    #[test]
    fn a_written_occurrence_keeps_its_series() {
        let body = br#"{"id":"m_20261109T080000Z","etag":"\"2\"","recurringEventId":"m"}"#;
        let o = stored(EntityKind::Event, body).unwrap();
        assert_eq!(o.master, Some(RemoteKey("m".into())));
        let o = stored(EntityKind::Event, br#"{"id":"m"}"#).unwrap();
        assert_eq!(o.master, None);
    }

    /// One tenant has a queue of writes: the user's other tenant goes after
    /// the one that is out, not after the queue.
    #[test]
    fn a_waiting_tenant_gets_its_turn_while_the_other_keeps_writing() {
        // With one thread, a lookup is done when a task given after it is.
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        rt.block_on(turns_alternate());
    }

    async fn turns_alternate() {
        let locks = PeopleLocks::new(Arc::new(|_| Ok("ada".into())));
        let (busy, other) = (AccountId::from_u128(1), AccountId::from_u128(2));

        let first = locks.turn(busy).await.unwrap();
        let mut second = Box::pin(locks.turn(busy));
        let mut waiting = Box::pin(locks.turn(other));
        // Each is as far as it gets before the next one asks.
        for turn in [&mut second, &mut waiting] {
            assert!(turn.as_mut().now_or_never().is_none());
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert!(turn.as_mut().now_or_never().is_none());
        }

        drop(first);
        let turn = tokio::select! {
            biased;
            _ = &mut second => panic!("jumped the queue"),
            t = &mut waiting => t.unwrap(),
        };
        assert!(second.as_mut().now_or_never().is_none(), "two at once");
        drop(turn);
        drop(second.await.unwrap());

        // Only the locks in use are kept.
        let _third = locks.turn(other).await.unwrap();
        assert_eq!(locks.accounts.lock().unwrap().len(), 1);
        assert_eq!(locks.users.lock().unwrap().len(), 1);
    }

    #[test]
    fn event_id_is_the_reserved_key_and_nothing_else() {
        let key = RemoteKey("lrdmrik4ft7ji83vvvmkgfhc3k".into());
        assert_eq!(event_id(&key), Some(key.0.clone()));
        for bad in [
            "k1",
            "lrdmrik4ft7ji83vvvmkgfhc3",
            "LRDMRIK4FT7JI83VVVMKGFHC3K",
        ] {
            assert_eq!(event_id(&RemoteKey(bad.into())), None, "{bad}");
        }
    }

    #[test]
    fn changes_lists_new_and_removed_fields() {
        let old = serde_json::json!({ "a": 1, "b": 2, "c": 3, "s": { "date": "x", "k": 1 } });
        let new = serde_json::json!({ "a": 1, "b": 5, "d": 4, "s": { "dateTime": "y", "k": 1 } });
        let got = changes(old.as_object().unwrap(), new.as_object().unwrap());
        let want = serde_json::json!({
            "b": 5, "c": null, "d": 4, "s": { "date": null, "dateTime": "y" }
        });
        assert_eq!(Value::Object(got), want);
    }
}
