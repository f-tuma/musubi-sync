//! The canonical event: a profile of JSCalendar (RFC 8984, draft JSCalendar 2.0).
//!
//! The canonical form is a view. The raw layer ([`crate::remote::Raw`]) stays
//! the source of truth for one placement, and fields not listed here are kept
//! there, not in an extension map. Property names and value formats follow
//! JSCalendar (`camelCase`, `LocalDateTime` without offset, ISO 8601 durations)
//! with these deliberate deviations, all marked on the field:
//!
//! - no `@type` members;
//! - recurrence rules are RFC 5545 `RRULE` values, not JSCalendar objects
//!   ([`RecurrenceRule`]);
//! - `virtualLocations` and `links` hold the address only ([`VirtualLocation`],
//!   [`Link`]), since contract v0.2;
//! - no `relatedTo`, `categories`, `color`, nor attachments (JSCalendar: a link
//!   with `rel: enclosure`): the raw layer keeps them;
//! - `timeZones` maps a custom zone id to a POSIX TZ string instead of a
//!   JSCalendar `TimeZone` object ([`CalendarEvent::time_zones`], schema
//!   version 2, docs/plan/phase2.md chapter 3.7).
//!
//! Recurring series in phase 1: the master event carries the rules and the
//! `recurrenceOverrides` it has itself (RDATE as an empty patch, EXDATE as
//! `{"excluded": true}`). A provider exception that is a separate remote object
//! (Google: an event with `recurringEventId`) is its own item and entity in phase 1:
//! its `recurrence_id` names the replaced occurrence and a cancelled exception has
//! `status: cancelled`. The engine joins an exception to its master by the
//! master's remote key ([`crate::remote::RemoteObject::master`]) and
//! `recurrence_id`, never by `uid`: imported series keep a foreign iCalendar UID
//! on the master that their exceptions need not share (plan ch. 9, question 3).
//!
//! Every change of these types that changes the JSON of what an adapter already
//! reads is a new [`crate::kind::Kind::SCHEMA_VERSION`]. A new optional member is
//! absent until an adapter reads it, and that adapter raises its
//! [`crate::provider::Codec::MAPPING_VERSION`].

use std::collections::BTreeMap;
use std::fmt;

use jiff::civil::DateTime;
use jiff::{SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};

/// A calendar event (JSCalendar `Event`).
///
/// Non-exhaustive: build it with [`CalendarEvent::new`] and set the other
/// fields by assignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct CalendarEvent {
    /// iCalendar UID. Not the series join key: an exception joins its master by
    /// [`crate::remote::RemoteObject::master`] (plan ch. 9, question 3).
    pub uid: String,
    /// Set on a single instance of a series: the original start of the replaced
    /// occurrence, in `recurrence_id_time_zone` (or floating).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence_id: Option<DateTime>,
    /// IANA zone of `recurrence_id`; `None` means floating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence_id_time_zone: Option<String>,
    /// Summary.
    #[serde(default)]
    pub title: String,
    /// Plain-text description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Physical locations by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locations: BTreeMap<String, Location>,
    // contract v0.2: begin
    /// Where to join the event online, by id: `"1"`, `"2"`, … in the
    /// provider's order. Google makes these addresses itself and takes no
    /// change of them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub virtual_locations: BTreeMap<String, VirtualLocation>,
    /// Links the event carries, by id like `virtual_locations`. iCalendar has
    /// one (`URL`); Google's (`source`) belongs to the application that made
    /// the event and is not written. Never the address of the event in the
    /// provider's own application.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, Link>,
    // contract v0.2: end
    /// Local start time in `time_zone`.
    pub start: DateTime,
    /// Zone of `start`: an IANA name, or `/<TZID>` naming an entry of
    /// `time_zones` (a custom zone from an iCalendar VTIMEZONE). `None` means
    /// floating (the same wall time everywhere). All-day events are floating
    /// with `show_without_time`.
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Custom zones used by this event: `"/<TZID>"` → POSIX TZ string (e.g.
    /// `"CET-1CEST,M3.5.0,M10.5.0/3"`), evaluable by
    /// `jiff::tz::TimeZone::posix`. Empty for providers with IANA zones only
    /// (Google). Since schema version 2.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub time_zones: BTreeMap<String, String>,
    /// Length of the event. Nominal: `P1D` is one calendar day, even across DST.
    #[serde(default)]
    pub duration: Duration,
    /// All-day event: show the date only.
    #[serde(default)]
    pub show_without_time: bool,
    /// Scheduling status.
    #[serde(default)]
    pub status: EventStatus,
    /// Whether the event blocks time.
    #[serde(default)]
    pub free_busy_status: FreeBusyStatus,
    /// Visibility to others.
    #[serde(default)]
    pub privacy: Privacy,
    /// Recurrence rules; empty for a single event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recurrence_rules: Vec<RecurrenceRule>,
    /// Exclusion rules (iCalendar `EXRULE`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_recurrence_rules: Vec<RecurrenceRule>,
    /// Added, excluded or patched occurrences of this master, keyed by
    /// recurrence id (local time in `time_zone`). JSCalendar `PatchObject`s.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recurrence_overrides: BTreeMap<DateTime, PatchObject>,
    /// Organizer and attendees by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub participants: BTreeMap<String, Participant>,
    /// Reminders by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alerts: BTreeMap<String, Alert>,
    /// The collection's default reminders apply (Google `reminders.useDefault`).
    #[serde(default)]
    pub use_default_alerts: bool,
    /// Creation time reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<Timestamp>,
    /// Last modification time reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<Timestamp>,
    /// iCalendar `SEQUENCE`.
    #[serde(default)]
    pub sequence: u32,
}

