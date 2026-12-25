//! Provider faults a conformance scenario injects ([`Target::inject`]).

use serde::{Deserialize, Serialize};

use super::Kind;
#[cfg(doc)]
use super::{Step, Target};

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
    /// The own attendee's reply to a meeting (the value is `accepted`,
    /// `tentative` or `declined`); the other attendees keep theirs.
    Reply,
}
