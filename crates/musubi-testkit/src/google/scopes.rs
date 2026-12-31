//! What a consent granted, and which calls of the fake Google it covers.

use std::collections::BTreeSet;
use std::fmt;

use super::faults::{Endpoint, Fault};

const AUTH: &str = "https://www.googleapis.com/auth/";

/// The permissions of a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Grant {
    /// A token no consent issued: every route.
    All,
    /// The scopes of the consent, by their full names.
    Scopes(BTreeSet<String>),
}

impl Grant {
    /// The user grants `asked`, next to what a sign-in granted `before`.
    pub(super) fn consent(mut asked: BTreeSet<String>, before: Option<&Grant>) -> Self {
        if let Some(Grant::Scopes(b)) = before {
            asked.extend(b.iter().cloned());
        }
        Grant::Scopes(asked)
    }

    pub(super) fn covers(&self, endpoint: Endpoint) -> bool {
        match self {
            Grant::All => true,
            Grant::Scopes(s) => accepted(endpoint)
                .iter()
                .any(|a| s.contains(&format!("{AUTH}{a}"))),
        }
    }
}

/// The `scope` of a token response.
impl fmt::Display for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Grant::All => write!(f, "{AUTH}calendar {AUTH}tasks {AUTH}contacts"),
            Grant::Scopes(s) => {
                let all: Vec<&str> = s.iter().map(String::as_str).collect();
                f.write_str(&all.join(" "))
            }
        }
    }
}

/// The scopes Google accepts for a call, from the API discovery documents
/// (2026-12-31). Left out are those that cover only some calendars or events
/// (`calendar.app.created`, `calendar.events.owned`, `….public.readonly`,
/// `….freebusy`) and, for `people.get`, those that cover only some fields.
fn accepted(endpoint: Endpoint) -> &'static [&'static str] {
    match endpoint {
        Endpoint::CalendarList => &[
            "calendar",
            "calendar.readonly",
            "calendar.calendarlist",
            "calendar.calendarlist.readonly",
        ],
        Endpoint::EventsList | Endpoint::EventsGet | Endpoint::Watch => &[
            "calendar",
            "calendar.readonly",
            "calendar.events",
            "calendar.events.readonly",
        ],
        Endpoint::Stop => &[
            "calendar",
            "calendar.readonly",
            "calendar.calendarlist",
            "calendar.calendarlist.readonly",
            "calendar.events",
            "calendar.events.readonly",
        ],
        Endpoint::EventsInsert | Endpoint::EventsPatch | Endpoint::EventsDelete => {
            &["calendar", "calendar.events"]
        }
        Endpoint::TaskLists | Endpoint::TasksList | Endpoint::TasksGet => {
            &["tasks", "tasks.readonly"]
        }
        Endpoint::TasksInsert | Endpoint::TasksPatch | Endpoint::TasksDelete => &["tasks"],
        Endpoint::PeopleConnections | Endpoint::PeopleGet => &["contacts", "contacts.readonly"],
        Endpoint::PeopleCreate | Endpoint::PeopleUpdate | Endpoint::PeopleDelete => &["contacts"],
        // No API call: `Token` takes no access token, the others only match.
        Endpoint::Any | Endpoint::AnyWrite | Endpoint::Token => &[],
    }
}

/// The `403` for a call the token's scopes do not cover, in the shape live
/// Google sends for that API (T10, T13).
pub(super) fn refusal(endpoint: Endpoint) -> Fault {
    match endpoint {
        Endpoint::PeopleConnections
        | Endpoint::PeopleGet
        | Endpoint::PeopleCreate
        | Endpoint::PeopleUpdate
        | Endpoint::PeopleDelete => Fault::scope_insufficient(),
        _ => Fault::insufficient_permissions(),
    }
}
