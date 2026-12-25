//! Meetings in conformance scenarios (plan, chapter 5.5): an event's
//! organizer and attendees, and what a provider holds of them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[cfg(doc)]
use super::{Object, Remote, Target};

/// An attendee of an [`Object::Event`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attendee {
    /// Address; `{me}` is the account's own ([`Target::me`]).
    pub email: String,
    /// The attendee's reply.
    #[serde(default)]
    pub status: Reply,
}

/// An attendee's reply, as the canonical `participationStatus` names it
/// (`PARTSTAT`, Google `responseStatus`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reply {
    /// Not answered yet.
    #[default]
    NeedsAction,
    /// Accepted.
    Accepted,
    /// Declined.
    Declined,
    /// Tentatively accepted.
    Tentative,
}

impl Reply {
    /// The iCalendar `PARTSTAT` value.
    pub fn partstat(self) -> &'static str {
        match self {
            Reply::NeedsAction => "NEEDS-ACTION",
            Reply::Accepted => "ACCEPTED",
            Reply::Declined => "DECLINED",
            Reply::Tentative => "TENTATIVE",
        }
    }

    /// Google's `responseStatus` value.
    pub fn google(self) -> &'static str {
        match self {
            Reply::NeedsAction => "needsAction",
            Reply::Accepted => "accepted",
            Reply::Declined => "declined",
            Reply::Tentative => "tentative",
        }
    }

    /// The reply of a `PARTSTAT` or `responseStatus` value.
    pub fn parse(value: &str) -> Option<Self> {
        [
            Reply::NeedsAction,
            Reply::Accepted,
            Reply::Declined,
            Reply::Tentative,
        ]
        .into_iter()
        .find(|r| value.eq_ignore_ascii_case(r.partstat()) || value == r.google())
    }
}

/// The text a scenario writes for the account's own address.
pub const ME: &str = "{me}";

/// A start time of [`Remote::start`], as [`Object::Event`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct At {
    /// Day, offset from today (UTC).
    pub day: i64,
    /// Hour, UTC.
    pub hour: u8,
}

/// What a provider body of an event says about the meeting
/// ([`Target::meeting`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meeting {
    /// The start as a UTC `YYYYMMDDTHHMMSS`; `None` for an all-day event.
    pub start: Option<String>,
    /// Attendee address (lowercase) → reply.
    pub attendees: BTreeMap<String, Reply>,
}

impl Meeting {
    /// The meeting of an iCalendar body: the first `VEVENT`'s `DTSTART`
    /// (UTC, or a `TZID` of UTC; the scenarios write no other zone) and
    /// its `ATTENDEE` lines (unfolded; no `PARTSTAT` is `NEEDS-ACTION`).
    pub fn of_ical(body: &str) -> Result<Self, String> {
        let unfolded = body.replace("\r\n ", "").replace("\n ", "");
        let mut start = None;
        let mut attendees = BTreeMap::new();
        let mut inside = false;
        for line in unfolded.lines().map(str::trim_end) {
            match line {
                "BEGIN:VEVENT" => inside = true,
                // Exceptions follow the master; only the master counts.
                "END:VEVENT" => return Ok(Meeting { start, attendees }),
                _ if !inside => {}
                _ => {
                    let Some((head, value)) = line.split_once(':') else {
                        continue;
                    };
                    let mut params = head.split(';');
                    match params.next() {
                        Some("DTSTART") => {
                            let params: Vec<&str> = params.collect();
                            if params.contains(&"VALUE=DATE") {
                                continue;
                            }
                            let utc = value.ends_with('Z')
                                || params.iter().any(|p| {
                                    matches!(*p, "TZID=UTC" | "TZID=Etc/UTC" | "TZID=GMT")
                                });
                            if !utc {
                                return Err(format!("DTSTART not in UTC: {line}"));
                            }
                            start = Some(value.trim_end_matches('Z').to_owned());
                        }
                        Some("ATTENDEE") => {
                            let status = params
                                .find_map(|p| p.strip_prefix("PARTSTAT="))
                                .unwrap_or("NEEDS-ACTION");
                            let reply = Reply::parse(status)
                                .ok_or_else(|| format!("unknown PARTSTAT in {line}"))?;
                            let email = value
                                .strip_prefix("mailto:")
                                .or_else(|| value.strip_prefix("MAILTO:"))
                                .unwrap_or(value);
                            attendees.insert(email.to_ascii_lowercase(), reply);
                        }
                        _ => {}
                    }
                }
            }
        }
        Err("no VEVENT".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meeting_is_read_from_the_master_of_an_icalendar_body() {
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART;TZID=Etc/UTC:20261228T140000\r\n\
                    ORGANIZER:mailto:me@x.test\r\nATTENDEE;CN=Ann;PARTSTAT=ACCEPTED;RSVP=TRUE:mailto:A\r\n \
                    nn@x.test\r\nATTENDEE:mailto:bob@x.test\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\n\
                    RECURRENCE-ID:20261229T100000Z\r\nATTENDEE;PARTSTAT=DECLINED:mailto:ann@x.test\r\n\
                    END:VEVENT\r\nEND:VCALENDAR\r\n";
        let m = Meeting::of_ical(body).expect("meeting");
        assert_eq!(m.start.as_deref(), Some("20261228T140000"));
        assert_eq!(
            m.attendees,
            BTreeMap::from([
                ("ann@x.test".to_owned(), Reply::Accepted),
                ("bob@x.test".to_owned(), Reply::NeedsAction),
            ])
        );
        let zoned = "BEGIN:VEVENT\r\nDTSTART;TZID=Europe/Prague:20261228T140000\r\nEND:VEVENT\r\n";
        assert!(Meeting::of_ical(zoned).is_err());
        assert_eq!(Reply::parse("tentative"), Some(Reply::Tentative));
        assert_eq!(Reply::parse("needsAction"), Some(Reply::NeedsAction));
        assert_eq!(Reply::parse("DELEGATED"), None);
    }
}
