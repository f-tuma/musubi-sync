//! The adapter contract v0.2: writing (docs/plan/phase3.md, chapter 6).
//!
//! Writing is additive to the read contract of [`crate::provider`]: an adapter
//! that writes implements [`ProviderWrite`] and returns it from
//! [`crate::provider::Provider::writer`]; a codec that writes implements
//! [`CodecWrite`] for the kinds of [`KindWrite`]. Neither [`crate::kind::Kind`]
//! nor [`crate::provider::Codec`] changes, so a v0 adapter compiles unchanged
//! and reads as before (`crates/musubi-testkit/tests/contract_additive.rs`).
//!
//! Who calls what:
//!
//! - The delivery worker of the engine calls [`ProviderWrite::apply`] once per
//!   delivery, after the `Sent` record is durable, and [`ProviderWrite::locate`]
//!   instead of a second `apply` whenever the outcome of an earlier send is
//!   unknown ([`ApplyOutcome::Uncertain`], [`ApplyOutcome::KeyTaken`], or a
//!   delivery still `sent` after a restart).
//! - The engine calls [`CodecWrite::project`], [`CodecWrite::lift`] and
//!   [`CodecWrite::encode`] on CPU workers to build the body of a delivery and
//!   to merge a conflicting remote change three ways.
//!
//! Room to grow: public structs and enums are `#[non_exhaustive]` like those
//! of [`crate::provider`], and so is every enum variant that carries data, so
//! a new field in a variant is additive too. Adapters build such variants with
//! the constructors ([`ApplyOutcome::applied`], [`Located::found`],
//! [`WriteOp::create`], …) and match them with `..`. The patch newtypes are
//! not non-exhaustive.

use std::fmt;

use async_trait::async_trait;
use jiff::Timestamp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::SyncError;
use crate::event::PatchObject;
use crate::kind::{Contact, EntityKind, Event, Kind, Task};
use crate::provider::{AccountCx, Codec, Provider};
// contract v0.2: begin
use crate::provider::RemoteCollection;
// contract v0.2: end
use crate::remote::{CollectionRef, Raw, RemoteKey, RemoteObject, RemoteRef, Validator};

/// Write side of a provider adapter, reached through
/// [`crate::provider::Provider::writer`]. One instance serves all accounts.
#[async_trait]
pub trait ProviderWrite: Provider {
    /// Sends one write to the provider.
    ///
    /// Updates and deletes are conditional on the stored validator where
    /// the kind supports it
    /// ([`crate::capability::KindCapabilities::conditional_update`] and
    /// `conditional_delete`); a create uses the client key as the remote id
    /// where the kind allows one ([`crate::capability::KindCapabilities::client_id`])
    /// and otherwise marks the object with it so that `locate` finds it.
    ///
    /// Once the request has been sent, a lost or failed reply (timeout,
    /// connection reset, any `5xx`) is `Ok(ApplyOutcome::Uncertain)`, never an
    /// error: the provider may have applied the write. An error means the
    /// provider certainly did not apply it, because the request never left or
    /// the provider refused it with a definite status; the engine never
    /// records a second `Sent` for it (docs/plan/phase3.md 5.2):
    ///
    /// - `RateLimited`: retried through the account's limiter.
    /// - `Transient`: only for failures before the request was sent
    ///   (connect, DNS, TLS); retried with back-off.
    /// - `Unauthorized`: the engine refreshes the token and retries once, as
    ///   for reads; a second one counts as `ReauthRequired`.
    /// - `ReauthRequired`: the delivery fails with `reauth_required` and the
    ///   account requires sign-in; signing in again resumes it.
    /// - `MissingScope`: the delivery fails with `missing_scope` and the
    ///   account reports the scope missing; a new consent resumes it.
    /// - `Rediscover`: the target collection is gone; the engine rediscovers
    ///   the account and the delivery fails if the collection stays gone.
    /// - `Permanent` (and any other variant): the delivery fails, like
    ///   [`ApplyOutcome::Rejected`] with [`Rejection::Other`].
    async fn apply(&self, cx: &AccountCx, req: &WriteRequest) -> Result<ApplyOutcome, SyncError>;

