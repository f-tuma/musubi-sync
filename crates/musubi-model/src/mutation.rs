//! Errors of the mutation API (docs/plan/phase3.md, chapters 3.5, 4.4, 5.4,
//! 5.5 and K9).
//!
//! The engine refuses a mutation with one of these before or instead of
//! accepting it; `musubi-syncd` turns each into its HTTP status and the
//! `{"error": code}` body. Not part of the adapter contract.

use std::time::Duration;

/// Why a mutation was not accepted, or a read cannot answer yet.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MutationError {
    /// The client's base revision is not the entity's current one, counting
    /// accepted mutations not yet projected (`409`).
    #[error("stale revision; current revision is {current}")]
    StaleRevision {
        /// The entity's current revision.
        current: u64,
    },
    /// The only placement cannot carry these fields (Google Tasks: due time,
    /// recurrence, reminders); silent loss is not allowed (`422`).
    #[error("unsupported fields: {}", fields.join(", "))]
    UnsupportedField {
        /// JSON pointers of the refused fields.
        fields: Vec<String>,
    },
    /// The patched entity is not a document of its kind: a required field is
    /// missing or a value has the wrong type (`422`).
    #[error("invalid document: {reason}")]
    InvalidDocument {
        /// What is wrong, with the field's path: ``missing field `uid` ``.
        reason: String,
    },
    /// The `Idempotency-Key` belongs to a mutation with a different request
    /// body (`422`).
    #[error("idempotency key reused with a different request")]
    IdempotencyKeyReused,
    /// The change sets the reply of a participant that is not the account's
    /// own attendee: only the account's own reply is written (`422`).
    #[error("participationStatus is writable only for the account's own attendee: {}", fields.join(", "))]
    NotOwnAttendee {
        /// JSON pointers of the refused replies.
        fields: Vec<String>,
    },
    /// An event with external attendees in a collection that has no way to
    /// deliver invitations (`422`).
    #[error("no scheduling channel for the attendees")]
    NoSchedulingChannel,
    /// A read with `?after=` waited for the projection to reach the position
    /// and gave up (`503` with `Retry-After`).
    #[error("projection lagging")]
    ProjectionLagging {
        /// Suggested wait before retrying.
        retry_after: Duration,
    },
    /// The tenant's overlay of accepted, unprojected mutations is full (`503`).
    #[error("accept backpressure")]
    AcceptBackpressure,
    /// The mutation was acknowledged before the backup the node was restored
    /// from was taken, and the restore lost it (`410`).
    #[error("mutation lost in restore")]
    LostInRestore,
}

impl MutationError {
    /// Stable code of the API error body.
    pub const fn code(&self) -> &'static str {
        match self {
            MutationError::StaleRevision { .. } => "stale_revision",
            MutationError::UnsupportedField { .. } => "unsupported_field",
            MutationError::InvalidDocument { .. } => "invalid_document",
            MutationError::IdempotencyKeyReused => "idempotency_key_reused",
            MutationError::NotOwnAttendee { .. } => "not_own_attendee",
            MutationError::NoSchedulingChannel => "no_scheduling_channel",
            MutationError::ProjectionLagging { .. } => "projection_lagging",
            MutationError::AcceptBackpressure => "accept_backpressure",
            MutationError::LostInRestore => "lost_in_restore",
        }
    }
}