impl CalendarEvent {
    /// A floating, untitled, zero-length, confirmed single event with every
    /// optional field empty or at its JSCalendar default.
    pub fn new(uid: impl Into<String>, start: DateTime) -> Self {
        CalendarEvent {
            uid: uid.into(),
            recurrence_id: None,
            recurrence_id_time_zone: None,
            title: String::new(),
            description: String::new(),
            locations: BTreeMap::new(),
            // contract v0.2: begin
            virtual_locations: BTreeMap::new(),
            links: BTreeMap::new(),
            // contract v0.2: end
            start,
            time_zone: None,
            time_zones: BTreeMap::new(),
            duration: Duration::default(),
            show_without_time: false,
            status: EventStatus::default(),
            free_busy_status: FreeBusyStatus::default(),
            privacy: Privacy::default(),
            recurrence_rules: Vec::new(),
            excluded_recurrence_rules: Vec::new(),
            recurrence_overrides: BTreeMap::new(),
            participants: BTreeMap::new(),
            alerts: BTreeMap::new(),
            use_default_alerts: false,
            created: None,
            updated: None,
            sequence: 0,
        }
    }
}

/// JSCalendar `PatchObject`: JSON pointers (relative to the master) to values.
pub type PatchObject = serde_json::Map<String, serde_json::Value>;

/// A JSCalendar duration (ISO 8601, e.g. `PT1H30M`, `P1D`), nominal units kept.
///
/// Wraps [`jiff::Span`]; equality is field-wise (`P1D` ≠ `PT24H`), which is
/// what a document comparison needs.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Duration(pub Span);

impl PartialEq for Duration {
    fn eq(&self, other: &Self) -> bool {
        self.0.fieldwise() == other.0.fieldwise()
    }
}

impl fmt::Debug for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Duration({})", self.0)
    }
}

/// One RFC 5545 `RRULE` value, e.g. `FREQ=WEEKLY;BYDAY=MO,WE;UNTIL=20270101T000000Z`.
///
/// Deviation from JSCalendar (which uses an object): the value is passed to
/// `musubi-recurrence` as is, and RFC 5545 is what providers send. Not validated
/// here; an unparseable rule makes the series unexpandable, not the item invalid.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RecurrenceRule(pub String);

/// A physical location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Location {
    /// Free-text name or address as the provider gave it.
    pub name: String,
}

impl Location {
    /// A location with this name.
    pub fn new(name: impl Into<String>) -> Self {
        Location { name: name.into() }
    }
}

// contract v0.2: begin
/// Where to join an event online (JSCalendar `VirtualLocation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct VirtualLocation {
    /// The address as the provider gave it. Any scheme: an application checks
    /// it before it opens the address.
    pub uri: String,
}

impl VirtualLocation {
    /// A virtual location at this address.
    pub fn new(uri: impl Into<String>) -> Self {
        VirtualLocation { uri: uri.into() }
    }
}

/// A link of an event or a task (JSCalendar `Link`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Link {
    /// The address as the provider gave it; see [`VirtualLocation::uri`].
    pub href: String,
}

impl Link {
    /// A link to this address.
    pub fn new(href: impl Into<String>) -> Self {
        Link { href: href.into() }
    }
}

/// Addresses by id: `"1"`, `"2"`, … in the order given, without empty ones.
pub fn by_position<T>(
    addresses: impl IntoIterator<Item = String>,
    make: impl Fn(String) -> T,
) -> BTreeMap<String, T> {
    addresses
        .into_iter()
        .filter(|a| !a.is_empty())
        .enumerate()
        .map(|(i, a)| ((i + 1).to_string(), make(a)))
        .collect()
}
// contract v0.2: end

/// JSCalendar `status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum EventStatus {
    /// Confirmed (default).
    #[default]
    Confirmed,
    /// Tentative.
    Tentative,
    /// Cancelled. For an exception: the occurrence does not take place.
    Cancelled,
}

/// JSCalendar `freeBusyStatus`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum FreeBusyStatus {
    /// Blocks time (default).
    #[default]
    Busy,
    /// Does not block time (Google `transparency: transparent`).
    Free,
}

/// JSCalendar `privacy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Privacy {
    /// Visible according to collection sharing (default).
    #[default]
    Public,
    /// Others see only free/busy.
    Private,
    /// Hidden from others entirely.
    Secret,
}