    /// Finds out whether an earlier `apply` of `req` took effect, without
    /// writing anything: the object at the derived remote id, a marker or a
    /// content match from `req.sent_at` on (docs/plan/phase3.md, chapter 5.3).
    /// The engine compares a found object with what it sent; the adapter does
    /// not decide whether the content matches unless it searched by content.
    ///
    /// The adapter owns its provider's visibility delay: while a write from
    /// `req.sent_at` may still be missing from the listing it searches
    /// (People: up to 10 minutes), a miss is [`Located::NotVisibleYet`], and
    /// only after that delay [`Located::Absent`]. The engine owns the retry:
    /// it calls `locate` again with back-off while the answer is
    /// `NotVisibleYet` and never sends in the meantime.
    ///
    /// Errors mean the answer is unknown and nothing was written. Since the
    /// earlier write may have taken effect, an error never fails or reverts
    /// the delivery: it stays `sent` (or `uncertain`, where the application
    /// decides) and the engine calls `locate` again, never `apply` — after
    /// back-off for `RateLimited` and `Transient`, after a token refresh for
    /// `Unauthorized`, and after the user signs in again or consents for
    /// `ReauthRequired` and `MissingScope`.
    async fn locate(&self, cx: &AccountCx, req: &WriteRequest) -> Result<Located, SyncError>;

    // contract v0.2: begin
    /// Creates, renames, recolours or deletes a whole collection. An adapter answers
    /// [`CollectionOutcome::Unsupported`] (the default) for what its
    /// [`crate::capability::KindCapabilities::collections`] does not list, and
    /// then sent nothing.
    ///
    /// Errors mean what they mean for [`ProviderWrite::apply`]: the provider
    /// certainly did not carry the operation out. A lost reply is
    /// `Ok(CollectionOutcome::Uncertain)`. After it the engine reads the list of
    /// collections ([`Provider::discover`]) and never sends a create again:
    /// discovery is the `locate` of collections.
    async fn collection(
        &self,
        cx: &AccountCx,
        op: &CollectionOp,
    ) -> Result<CollectionOutcome, SyncError> {
        let _ = (cx, op);
        Ok(CollectionOutcome::Unsupported)
    }
    // contract v0.2: end
}

// contract v0.2: begin
/// An operation of [`ProviderWrite::collection`]. Build it with
/// [`CollectionOp::create`], [`CollectionOp::rename`],
/// [`CollectionOp::recolor`] or [`CollectionOp::delete`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CollectionOp {
    /// A new, empty collection.
    #[non_exhaustive]
    Create {
        /// Its main kind, as in [`crate::provider::RemoteCollection::kind`].
        kind: EntityKind,
        /// Display name.
        name: String,
        /// Colour, as in [`RemoteCollection::color`]; `None` leaves it to the
        /// provider.
        color: Option<String>,
        /// Client key: the name of the new resource where the client chooses
        /// it (DAV), so that discovery after a lost reply finds it by key.
        client_key: RemoteKey,
    },
    /// A new display name of an existing collection.
    #[non_exhaustive]
    Rename {
        /// The collection.
        target: CollectionRef,
        /// Its new display name.
        name: String,
    },
    /// A new colour of an existing collection.
    #[non_exhaustive]
    Recolor {
        /// The collection.
        target: CollectionRef,
        /// Its new colour, as in [`RemoteCollection::color`].
        color: String,
    },
    /// Deletion of a collection with everything in it.
    #[non_exhaustive]
    Delete {
        /// The collection.
        target: CollectionRef,
    },
}

impl CollectionOp {
    /// Creates a collection of `kind` called `name` in `color` under
    /// `client_key`.
    pub fn create(
        kind: EntityKind,
        name: impl Into<String>,
        color: Option<String>,
        client_key: RemoteKey,
    ) -> Self {
        CollectionOp::Create {
            kind,
            name: name.into(),
            color,
            client_key,
        }
    }

    /// Calls `target` `name`.
    pub fn rename(target: CollectionRef, name: impl Into<String>) -> Self {
        CollectionOp::Rename {
            target,
            name: name.into(),
        }
    }

