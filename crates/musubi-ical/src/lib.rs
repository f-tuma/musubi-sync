//! iCalendar and vCard codecs of musubi-sync over `calcard` (docs/plan/phase2.md,
//! chapters 2 and 3.7).
//!
//! Pure functions without I/O:
//!
//! - [`kind_of`]: the kind of a resource without parsing it;
//! - [`IcalCodec`]: VEVENT → [`musubi_model::CalendarEvent`], VTODO →
//!   [`musubi_model::CalendarTask`]; one resource with a master and its
//!   exceptions is one item with `recurrence_overrides` (chapter 3.2);
//! - [`VCardCodec`]: vCard 3.0 and 4.0 → [`musubi_model::ContactCard`] and
//!   [`musubi_model::ContactGroupCard`] (`KIND:group`, Apple groups);
//! - the zone chain (chapter 3.7): IANA name, `X-LIC-LOCATION`, Windows name
//!   (CLDR), path prefix, VTIMEZONE as a POSIX TZ string, else an unresolved
//!   `/<TZID>`;
//! - writes (`CodecWrite`, docs/plan/phase3.md chapter 7): line-level patches
//!   of the raw body, and [`diff`], the patch between two canonical items at
//!   the granularity `lift` and the engine's merge share.
//!
//! The raw body is never re-serialized (`tests/no_reserialize.rs`).

mod fidelity;
mod ical;
mod patch;
mod tz;
mod vcard;

pub use fidelity::fidelity;
pub use ical::IcalCodec;
pub use patch::diff;
pub use vcard::VCardCodec;

use std::collections::BTreeSet;

use jiff::civil::DateTime;
use musubi_model::remote::{MediaType, Raw};
use musubi_model::{EntityKind, series};

/// The kind of one CalDAV or CardDAV resource, found by scanning its content
/// lines without parsing the object.
///
/// - `text/calendar`: [`EntityKind::Event`] if it has a `VEVENT`, else
///   [`EntityKind::Task`] if it has a `VTODO`, else `None` (`VJOURNAL`,
///   `VFREEBUSY`, no component).
/// - `text/vcard`: [`EntityKind::ContactGroup`] for `KIND:group` (vCard 4) or
///   Apple's `X-ADDRESSBOOKSERVER-KIND:group` (vCard 3), else
///   [`EntityKind::Contact`]; `None` without `BEGIN:VCARD`.
/// - Other media types: `None`.
///
/// Names and values compare without regard to case; folded lines are unfolded.
pub fn kind_of(raw: &Raw) -> Option<EntityKind> {
    match raw.media_type {
        MediaType::Calendar => calendar_kind(&raw.body),
        MediaType::VCard => card_kind(&raw.body),
        _ => None,
    }
}

fn calendar_kind(body: &[u8]) -> Option<EntityKind> {
    let mut todo = false;
    for line in lines(body) {
        let (name, value) = split(&line);
        if name.eq_ignore_ascii_case(b"BEGIN") {
            if value.eq_ignore_ascii_case(b"VEVENT") {
                return Some(EntityKind::Event);
            }
            todo |= value.eq_ignore_ascii_case(b"VTODO");
        }
    }
    todo.then_some(EntityKind::Task)
}

fn card_kind(body: &[u8]) -> Option<EntityKind> {
    let mut card = false;
    for line in lines(body) {
        let (name, value) = split(&line);
        // `item1.KIND`: a property group prefix does not change the property.
        let name = name.rsplit(|&b| b == b'.').next().unwrap_or(name);
        if name.eq_ignore_ascii_case(b"BEGIN") {
            card |= value.eq_ignore_ascii_case(b"VCARD");
        } else if card
            && (name.eq_ignore_ascii_case(b"KIND")
                || name.eq_ignore_ascii_case(b"X-ADDRESSBOOKSERVER-KIND"))
            && value.eq_ignore_ascii_case(b"group")
        {
            return Some(EntityKind::ContactGroup);
        }
    }
    card.then_some(EntityKind::Contact)
}

/// Unfolded content lines (RFC 5545, section 3.1; RFC 6350, section 3.2).
fn lines(body: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    folded(body).map(unfold)
}

/// The content lines as they stand in `body`, folds and line ends included.
fn folded(mut body: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let next = |i: &usize| body[*i] == b'\n' && !matches!(body.get(i + 1), Some(b' ' | b'\t'));
        let end = (0..body.len()).find(next).map_or(body.len(), |i| i + 1);
        let (line, rest) = body.split_at(end);
        body = rest;
        (!line.is_empty()).then_some(line)
    })
}

fn unfold(line: &[u8]) -> Vec<u8> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let mut parts = line
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let mut out = parts.next().unwrap_or_default().to_vec();
    parts.for_each(|l| out.extend_from_slice(&l[1..]));
    out
}

