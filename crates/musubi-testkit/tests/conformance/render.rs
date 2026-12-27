//! What a scenario object looks like on the wire, and its dates and uids.

use std::collections::BTreeMap;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use musubi_testkit::conformance::{Kind, ME, Object};

/// Today (UTC) plus `days`.
pub fn day(days: i64) -> Date {
    Timestamp::now()
        .to_zoned(TimeZone::UTC)
        .date()
        .checked_add(Span::new().days(days))
        .expect("date")
}

/// Start and end of a timed event.
pub fn timed(d: i64, hour: u8, minutes: u32) -> (Timestamp, Timestamp) {
    let at = day(d)
        .at(i8::try_from(hour).expect("hour"), 0, 0, 0)
        .to_zoned(TimeZone::UTC)
        .expect("time")
        .timestamp();
    (at, at + SignedDuration::from_mins(i64::from(minutes)))
}

/// A UID for the `n`th object a DAV target creates; also its file stem.
pub fn uid(n: u64) -> String {
    format!("6d757375-6269-4000-8000-{n:012x}")
}

/// An address of a scenario with `{me}` as the account's own `me`.
pub fn address(email: &str, me: &str) -> String {
    email.replace(ME, me)
}

/// An object as iCalendar or vCard. `members` are the member UIDs of a
/// group; `apple` forces Apple's vCard 3 group form (iCloud); `me` is the
/// account's own address.
pub fn render(uid: &str, object: &Object, members: &[String], apple: bool, me: &str) -> String {
    let mut l = Vec::new();
    match object {
        Object::Event {
            title,
            day: d,
            hour,
            minutes,
            all_day,
            unknown,
            organizer,
            attendees,
        } => {
            l.extend([
                "BEGIN:VCALENDAR".to_owned(),
                "VERSION:2.0".into(),
                "PRODID:-//musubi//conformance//EN".into(),
                "BEGIN:VEVENT".into(),
                format!("UID:{uid}"),
                "DTSTAMP:20260101T000000Z".into(),
            ]);
            if *all_day {
                l.push(format!("DTSTART;VALUE=DATE:{}", day(*d).strftime("%Y%m%d")));
                l.push(format!(
                    "DTEND;VALUE=DATE:{}",
                    day(d + 1).strftime("%Y%m%d")
                ));
            } else {
                let (at, to) = timed(*d, *hour, *minutes);
                l.push(format!("DTSTART:{}", at.strftime("%Y%m%dT%H%M%SZ")));
                l.push(format!("DTEND:{}", to.strftime("%Y%m%dT%H%M%SZ")));
            }
            l.push(format!("SUMMARY:{title}"));
            l.extend(unknown.iter().map(|u| format!("X-MUSUBI-UNKNOWN:{u}")));
            l.extend(
                organizer
                    .iter()
                    .map(|o| format!("ORGANIZER:mailto:{}", address(o, me))),
            );
            l.extend(attendees.iter().map(|a| {
                format!(
                    "ATTENDEE;PARTSTAT={};RSVP=TRUE:mailto:{}",
                    a.status.partstat(),
                    address(&a.email, me)
                )
            }));
            l.extend(["END:VEVENT".into(), "END:VCALENDAR".into()]);
        }
        Object::Task {
            title,
            due_day,
            done,
            unknown,
        } => {
            l.extend([
                "BEGIN:VCALENDAR".to_owned(),
                "VERSION:2.0".into(),
                "PRODID:-//musubi//conformance//EN".into(),
                "BEGIN:VTODO".into(),
                format!("UID:{uid}"),
                "DTSTAMP:20260101T000000Z".into(),
                format!("SUMMARY:{title}"),
            ]);
            l.extend(due_day.map(|d| format!("DUE;VALUE=DATE:{}", day(d).strftime("%Y%m%d"))));
            l.push(format!(
                "STATUS:{}",
                if *done { "COMPLETED" } else { "NEEDS-ACTION" }
            ));
            l.extend(unknown.iter().map(|u| format!("X-MUSUBI-UNKNOWN:{u}")));
            l.extend(["END:VTODO".into(), "END:VCALENDAR".into()]);
        }
        Object::Contact {
            name,
            email,
            unknown,
        } => {
            l.extend([
                "BEGIN:VCARD".to_owned(),
                "VERSION:3.0".into(),
                format!("UID:{uid}"),
                format!("FN:{name}"),
                format!("N:{name};;;;"),
            ]);
            l.extend(email.iter().map(|e| format!("EMAIL;TYPE=INTERNET:{e}")));
            l.extend(unknown.iter().map(|u| format!("X-MUSUBI-UNKNOWN:{u}")));
            l.push("END:VCARD".into());
        }
        Object::Group { name, apple: a, .. } => {
            let apple = apple || *a;
            l.extend([
                "BEGIN:VCARD".to_owned(),
                format!("VERSION:{}", if apple { "3.0" } else { "4.0" }),
                format!("UID:{uid}"),
                format!("FN:{name}"),
            ]);
            if apple {
                l.push(format!("N:{name};;;;"));
                l.push("X-ADDRESSBOOKSERVER-KIND:group".into());
                l.extend(
                    members
                        .iter()
                        .map(|m| format!("X-ADDRESSBOOKSERVER-MEMBER:urn:uuid:{m}")),
                );
            } else {
                l.push("KIND:group".into());
                l.extend(members.iter().map(|m| format!("MEMBER:urn:uuid:{m}")));
            }
            l.push("END:VCARD".into());
        }
    }
    l.join("\r\n") + "\r\n"
}

/// The member UIDs of a group: the file stems of the members' handles.
pub fn member_uids(object: &Object, refs: &BTreeMap<String, String>) -> Vec<String> {
    let Object::Group { members, .. } = object else {
        return Vec::new();
    };
    members
        .iter()
        .map(|m| {
            let h = refs.get(m).unwrap_or_else(|| panic!("no member ref {m}"));
            let file = h.rsplit('/').next().unwrap_or(h);
            file.split('.').next().unwrap_or(file).to_owned()
        })
        .collect()
}

/// `collection/name` of an object path.
pub fn split_path(path: &str) -> (&str, &str) {
    let i = path.rfind('/').expect("object path") + 1;
    (&path[..i], &path[i..])
}

pub fn ext(object: &Object) -> &'static str {
    match object.kind() {
        Kind::Event | Kind::Task => "ics",
        Kind::Contact | Kind::Group => "vcf",
    }
}
