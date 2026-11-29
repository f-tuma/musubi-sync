//! The adapter contract v0.1: writing (docs/plan/phase3.md, chapter 6).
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
//!   unknown ([`ApplyOutcome::Uncertain`], or a delivery still `sent` after a
//!   restart).
//! - The engine calls [`CodecWrite::project`], [`CodecWrite::lift`] and
//!   [`CodecWrite::encode`] on CPU workers to build the body of a delivery and
//!   to merge a conflicting remote change three ways.
//!
//! Public structs and enums are `#[non_exhaustive]` like those of
//! [`crate::provider`]; the patch newtypes are not.

use std::fmt;

use async_trait::async_trait;
use jiff::Timestamp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::SyncError;
use crate::event::PatchObject;
use crate::kind::{Contact, EntityKind, Event, Kind, Task};
use crate::provider::{AccountCx, Codec, Provider};
use crate::remote::{CollectionRef, Raw, RemoteKey, RemoteObject, RemoteRef, Validator};

/// Write side of a provider adapter, reached through
/// [`crate::provider::Provider::writer`]. One instance serves all accounts.
#[async_trait]
pub trait ProviderWrite: Provider {
    /// Sends one write to the provider.
    ///
    /// Updates and deletes are conditional on [`WriteOp`]'s `base` validator
    /// where the kind supports it
    /// ([`crate::capability::KindCapabilities::conditional_update`] and
    /// `conditional_delete`); a create uses the client key as the remote id
    /// where the kind allows one ([`crate::capability::KindCapabilities::client_id`])
    /// and otherwise marks the object with it so that `locate` finds it.
    ///
    /// A [`SyncError`] means the provider certainly did not apply the write
    /// (`RateLimited`, `Transient` before the request left, `MissingScope`, …):
    /// the engine retries without a new `Sent` record. When the request may
    /// have reached the provider and the reply is lost, the result is
    /// `Ok(ApplyOutcome::Uncertain)`, never an error.
    async fn apply(&self, cx: &AccountCx, req: &WriteRequest) -> Result<ApplyOutcome, SyncError>;

    /// Finds out whether an earlier `apply` of `req` took effect, without
    /// writing anything: the object at the derived remote id, a marker or a
    /// content match from `req.sent_at` on (docs/plan/phase3.md, chapter 5.3).
    /// The engine compares a found object with what it sent; the adapter does
    /// not decide whether the content matches unless it searched by content.
    async fn locate(&self, cx: &AccountCx, req: &WriteRequest) -> Result<Located, SyncError>;
}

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
}

impl WriteRequest {
    /// A request for `op` on an object of `kind`, sent at `sent_at`.
    pub fn new(kind: EntityKind, op: WriteOp, sent_at: Timestamp) -> Self {
        WriteRequest { kind, op, sent_at }
    }
}

/// The operation of a [`WriteRequest`] with its target and body.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteOp {
    /// A new object in `collection`.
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
    Update {
        /// The object.
        target: RemoteRef,
        /// The state the body was encoded over.
        base: WriteBase,
        /// The encoded object ([`CodecWrite::encode`] over `base.raw`).
        body: Raw,
    },
    /// Deletion of an existing object.
    Delete {
        /// The object.
        target: RemoteRef,
        /// The last state the engine knows.
        base: WriteBase,
    },
}

/// The last stored state of the written object: what a conditional write
/// sends back and what a partial update is computed against. Non-exhaustive:
/// build it with [`WriteBase::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteBase {
    /// Stored validator, sent in `If-Match` unless it is synthetic
    /// ([`Validator`] with the `musubi:` prefix).
    pub validator: Validator,
    /// Stored raw content, for adapters that send only changed fields
    /// (Google `events.patch`, People `updatePersonFields`). `None` when the
    /// engine did not load it.
    pub raw: Option<Raw>,
}

impl WriteBase {
    /// A base with this validator and no raw content.
    pub fn new(validator: Validator) -> Self {
        WriteBase {
            validator,
            raw: None,
        }
    }
}

/// Result of [`ProviderWrite::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApplyOutcome {
    /// The provider applied the write.
    Applied {
        /// The object as the provider now stores it, with its new validator
        /// (and, for a create, the key the provider assigned). `None` after a
        /// delete, or when the response carried no body; the engine then
        /// fetches the object ([`crate::provider::Provider::fetch`]).
        object: Option<RemoteObject>,
    },
    /// The provider holds a different version than `base` (`412`; People
    /// `400 failedPrecondition`), or the target no longer exists.
    Conflict {
        /// The current object if the response carried it; otherwise the
        /// engine fetches it, and an absent object means it was deleted.
        current: Option<RemoteObject>,
    },
    /// The provider refused the write for good (`400`, `403`): repeating it
    /// cannot succeed.
    Rejected {
        /// Short reason for the delivery state and logs; no personal data.
        reason: String,
    },
    /// The request may have reached the provider and its reply is lost
    /// (timeout after sending, connection reset). The engine calls
    /// [`ProviderWrite::locate`], never `apply` again directly.
    Uncertain,
}

/// Result of [`ProviderWrite::locate`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Located {
    /// Exactly one object matches the request.
    Found(RemoteObject),
    /// No object matches: the write did not take effect.
    Absent,
    /// Several objects match (two equal Google Tasks after an uncertain
    /// create). The engine never picks one; the application resolves it.
    Ambiguous(Vec<RemoteRef>),
}

/// A kind that can be written: [`Kind`] with the type of its patches.
///
/// Separate from `Kind` so that adding writes did not change an existing
/// trait. Contact groups are not writable in phase 3.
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