/// A JSCalendar `Participant`. Build it from [`Participant::default`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Participant {
    /// Display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// E-mail address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Roles; a role is present when mapped to `true` (JSCalendar shape).
    #[serde(default)]
    pub roles: BTreeMap<ParticipantRole, bool>,
    /// Reply status.
    #[serde(default)]
    pub participation_status: ParticipationStatus,
    /// The organizer expects a reply.
    #[serde(default)]
    pub expect_reply: bool,
}

/// JSCalendar participant role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ParticipantRole {
    /// Owns the event (organizer).
    Owner,
    /// Expected to attend.
    Attendee,
    /// Attendance optional.
    Optional,
    /// Informed only.
    Informational,
    /// Chairs the meeting.
    Chair,
}

/// JSCalendar `participationStatus`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ParticipationStatus {
    /// No reply yet (default).
    #[default]
    NeedsAction,
    /// Accepted.
    Accepted,
    /// Declined.
    Declined,
    /// Tentatively accepted.
    Tentative,
    /// Delegated to someone else.
    Delegated,
}

/// A JSCalendar `Alert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Alert {
    /// When it fires.
    pub trigger: AlertTrigger,
    /// How it is delivered.
    #[serde(default)]
    pub action: AlertAction,
}

impl Alert {
    /// A displayed alert with this trigger.
    pub fn new(trigger: AlertTrigger) -> Self {
        Alert {
            trigger,
            action: AlertAction::default(),
        }
    }
}

/// When an alert fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type")]
#[non_exhaustive]
pub enum AlertTrigger {
    /// Relative to the start or end of the event (negative = before).
    #[serde(rename = "OffsetTrigger", rename_all = "camelCase")]
    Offset {
        /// Signed offset, e.g. `-PT15M`.
        offset: SignedDuration,
        /// Anchor of the offset.
        #[serde(default)]
        relative_to: RelativeTo,
    },
    /// At a fixed instant.
    #[serde(rename = "AbsoluteTrigger")]
    Absolute {
        /// The instant.
        when: Timestamp,
    },
}

/// Anchor of an [`AlertTrigger::Offset`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RelativeTo {
    /// Event start (default).
    #[default]
    Start,
    /// Event end.
    End,
}

/// JSCalendar alert `action`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum AlertAction {
    /// Shown by the client (Google `popup`; default).
    #[default]
    Display,
    /// Sent by e-mail.
    Email,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_shape_follows_jscalendar() {
        let mut overrides = BTreeMap::new();
        let mut excluded = PatchObject::new();
        excluded.insert("excluded".into(), json!(true));
        overrides.insert("2026-11-18T09:00:00".parse().unwrap(), excluded);
        let mut alerts = BTreeMap::new();
        alerts.insert(
            "a1".to_string(),
            Alert {
                trigger: AlertTrigger::Offset {
                    offset: SignedDuration::from_mins(-15),
                    relative_to: RelativeTo::Start,
                },
                action: AlertAction::Display,
            },
        );
        let mut event =
            CalendarEvent::new("abc@google.com", "2026-11-11T09:00:00".parse().unwrap());
        event.title = "Standup".into();
        event.time_zone = Some("Europe/Prague".into());
        event.duration = Duration(Span::new().minutes(15));
        event.recurrence_rules = vec![RecurrenceRule("FREQ=WEEKLY;BYDAY=WE".into())];
        event.recurrence_overrides = overrides;
        event.alerts = alerts;
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value,
            json!({
                "uid": "abc@google.com",
                "title": "Standup",
                "start": "2026-11-11T09:00:00",
                "timeZone": "Europe/Prague",
                "duration": "PT15M",
                "showWithoutTime": false,
                "status": "confirmed",
                "freeBusyStatus": "busy",
                "privacy": "public",
                "recurrenceRules": ["FREQ=WEEKLY;BYDAY=WE"],
                "recurrenceOverrides": {"2026-11-18T09:00:00": {"excluded": true}},
                "alerts": {"a1": {
                    "trigger": {"@type": "OffsetTrigger", "offset": "-PT15M", "relativeTo": "start"},
                    "action": "display"
                }},
                "useDefaultAlerts": false,
                "sequence": 0
            })
        );
        let back: CalendarEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, event);
        assert_ne!(
            Duration(Span::new().days(1)),
            Duration(Span::new().hours(24))
        );
    }

    #[test]
    fn custom_zones_serialize_as_time_zones() {
        let mut event = CalendarEvent::new("u", "2026-11-11T09:00:00".parse().unwrap());
        event.time_zone = Some("/Custom".into());
        event
            .time_zones
            .insert("/Custom".into(), "CET-1CEST,M3.5.0,M10.5.0/3".into());
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value["timeZones"],
            json!({"/Custom": "CET-1CEST,M3.5.0,M10.5.0/3"})
        );
        assert_eq!(
            serde_json::from_value::<CalendarEvent>(value).unwrap(),
            event
        );
    }
}