    /// Shows `target` in `color`.
    pub fn recolor(target: CollectionRef, color: impl Into<String>) -> Self {
        CollectionOp::Recolor {
            target,
            color: color.into(),
        }
    }

    /// Deletes `target` and everything in it.
    pub fn delete(target: CollectionRef) -> Self {
        CollectionOp::Delete { target }
    }
}

/// Result of [`ProviderWrite::collection`]. Build the variants with data
/// through the constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CollectionOutcome {
    /// The provider carried the operation out.
    #[non_exhaustive]
    Applied {
        /// The collection as the provider now lists it; `None` after a delete.
        collection: Option<RemoteCollection>,
    },
    /// The provider refused the operation for good.
    #[non_exhaustive]
    Rejected {
        /// Why.
        rejection: Rejection,
    },
    /// The request may have reached the provider and its reply is lost.
    Uncertain,
    /// The adapter does not carry this operation out; nothing was sent.
    Unsupported,
}

impl CollectionOutcome {
    /// Carried out; the collection is now `collection`.
    pub fn applied(collection: RemoteCollection) -> Self {
        CollectionOutcome::Applied {
            collection: Some(collection),
        }
    }

    /// Carried out delete.
    pub fn deleted() -> Self {
        CollectionOutcome::Applied { collection: None }
    }

    /// Refused for good.
    pub fn rejected(rejection: Rejection) -> Self {
        CollectionOutcome::Rejected { rejection }
    }
}
// contract v0.2: end

/// One write to one placement. Non-exhaustive: build it with [`WriteRequest::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteRequest {
    /// Kind of the object written; it decides the endpoint (Google Calendar,
    /// Tasks, People) or the media type (DAV).
    pub kind: EntityKind,
    /// What to write.
    pub op: WriteOp,
    /// When the engine recorded `Sent` for this delivery. `locate` searches
    /// changes from this instant on (Google Tasks `updatedMin`).
    pub sent_at: Timestamp,
    /// Whom the provider notifies of an event change with attendees, chosen
    /// per mutation (docs/plan/phase3.md 5.5). Adapters whose provider does
    /// not send invitations on request (DAV: the server schedules) ignore it.
    pub send_updates: SendUpdates,
}

impl WriteRequest {
    /// A request for `op` on an object of `kind`, sent at `sent_at`, that
    /// notifies all attendees.
    pub fn new(kind: EntityKind, op: WriteOp, sent_at: Timestamp) -> Self {
        WriteRequest {
            kind,
            op,
            sent_at,
            send_updates: SendUpdates::All,
        }
    }
}

/// Whom the provider notifies of a change of an event with attendees (Google
/// `sendUpdates`). There is no "nobody": the engine never writes an event
/// with attendees silently (docs/plan/phase3.md 5.5, O5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SendUpdates {
    /// Every attendee (Google `all`).
    #[default]
    All,
    /// Attendees outside the provider's own calendar system (Google
    /// `externalOnly`).
    ExternalOnly,
}

/// The operation of a [`WriteRequest`] with its target and body. Build it
/// with [`WriteOp::create`], [`WriteOp::update`] or [`WriteOp::delete`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteOp {
    /// A new object in `collection`.
    #[non_exhaustive]
    Create {
        /// Target collection.
        collection: CollectionRef,
        /// Client key derived from the placement id: the remote id where the
        /// provider takes one (Google Calendar, DAV resource name), otherwise
        /// the marker `locate` searches by (People `clientData`).
        client_key: RemoteKey,
        /// The encoded object ([`CodecWrite::encode`] without a base).
        body: Raw,
    },
    /// A new version of an existing object.
    #[non_exhaustive]
    Update {
        /// The object.
        target: RemoteRef,
        /// The state the body was encoded over.
        base: WriteBase,
        /// The encoded object ([`CodecWrite::encode`] over `base.raw`).
        body: Raw,
    },
    /// Deletion of an existing object.
    #[non_exhaustive]
    Delete {
        /// The object.
        target: RemoteRef,
        /// Stored validator of the object, sent in `If-Match` unless it is
        /// synthetic ([`Validator`] with the `musubi:` prefix).
        validator: Validator,
    },
}

