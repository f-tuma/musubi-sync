//! Every `error` code of the API, in one list: [`Code`] is what the handlers
//! answer with, and [`ERROR_CODES`] is what `openapi.yaml` must list
//! (`tests/api.rs` compares the two).

use axum::http::StatusCode;
use musubi_model::MutationError;

macro_rules! codes {
    ($($(#[$doc:meta])* $v:ident = $s:literal,)*) => {
        /// An `error` code of the API.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Code {
            $($(#[$doc])* $v,)*
        }

        impl Code {
            /// The code as the body carries it.
            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(Code::$v => $s,)*
                }
            }
        }

        /// Every code the API answers with.
        pub const ERROR_CODES: &[&str] = &[$($s,)*];
    };
}

codes! {
    AcceptBackpressure = "accept_backpressure",
    AccountRemoving = "account_removing",
    BackupRunning = "backup_running",
    BadRequest = "bad_request",
    BlockedAddress = "blocked_address",
    Busy = "busy",
    Conflict = "conflict",
    CrossOriginRedirect = "cross_origin_redirect",
    CursorAhead = "cursor_ahead",
    CursorTooOld = "cursor_too_old",
    Expired = "expired",
    Forbidden = "forbidden",
    GrantShared = "grant_shared",
    IdempotencyKeyReused = "idempotency_key_reused",
    Internal = "internal",
    InvalidDocument = "invalid_document",
    LostInRestore = "lost_in_restore",
    MethodNotAllowed = "method_not_allowed",
    MissingIdempotencyKey = "missing_idempotency_key",
    NoSchedulingChannel = "no_scheduling_channel",
    NoSuchCandidate = "no_such_candidate",
    NotDav = "not_dav",
    NotFound = "not_found",
    NotOwnAttendee = "not_own_attendee",
    NotRestorable = "not_restorable",
    NotUncertain = "not_uncertain",
    ProjectionLagging = "projection_lagging",
    ProviderError = "provider_error",
    Replaying = "replaying",
    Resolved = "resolved",
    ServiceUnavailable = "service_unavailable",
    StaleRevision = "stale_revision",
    Stopping = "stopping",
    SubjectMismatch = "subject_mismatch",
    TenantDamaged = "tenant_damaged",
    TenantTooNew = "tenant_too_new",
    Timeout = "timeout",
    TooLarge = "too_large",
    TooManyRequests = "too_many_requests",
    Unauthorized = "unauthorized",
    UnprocessableEntity = "unprocessable_entity",
    UnsupportedField = "unsupported_field",
    UnsupportedMediaType = "unsupported_media_type",
}

impl Code {
    /// The code of an error answered without a body of ours (a rejected
    /// extractor, an unknown route or method, the body limit, a timeout).
    pub(crate) fn of_status(s: StatusCode) -> Code {
        match s {
            StatusCode::BAD_REQUEST => Code::BadRequest,
            StatusCode::UNAUTHORIZED => Code::Unauthorized,
            StatusCode::FORBIDDEN => Code::Forbidden,
            StatusCode::NOT_FOUND => Code::NotFound,
            StatusCode::METHOD_NOT_ALLOWED => Code::MethodNotAllowed,
            StatusCode::PAYLOAD_TOO_LARGE => Code::TooLarge,
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Code::UnsupportedMediaType,
            StatusCode::UNPROCESSABLE_ENTITY => Code::UnprocessableEntity,
            StatusCode::TOO_MANY_REQUESTS => Code::TooManyRequests,
            StatusCode::SERVICE_UNAVAILABLE => Code::ServiceUnavailable,
            s if s.is_client_error() => Code::BadRequest,
            _ => Code::Internal,
        }
    }

    /// The code of a refused mutation. One added to the model later is
    /// `internal` until it has its own here.
    pub(crate) fn of_mutation(m: &MutationError) -> Code {
        match m {
            MutationError::StaleRevision { .. } => Code::StaleRevision,
            MutationError::UnsupportedField { .. } => Code::UnsupportedField,
            MutationError::InvalidDocument { .. } => Code::InvalidDocument,
            MutationError::IdempotencyKeyReused => Code::IdempotencyKeyReused,
            MutationError::NotOwnAttendee { .. } => Code::NotOwnAttendee,
            MutationError::NoSchedulingChannel => Code::NoSchedulingChannel,
            MutationError::ProjectionLagging { .. } => Code::ProjectionLagging,
            MutationError::AcceptBackpressure => Code::AcceptBackpressure,
            MutationError::LostInRestore => Code::LostInRestore,
            _ => Code::Internal,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_mutation_error_answers_the_code_of_the_model() {
        for m in [
            MutationError::StaleRevision { current: 1 },
            MutationError::UnsupportedField { fields: vec![] },
            MutationError::InvalidDocument {
                reason: String::new(),
            },
            MutationError::IdempotencyKeyReused,
            MutationError::NotOwnAttendee { fields: vec![] },
            MutationError::NoSchedulingChannel,
            MutationError::ProjectionLagging {
                retry_after: Duration::from_secs(1),
            },
            MutationError::AcceptBackpressure,
            MutationError::LostInRestore,
        ] {
            assert_eq!(Code::of_mutation(&m).as_str(), m.code(), "{m:?}");
        }
    }

    #[test]
    fn the_codes_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        assert!(ERROR_CODES.iter().all(|c| seen.insert(*c)));
    }
}
