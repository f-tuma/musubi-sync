//! Scripted failures of the fake Google: where they hit and what they answer.

/// Request class, for [`FakeGoogle::fail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// Matches every route.
    Any,
    /// Matches every write (`insert`, `patch`, `delete`, `createContact`,
    /// `updateContact`, `deleteContact`), no read.
    AnyWrite,
    /// `calendarList.list`.
    CalendarList,
    /// `events.list`.
    EventsList,
    /// `events.get`.
    EventsGet,
    /// `events.watch`.
    Watch,
    /// `channels.stop`.
    Stop,
    /// `tasklists.list`.
    TaskLists,
    /// `tasks.list`.
    TasksList,
    /// `tasks.get`.
    TasksGet,
    /// `people.connections.list`.
    PeopleConnections,
    /// `people.get`.
    PeopleGet,
    /// `events.insert`.
    EventsInsert,
    /// `events.patch`.
    EventsPatch,
    /// `events.delete`.
    EventsDelete,
    /// `tasks.insert`.
    TasksInsert,
    /// `tasks.patch`.
    TasksPatch,
    /// `tasks.delete`.
    TasksDelete,
    /// `people.createContact`.
    PeopleCreate,
    /// `people.updateContact`.
    PeopleUpdate,
    /// `people.deleteContact`.
    PeopleDelete,
    /// OAuth token endpoint.
    Token,
}

impl Endpoint {
    /// A request to `endpoint` matches `self`.
    pub fn covers(self, endpoint: Endpoint) -> bool {
        use Endpoint::{
            EventsDelete, EventsInsert, EventsPatch, PeopleCreate, PeopleDelete, PeopleUpdate,
            TasksDelete, TasksInsert, TasksPatch,
        };
        match self {
            Endpoint::Any => true,
            Endpoint::AnyWrite => matches!(
                endpoint,
                EventsInsert
                    | EventsPatch
                    | EventsDelete
                    | TasksInsert
                    | TasksPatch
                    | TasksDelete
                    | PeopleCreate
                    | PeopleUpdate
                    | PeopleDelete
            ),
            e => e == endpoint,
        }
    }
}

/// A scripted error response in one of Google's error shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// HTTP status.
    pub status: u16,
    /// `error.errors[0].domain`, or the `ErrorInfo.domain` with `rpc_status`.
    pub domain: &'static str,
    /// `error.errors[0].reason`, or the `ErrorInfo.reason` with `rpc_status`.
    pub reason: &'static str,
    /// `None`: the older shape with `error.errors[]` (Calendar).
    /// `Some(status)`: the newer `google.rpc.Status` shape (People, Tasks) with
    /// `error.status` and the reason in a `google.rpc.ErrorInfo` of
    /// `error.details[]`.
    pub rpc_status: Option<&'static str>,
    /// `error.message`.
    pub message: &'static str,
    /// `Retry-After` header in seconds.
    pub retry_after: Option<u64>,
    /// With `rpc_status`: an `error.errors[0]` `(domain, reason)` next to
    /// the `ErrorInfo`, as Tasks sends both (T10). Ignored without it.
    pub legacy: Option<(&'static str, &'static str)>,
}

impl Fault {
    /// `429 rateLimitExceeded`.
    pub fn rate_limited(retry_after: Option<u64>) -> Self {
        Self {
            status: 429,
            domain: "usageLimits",
            reason: "rateLimitExceeded",
            message: "Rate Limit Exceeded",
            retry_after,
            rpc_status: None,
            legacy: None,
        }
    }

    /// `403 rateLimitExceeded` (Google uses both 403 and 429 for rate limits).
    pub fn forbidden_rate_limited(retry_after: Option<u64>) -> Self {
        Self {
            status: 403,
            ..Self::rate_limited(retry_after)
        }
    }