impl WriteOp {
    /// Creates `body` in `collection` under `client_key`.
    pub fn create(collection: CollectionRef, client_key: RemoteKey, body: Raw) -> Self {
        WriteOp::Create {
            collection,
            client_key,
            body,
        }
    }

    /// Replaces `target`, last seen as `base`, by `body`.
    pub fn update(target: RemoteRef, base: WriteBase, body: Raw) -> Self {
        WriteOp::Update { target, base, body }
    }

    /// Deletes `target`, last seen with `validator`.
    pub fn delete(target: RemoteRef, validator: Validator) -> Self {
        WriteOp::Delete { target, validator }
    }
}

/// The last stored state of an updated object: what a conditional update
/// sends back and what a partial update is computed against. Non-exhaustive:
/// build it with [`WriteBase::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteBase {
    /// Stored validator, sent in `If-Match` unless it is synthetic
    /// ([`Validator`] with the `musubi:` prefix).
    pub validator: Validator,
    /// Stored raw content, so that adapters can send only changed fields
    /// (Google `events.patch`, People `updatePersonFields`).
    pub raw: Raw,
}

impl WriteBase {
    /// A base with this validator and stored raw content.
    pub fn new(validator: Validator, raw: Raw) -> Self {
        WriteBase { validator, raw }
    }
}

/// Result of [`ProviderWrite::apply`]. Build the variants with data through
/// the constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApplyOutcome {
    /// The provider applied the write.
    #[non_exhaustive]
    Applied {
        /// The object as the provider now stores it, with its new validator
        /// and, for a create, the key the provider assigned. `None` after a
        /// delete, or when the response carried no body.
        object: Option<RemoteObject>,
        /// The validator the provider returned for our write (DAV `ETag` of
        /// a `PUT` without a body); `None` after a delete. With `refetch`, the
        /// engine compares it with the fetched object's validator: a
        /// different one is a concurrent change, not our write.
        validator: Option<Validator>,
        /// The engine fetches the object ([`crate::provider::Provider::fetch`])
        /// before it stores it: the response carried no body, or the provider
        /// may have rewritten it (iCloud).
        refetch: bool,
    },
    /// An update or delete met a different version than the stored validator (`412`;
    /// People `400 failedPrecondition`), or its target no longer exists. The
    /// engine merges three ways and sends again (docs/plan/phase3.md 5.2).
    #[non_exhaustive]
    Conflict {
        /// The current object if the response carried it; otherwise the
        /// engine fetches it, and an absent object means it was deleted.
        current: Option<RemoteObject>,
    },
    /// A create found its client key already taken (Google `409` on
    /// `insert`): possibly our own earlier send. Not a merge: the engine calls
    /// [`ProviderWrite::locate`] and compares the content with what it sent;
    /// a match is our write, anything else fails the delivery with
    /// [`Rejection::RemoteIdCollision`] (docs/plan/phase3.md 5.3).
    #[non_exhaustive]
    KeyTaken {
        /// The object under the key if the response carried it.
        current: Option<RemoteObject>,
    },
    /// The provider refused the write for good (`400`, `403`): repeating it
    /// cannot succeed. The delivery fails.
    #[non_exhaustive]
    Rejected {
        /// Why.
        rejection: Rejection,
    },
    /// The request may have reached the provider and its reply is lost
    /// (timeout after sending, connection reset). The engine calls
    /// [`ProviderWrite::locate`], never `apply` again directly.
    Uncertain,
}

impl ApplyOutcome {
    /// Applied, with the stored object from the response.
    pub fn applied(object: RemoteObject) -> Self {
        ApplyOutcome::Applied {
            validator: Some(object.validator.clone()),
            object: Some(object),
            refetch: false,
        }
    }

    /// Applied, without a body in the response: the engine fetches the
    /// object and compares its validator with `validator`.
    pub fn applied_without_body(validator: Option<Validator>) -> Self {
        ApplyOutcome::Applied {
            object: None,
            validator,
            refetch: true,
        }
    }

    /// Applied delete.
    pub fn deleted() -> Self {
        ApplyOutcome::Applied {
            object: None,
            validator: None,
            refetch: false,
        }
    }