/// The content of a calendar resource with its series and, of the changed,
/// added and excluded occurrences, only those that may be one of `at`
/// ([`series::near`]). `None` if it has no series, or a component changes
/// more than its own occurrence.
pub fn excerpt(raw: &Raw, at: &BTreeSet<DateTime>) -> Option<Raw> {
    if raw.media_type != MediaType::Calendar {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(raw.body.len());
    // Where the item that is open starts in `out`, the depth inside it, and
    // what it is.
    let mut item: Option<(usize, u32, Component)> = None;
    let mut found = false;
    for l in folded(&raw.body) {
        let line = unfold(l);
        let line = line.trim_ascii_end();
        let (name, value) = split(line);
        let is = |n: &str| name.eq_ignore_ascii_case(n.as_bytes());
        let of = |v: &[u8]| {
            [&b"VEVENT"[..], b"VTODO"]
                .iter()
                .any(|k| v.eq_ignore_ascii_case(k))
        };
        match &mut item {
            None if is("BEGIN") && of(value) => {
                item = Some((out.len(), 0, Component::Series));
            }
            Some((_, depth, _)) if is("BEGIN") => *depth += 1,
            Some((_, depth, _)) if is("END") && *depth > 0 => *depth -= 1,
            Some((start, _, component)) if is("END") => {
                let (start, component) = (*start, *component);
                item = None;
                match component {
                    Component::Series => found = true,
                    Component::Kept => {}
                    Component::Dropped => {
                        out.truncate(start);
                        continue;
                    }
                }
            }
            Some((_, 0, component)) if is("RECURRENCE-ID") => {
                let head = line[..line.len() - value.len()].to_ascii_uppercase();
                if head.windows(6).any(|w| w == b"RANGE=") {
                    return None;
                }
                *component = match series::near(&String::from_utf8_lossy(value), at) {
                    true => Component::Kept,
                    false => Component::Dropped,
                };
            }
            Some((_, 0, _)) if is("EXDATE") || is("RDATE") => {
                let dates = series::dates_near(&String::from_utf8_lossy(value), at);
                if let Some(dates) = dates {
                    out.extend_from_slice(&line[..line.len() - value.len()]);
                    out.extend_from_slice(dates.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
                continue;
            }
            _ => {}
        }
        out.extend_from_slice(l);
    }
    found.then_some(Raw {
        media_type: raw.media_type,
        body: out,
    })
}

/// What a component of a calendar resource is to its [`excerpt`].
#[derive(Clone, Copy)]
enum Component {
    Series,
    /// An exception that is in it, and one that is not.
    Kept,
    Dropped,
}

/// Property name (without parameters) and value, trimmed. The value starts
/// at the first `:` outside a quoted parameter value.
fn split(line: &[u8]) -> (&[u8], &[u8]) {
    let mut quoted = false;
    let colon = line.iter().position(|&b| {
        quoted ^= b == b'"';
        b == b':' && !quoted
    });
    let (head, value) = match colon {
        Some(i) => (&line[..i], &line[i + 1..]),
        None => (line, &[][..]),
    };
    let name = head.split(|&b| b == b';').next().unwrap_or(head);
    (name.trim_ascii(), value.trim_ascii())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_excerpt_has_the_exceptions_near_its_times() {
        let raw = |body: String| Raw {
            media_type: MediaType::Calendar,
            body: body.into_bytes(),
        };
        let cal = |inner: &str| {
            let v = format!("BEGIN:VCALENDAR\nVERSION:2.0\n{inner}END:VCALENDAR\n");
            raw(v.replace('\n', "\r\n"))
        };
        let alarm = "BEGIN:VALARM\nACTION:DISPLAY\nEND:VALARM\n";
        let series = |dates: &str| {
            format!(
                "BEGIN:VEVENT\nUID:a\nSUMMARY:lo\n ng\n{dates}RRULE:FREQ=DAILY\n{alarm}END:VEVENT\n"
            )
        };
        let changed = |id: &str| format!("BEGIN:VEVENT\nUID:a\n{alarm}{id}\nEND:VEVENT\n");
        let one = changed("RECURRENCE-ID;TZID=Europe/Prague:20260102T100000");
        let dates = "EXDATE;TZID=Europe/Prague:20260103T100000,\n 20260104T100000\nRDATE:20260105T100000Z\n";
        let whole = cal(&format!("{one}{}{one}", series(dates)));
        let near = |raw: &Raw, at: &[&str]| {
            let at = at.iter().map(|k| k.parse().unwrap()).collect();
            excerpt(raw, &at)
        };
        assert_eq!(near(&whole, &[]), Some(cal(&series(""))));
        // One day less than another zone could make it.
        let dates = "EXDATE;TZID=Europe/Prague:20260103T100000\n";
        let some = cal(&format!("{one}{}{one}", series(dates)));
        assert_eq!(near(&whole, &["2026-01-01T09:00:00"]), Some(some));
        let dates = "EXDATE;TZID=Europe/Prague:20260104T100000\nRDATE:20260105T100000Z\n";
        let some = cal(&series(dates));
        assert_eq!(near(&whole, &["2026-01-06T09:00:00"]), Some(some));
        assert_eq!(near(&cal(&one), &[]), None);
        assert_eq!(near(&cal(&one), &["2026-01-02T10:00:00"]), None);
        let following = changed("RECURRENCE-ID;RANGE=THISANDFUTURE:20260102T100000Z");
        assert_eq!(near(&cal(&format!("{}{following}", series(""))), &[]), None);
    }

    fn kind(media_type: MediaType, body: &str) -> Option<EntityKind> {
        kind_of(&Raw {
            media_type,
            body: body.as_bytes().to_vec(),
        })
    }

    fn cal(body: &str) -> Option<EntityKind> {
        kind(MediaType::Calendar, body)
    }

    fn card(body: &str) -> Option<EntityKind> {
        kind(MediaType::VCard, body)
    }

    const TZ: &str = "BEGIN:VTIMEZONE\r\nTZID:Europe/Prague\r\nBEGIN:STANDARD\r\n\
        DTSTART:19701025T030000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\n\
        END:STANDARD\r\nEND:VTIMEZONE\r\n";

    #[test]
    fn calendar_objects() {
        let event = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{TZ}BEGIN:VEVENT\r\nUID:e1\r\n\
             DTSTART;TZID=Europe/Prague:20261113T100000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        assert_eq!(cal(&event), Some(EntityKind::Event));
        // A task with an alarm: the nested VALARM does not change the kind.
        let todo = "BEGIN:VCALENDAR\nBEGIN:VTODO\nUID:t1\nBEGIN:VALARM\nACTION:DISPLAY\n\
                    END:VALARM\nEND:VTODO\nEND:VCALENDAR\n";
        assert_eq!(cal(todo), Some(EntityKind::Task));
        assert_eq!(
            cal("begin:vcalendar\r\nbegin:vtodo\r\nend:vtodo\r\nend:vcalendar\r\n"),
            Some(EntityKind::Task),
            "names compare without case"
        );
        for skipped in ["VJOURNAL", "VFREEBUSY"] {
            let body = format!(
                "BEGIN:VCALENDAR\r\nBEGIN:{skipped}\r\nUID:x\r\nEND:{skipped}\r\nEND:VCALENDAR\r\n"
            );
            assert_eq!(cal(&body), None, "{skipped}");
        }
        assert_eq!(
            cal(&format!("BEGIN:VCALENDAR\r\n{TZ}END:VCALENDAR\r\n")),
            None
        );
        assert_eq!(cal(""), None);
    }

    #[test]
    fn a_folded_begin_line_is_unfolded() {
        assert_eq!(
            cal("BEGIN:VCALENDAR\r\nBEGIN:VEV\r\n ENT\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"),
            Some(EntityKind::Event)
        );
    }

    #[test]
    fn property_values_that_look_like_components_do_not_count() {
        let body = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nSUMMARY:BEGIN:VEVENT\r\n\
                    DESCRIPTION;X-NOTE=\"a:b\":BEGIN:VEVENT\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        assert_eq!(cal(body), Some(EntityKind::Task));
    }

    #[test]
    fn vcards() {
        let v3 = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jan Novák\r\nN:Novák;Jan;;;\r\nEND:VCARD\r\n";
        assert_eq!(card(v3), Some(EntityKind::Contact));
        let v4 = "BEGIN:VCARD\nVERSION:4.0\nKIND:individual\nFN:Jan\nEND:VCARD\n";
        assert_eq!(card(v4), Some(EntityKind::Contact));
        let group4 = "BEGIN:VCARD\r\nVERSION:4.0\r\nKIND:group\r\nFN:Family\r\n\
                      MEMBER:urn:uuid:03a0e51f-d1aa-4385-8a53-e29025acd8af\r\nEND:VCARD\r\n";
        assert_eq!(card(group4), Some(EntityKind::ContactGroup));
        let apple = "BEGIN:VCARD\r\nVERSION:3.0\r\nN:Family\r\nFN:Family\r\n\
                     X-ADDRESSBOOKSERVER-KIND:group\r\n\
                     X-ADDRESSBOOKSERVER-MEMBER:urn:uuid:1\r\nEND:VCARD\r\n";
        assert_eq!(card(apple), Some(EntityKind::ContactGroup));
        assert_eq!(
            card("BEGIN:VCARD\r\nVERSION:4.0\r\nitem1.kind;VALUE=text:Group\r\nEND:VCARD\r\n"),
            Some(EntityKind::ContactGroup),
            "group prefix, parameters and case"
        );
        assert_eq!(
            card("BEGIN:VCARD\r\nNOTE:KIND:group\r\nEND:VCARD\r\n"),
            Some(EntityKind::Contact),
            "a value is not a property"
        );
        assert_eq!(
            card("\u{feff}BEGIN:VCARD\r\nFN:x\r\nEND:VCARD\r\n"),
            Some(EntityKind::Contact)
        );
        assert_eq!(card("FN:x\r\n"), None);
    }

    #[test]
    fn media_type_decides_the_grammar() {
        let vevent = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(kind(MediaType::Json, vevent), None);
        assert_eq!(card(vevent), None);
        assert_eq!(cal("BEGIN:VCARD\r\nKIND:group\r\nEND:VCARD\r\n"), None);
    }
}