    /// `503 backendError`.
    pub fn backend_error() -> Self {
        Self {
            status: 503,
            domain: "global",
            reason: "backendError",
            message: "Backend Error",
            retry_after: None,
            rpc_status: None,
            legacy: None,
        }
    }

    /// A scope the user did not grant, as Tasks answers it (T10): `403
    /// PERMISSION_DENIED` with `ErrorInfo.reason =
    /// ACCESS_TOKEN_SCOPE_INSUFFICIENT` and `errors[].reason =
    /// insufficientPermissions`.
    pub fn insufficient_permissions() -> Self {
        Self {
            legacy: Some(("global", "insufficientPermissions")),
            ..Self::scope_insufficient()
        }
    }

    /// A scope the user did not grant, as People answers it (T10): `403
    /// PERMISSION_DENIED` with only `ErrorInfo.reason =
    /// ACCESS_TOKEN_SCOPE_INSUFFICIENT`.
    pub fn scope_insufficient() -> Self {
        Self {
            status: 403,
            domain: "googleapis.com",
            reason: "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
            message: "Request had insufficient authentication scopes.",
            retry_after: None,
            rpc_status: Some("PERMISSION_DENIED"),
            legacy: None,
        }
    }

    /// `403 forbidden`: a permission error that is not a missing scope.
    pub fn forbidden() -> Self {
        Self {
            status: 403,
            domain: "global",
            reason: "forbidden",
            message: "Forbidden",
            retry_after: None,
            rpc_status: None,
            legacy: None,
        }
    }

    /// The OAuth client's Cloud project has not enabled the API, as People
    /// answers it (T10): `403 PERMISSION_DENIED` with only `ErrorInfo.reason
    /// = SERVICE_DISABLED`.
    pub fn api_disabled() -> Self {
        Self {
            status: 403,
            domain: "googleapis.com",
            reason: "SERVICE_DISABLED",
            message: "People API has not been used in project 0 before or it is disabled.",
            retry_after: None,
            rpc_status: Some("PERMISSION_DENIED"),
            legacy: None,
        }
    }

    /// As [`Fault::api_disabled`], as Tasks answers it (T10): also
    /// `errors[].reason = accessNotConfigured`.
    pub fn tasks_api_disabled() -> Self {
        Self {
            message: "Google Tasks API has not been used in project 0 before or it is disabled.",
            legacy: Some(("usageLimits", "accessNotConfigured")),
            ..Self::api_disabled()
        }
    }

    /// `400 FAILED_PRECONDITION` with `EXPIRED_SYNC_TOKEN` (People), live
    /// Google's answer to an expired sync token (K10).
    /// [`FakeGoogle::expire_people_sync_tokens`] makes the server answer this
    /// by itself.
    pub fn expired_sync_token() -> Self {
        Self {
            status: 400,
            domain: "people.googleapis.com",
            reason: "EXPIRED_SYNC_TOKEN",
            message: "Sync token is expired. Clear local cache and retry call without the sync token.",
            retry_after: None,
            rpc_status: Some("FAILED_PRECONDITION"),
            legacy: None,
        }
    }
}

/// A way one calendar departs from normal behaviour, for [`FakeGoogle::quirk`].
/// The first three model suspected causes of a loop seen live on a subscribed
/// holiday calendar; K8 confirmed two (FIDELITY.md, "Quirks").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    /// `events.watch` answers `400 pushNotSupportedForRequestedResource`.
    RefuseWatch,
    /// Every `syncToken`, even one issued a moment ago, answers `410 fullSyncRequired`.
    ExpireEverySyncToken,
    /// The last page of a read carries no `nextSyncToken`.
    NoSyncToken,
    /// Every `pageToken` of `events.list` answers `400 invalid`, as Google
    /// answers a bogus one (K8).
    RejectPageTokens,
    /// A delta does not list the exceptions a moved series dropped; the fake
    /// lists them as deleted. Which one Google does is not measured.
    DroppedExceptionsUnlisted,
}