    /// Conflict of an update or delete with `current`.
    pub fn conflict(current: Option<RemoteObject>) -> Self {
        ApplyOutcome::Conflict { current }
    }

    /// A create whose client key holds `current`.
    pub fn key_taken(current: Option<RemoteObject>) -> Self {
        ApplyOutcome::KeyTaken { current }
    }

    /// Refused for good.
    pub fn rejected(rejection: Rejection) -> Self {
        ApplyOutcome::Rejected { rejection }
    }
}

/// Why the provider refused a write for good. The engine maps each kind to
/// the reason of the failed delivery.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Rejection {
    /// The client-chosen remote id belongs to a different object (Google
    /// Calendar id collision, O4): `remote_id_collision`.
    RemoteIdCollision,
    /// Any other refusal, with a short detail for the delivery state and
    /// logs; no personal data.
    Other(String),
}

/// Result of [`ProviderWrite::locate`]. Its meaning depends on the operation
/// of the request:
///
/// | | create | update | delete |
/// | --- | --- | --- | --- |
/// | `Found` | the object at the client key or with its marker: the engine compares content; a match means the create took effect | the target: its validator and projection tell whether the update took effect | the target still exists: the delete did not take effect |
/// | `Absent` | the create did not take effect; sending again is safe | the target is gone: deleted concurrently | the delete took effect |
/// | `Ambiguous` | several candidates (Google Tasks content match): the application decides | — | — |
/// | `NotVisibleYet` | the provider may not list the object yet: ask again later | as for create | as for create |
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Located {
    /// Exactly one object matches the request.
    #[non_exhaustive]
    Found {
        /// The object.
        object: RemoteObject,
    },
    /// No object matches, and the provider would list it by now.
    Absent,
    /// Several objects match. The engine never picks one; the application
    /// resolves it.
    #[non_exhaustive]
    Ambiguous {
        /// The matching objects.
        candidates: Vec<RemoteRef>,
    },
    /// No object matches yet, but a write from `sent_at` may still be missing
    /// from what the adapter searched (People listing delay). The engine
    /// calls `locate` again later.
    NotVisibleYet,
}

impl Located {
    /// One match.
    pub fn found(object: RemoteObject) -> Self {
        Located::Found { object }
    }

    /// Several matches.
    pub fn ambiguous(candidates: Vec<RemoteRef>) -> Self {
        Located::Ambiguous { candidates }
    }
}

/// A kind that can be written: [`Kind`] with the type of its patches.
///
/// Separate from `Kind`, whose implementors need no patch type. Contact
/// groups are not writable in phase 3.
pub trait KindWrite: Kind {
    /// A change of the canonical document of this kind. Stored as canonical
    /// JSON (its `serde_json` text) in the outbox and the accept log.
    type Patch: Serialize
        + DeserializeOwned
        + Clone
        + fmt::Debug
        + Default
        + PartialEq
        + Send
        + Sync
        + 'static;
}

impl KindWrite for Event {
    type Patch = EventPatch;
}

impl KindWrite for Task {
    type Patch = TaskPatch;
}

impl KindWrite for Contact {
    type Patch = ContactPatch;
}

/// A change of a [`crate::event::CalendarEvent`]: JSON pointers into its
/// serde form mapped to new values, `null` removing one (JSCalendar
/// `PatchObject`, RFC 8984 section 1.4.9). A change of one occurrence points
/// into `recurrenceOverrides/<recurrence id>`; empty means no change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventPatch(pub PatchObject);

/// A change of a [`crate::task::CalendarTask`], in the form of [`EventPatch`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskPatch(pub PatchObject);

/// A change of a [`crate::contact::ContactCard`], in the form of [`EventPatch`]
/// (JSContact `PatchObject`, RFC 9553 section 1.5.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContactPatch(pub PatchObject);

/// Encoding of patches into raw content of kind `K`, and the views the
/// three-way merge needs.
///
/// Pure like [`Codec`]: no I/O, no clock, no panics on any input. Never
/// re-serialises a whole parsed object: the raw layer stays the source of
/// truth and only the patched fields change (docs/plan/phase3.md, chapter 7).
pub trait CodecWrite<K: KindWrite>: Codec<K> {
    /// Applies `patch` to `base`, the last raw state of the item, or composes
    /// a new object from `patch` alone when `base` is `None` (a create; the
    /// patch then carries the whole document including its `uid`).
    /// `Unsupported` when the result would lose or misplace a field.
    fn encode(base: Option<&Raw>, patch: &K::Patch) -> Result<Raw, Unsupported>;

    /// The part of `canonical` this provider can store. Its hash is the
    /// placement's delivered hash, the base of the three-way merge.
    fn project(canonical: &K::Canonical) -> K::Canonical;

    /// The remote change from `base` (the delivered projection) to `current`
    /// as a patch: empty when only the validator changed (iCloud rewrites a
    /// body after `PUT`). `Unsupported` when `current` has no canonical view.
    fn lift(base: &K::Canonical, current: &Raw) -> Result<K::Patch, Unsupported>;

    // contract v0.2: begin
    /// [`CodecWrite::lift`] for an entity that is richer than this provider
    /// can store: the remote change from `base`, the canonical view of the
    /// object's previous state here, to `current` as a patch for `entity`. The
    /// patch keeps, in every member it sets, the part this provider cannot
    /// store: a task due on 12 November at 15:00 whose date Google Tasks moves
    /// to the 14th is due on the 14th at 15:00.
    ///
    /// For every input:
    ///
    /// 1. when `lift(base, current)` is empty, so is the result;
    /// 2. after the patch, `project(entity)` equals `project` of the decoded
    ///    `current` in every member the patch names;
    /// 3. a member that `project(entity)` drops is not in the patch;
    /// 4. when `project(entity) == entity`, the result equals `lift`;
    /// 5. in every member the patch names, the part `project` drops is after
    ///    the patch what it was in `entity`.
    ///
    /// The default is `lift`. It keeps the first four laws; a codec whose
    /// `project` drops a part of a member overrides it for the fifth.
    fn lift_onto(
        entity: &K::Canonical,
        base: &K::Canonical,
        current: &Raw,
    ) -> Result<K::Patch, Unsupported> {
        let _ = entity;
        Self::lift(base, current)
    }

    /// The entity marker `raw` carries, if any: an opaque string of at most 64
    /// characters of `[A-Za-z0-9_-]` that the engine puts into a hidden field
    /// of every placement of an entity that lives in several places.
    /// [`Codec::decode`] never shows it.
    fn marker(raw: &Raw) -> Option<String> {
        let _ = raw;
        None
    }

    /// `raw` with the marker set (`Some`) or removed (`None`) and nothing else
    /// changed: what [`Codec::decode`] returns stays, and so does every other
    /// byte of an iCalendar or vCard body. `Unsupported` (the default) when
    /// this kind has no hidden field; the link then lives only in the store.
    fn mark(raw: &Raw, marker: Option<&str>) -> Result<Raw, Unsupported> {
        let _ = (raw, marker);
        Err(Unsupported::new("no marker field"))
    }
    // contract v0.2: end
}

/// A patch the target cannot carry without losing a field. The API refuses
/// such a mutation before accepting it (`unsupported_field`).
/// Non-exhaustive: build it with [`Unsupported::new`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported: {reason}")]
#[non_exhaustive]
pub struct Unsupported {
    /// JSON pointers of the patch fields that cannot be stored; empty when the
    /// whole patch is refused.
    pub fields: Vec<String>,
    /// Short reason for the API and logs.
    pub reason: String,
}

impl Unsupported {
    /// A refusal of the whole patch.
    pub fn new(reason: impl Into<String>) -> Self {
        Unsupported {
            fields: Vec::new(),
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_is_a_json_object_of_pointers() {
        let p: EventPatch =
            serde_json::from_str(r#"{"title":"Lunch","recurrenceOverrides/2026-12-01T09:00:00/excluded":true,"description":null}"#)
                .unwrap();
        assert_eq!(p.0.len(), 3);
        // Keys are sorted, so the stored text of equal patches is equal.
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"description":null,"recurrenceOverrides/2026-12-01T09:00:00/excluded":true,"title":"Lunch"}"#
        );
        assert_eq!(EventPatch::default(), serde_json::from_str("{}").unwrap());
    }
}
