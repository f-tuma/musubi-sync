//! Golden fixtures of the patch layer (plan K4, chapter 7): a patch of one
//! shared field changes only its lines, and every other byte stays as it was.
//! Each snapshot is the changed region: the lines removed (`-`) and added
//! (`+`) between the unchanged head and tail of the body.

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::event::PatchObject;
use musubi_model::patch::diff;
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch, Unsupported};
use musubi_model::{Codec, Contact, Decoded, Event, Raw, Task};
use serde_json::{Value, json};

fn raw(path: &str) -> Raw {
    let path = format!("{}/tests/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
    let body = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let media_type = if path.ends_with(".vcf") {
        MediaType::VCard
    } else {
        MediaType::Calendar
    };
    Raw { media_type, body }
}

fn object(patch: Value) -> PatchObject {
    match patch {
        Value::Object(m) => m,
        _ => panic!("a patch is an object"),
    }
}

fn encode(path: &str, patch: Value) -> Result<Raw, Unsupported> {
    encode_raw(path, &raw(path), patch)
}

fn encode_raw(path: &str, base: &Raw, patch: Value) -> Result<Raw, Unsupported> {
    let base = base.clone();
    let patch = object(patch);
    if path.starts_with("events/") {
        <IcalCodec as CodecWrite<Event>>::encode(Some(&base), &EventPatch(patch))
    } else if path.starts_with("tasks/") {
        <IcalCodec as CodecWrite<Task>>::encode(Some(&base), &TaskPatch(patch))
    } else {
        <VCardCodec as CodecWrite<Contact>>::encode(Some(&base), &ContactPatch(patch))
    }
}

/// The lines of `after` that differ from `before` (a longest-common-
/// subsequence diff): `-` removed, `+` added, `@` the line number in `before`.
fn region(before: &[u8], after: &[u8]) -> String {
    let lines = |b: &[u8]| -> Vec<String> {
        String::from_utf8(b.to_vec())
            .expect("utf-8")
            .split_inclusive('\n')
            .map(str::to_owned)
            .collect()
    };
    let (a, b) = (lines(before), lines(after));
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out, mut hunk) = (0, 0, String::new(), false);
    let show = |l: &str| l.trim_end_matches(['\r', '\n']).to_owned();
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            (i, j, hunk) = (i + 1, j + 1, false);
            continue;
        }
        if !hunk {
            out.push_str(&format!("@{}\n", i + 1));
            hunk = true;
        }
        if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push_str(&format!("-{}\n", show(&a[i])));
            i += 1;
        } else {
            out.push_str(&format!("+{}\n", show(&b[j])));
            j += 1;
        }
    }
    out
}

/// The changed region of `path` under `patch`. The same patch over the CRLF
/// form of the fixture gives the same body in CRLF: the body's line ending
/// is kept, on new lines too.
fn patched(path: &str, patch: Value) -> String {
    let out = encode(path, patch.clone()).unwrap_or_else(|e| panic!("{path}: {e:?}"));
    let lf = String::from_utf8(out.body.clone()).expect("utf-8");
    assert!(!lf.contains('\r'), "{path}: CR in an LF body");
    let mut crlf = raw(path);
    crlf.body = String::from_utf8(crlf.body)
        .expect("utf-8")
        .replace('\n', "\r\n")
        .into_bytes();
    let again = encode_raw(path, &crlf, patch).unwrap_or_else(|e| panic!("{path} CRLF: {e:?}"));
    assert_eq!(
        String::from_utf8(again.body).expect("utf-8"),
        lf.replace('\n', "\r\n"),
        "{path}: the CRLF body"
    );
    region(&raw(path).body, &out.body)
}

macro_rules! golden {
    ($($name:ident: $path:literal, $patch:tt;)*) => {$(
        #[test]
        fn $name() {
            insta::assert_snapshot!(patched($path, json!($patch)));
        }
    )*};
}

golden! {
    event_title: "events/timed.ics", {"title": "Planning review (moved)"};
    event_description: "events/timed.ics", {"description": "Bring, the; numbers.\nAll of them."};
    event_location: "events/timed.ics", {"locations/location/name": "Room 5"};
    event_location_removed: "events/timed.ics", {"locations": null};
    event_start: "events/timed.ics", {"start": "2026-11-11T09:00:00"};
    event_duration: "events/timed.ics", {"duration": "PT2H"};
    event_status: "events/timed.ics", {"status": "confirmed"};
    event_free_busy: "events/timed.ics", {"freeBusyStatus": "busy"};
    event_privacy: "events/timed.ics", {"privacy": "public"};
    event_sequence: "events/timed.ics", {"sequence": 3};
    event_updated: "events/timed.ics", {"updated": "2026-11-20T08:00:00Z"};
    event_partstat: "events/timed.ics", {"participants/blake@example.com/participationStatus": "accepted"};
    event_utc_start: "events/utc.ics", {"start": "2026-11-11T09:00:00"};
    event_all_day_start: "events/all_day.ics", {"start": "2026-12-01T00:00:00"};
    event_floating_title: "events/floating.ics", {"title": "Floating, renamed"};
    event_rule: "events/floating.ics", {"recurrenceRules": ["FREQ=DAILY;COUNT=7"]};
    exception_title: "events/series.ics", {"recurrenceOverrides/2026-11-16T09:00:00/title": "Standup (moved again)"};
    exception_start: "events/series.ics", {"recurrenceOverrides/2026-11-16T09:00:00/start": "2026-11-16T11:00:00"};
    exception_added: "events/series.ics", {"recurrenceOverrides/2026-11-09T09:00:00": {"title": "Standup (long)", "duration": "PT1H"}};
    exception_removed: "events/series.ics", {"recurrenceOverrides/2026-11-16T09:00:00": null};
    exception_cancelled: "events/series.ics", {"recurrenceOverrides/2026-11-16T09:00:00": {"excluded": true}};
    exdate_added: "events/series.ics", {"recurrenceOverrides/2026-11-09T09:00:00": {"excluded": true}};
    exdate_removed: "events/series.ics", {"recurrenceOverrides/2026-11-23T09:00:00": null};
    cancelled_exception_restored: "events/series.ics", {"recurrenceOverrides/2026-11-30T09:00:00": null};
    cancelled_exception_restored_with_changes: "events/series.ics", {"recurrenceOverrides/2026-11-30T09:00:00": {"title": "Standup (back)"}};
    exceptions_only_title: "events/exceptions_only.ics", {"title": "Renamed"};
    task_title: "tasks/child.ics", {"title": "Draft the outline again"};
    task_description: "tasks/child.ics", {"description": null};
    task_start: "tasks/child.ics", {"start": "2026-11-12T10:00:00"};
    task_due: "tasks/child.ics", {"due": "2026-11-14T17:00:00"};
    task_priority: "tasks/child.ics", {"priority": 5};
    task_percent: "tasks/child.ics", {"percentComplete": 80};
    task_progress: "tasks/child.ics", {"progress": "needs-action"};
    task_keywords: "tasks/child.ics", {"keywords": ["Writing", "Q1"]};
    task_completed_at: "tasks/completed.ics", {"progressUpdated": "2026-11-04T16:00:00Z"};
    task_exception_title: "tasks/recurring.ics", {"recurrenceOverrides/2026-11-16T08:00:00/title": "Water the cactus"};
    task_reminder_title: "tasks/apple_reminder.ics", {"title": "Take out the recycling"};
    vcard3_name: "contacts/vcard3_apple.vcf", {"name/full": "Jordan Sample"};
    vcard3_nickname: "contacts/vcard3_apple.vcf", {"nicknames": ["Jojo"]};
    vcard3_title: "contacts/vcard3_apple.vcf", {"titles/0": "Principal Scientist"};
    vcard3_note: "contacts/vcard3_apple.vcf", {"notes/0": "Line one\nline two; and three"};
    vcard3_org: "contacts/vcard3_apple.vcf", {"organizations/0/name": "Example Labs"};
    vcard3_email: "contacts/vcard3_apple.vcf", {"emails/0/address": "jordan@example.org"};
    vcard3_email_removed: "contacts/vcard3_apple.vcf", {"emails/1": null};
    vcard3_email_added: "contacts/vcard3_apple.vcf", {"emails/2": {"address": "j@example.io", "contexts": ["work"]}};
    vcard3_phone: "contacts/vcard3_apple.vcf", {"phones/1/number": "+1 555 0198"};
    vcard3_address: "contacts/vcard3_apple.vcf", {"addresses/0/locality": "Shelbyville"};
    vcard3_link: "contacts/vcard3_apple.vcf", {"links/0/uri": "https://example.com/~jordan"};
    vcard3_updated: "contacts/vcard3_apple.vcf", {"updated": "2026-11-20T08:00:00Z"};
    vcard4_name: "contacts/vcard4.vcf", {"name/full": "Riley Q. Example"};
    vcard4_email: "contacts/vcard4.vcf", {"emails/1/address": "riley@example.net"};
    vcard4_email_added: "contacts/vcard4.vcf", {"emails/2": {"address": "r@example.io", "contexts": ["work"], "pref": 3}};
    vcard4_phone: "contacts/vcard4.vcf", {"phones/0/number": "tel:+1-555-0143"};
    vcard4_title: "contacts/vcard4.vcf", {"titles/0": "Staff Engineer"};
    vcard4_note: "contacts/vcard4.vcf", {"notes": null};
    vcard4_updated: "contacts/vcard4.vcf", {"updated": "2026-11-20T08:00:00Z"};
}

/// A refused patch names the fields it cannot write.
fn refused(path: &str, patch: Value) -> Unsupported {
    match encode(path, patch) {
        Ok(out) => panic!("{path}: written:\n{}", region(&raw(path).body, &out.body)),
        Err(e) => e,
    }
}

#[test]
fn unwritable_fields_are_refused_with_their_names() {
    // A new e-mail alarm would need a recipient the alert does not carry.
    let mail = json!({"trigger": {"@type": "OffsetTrigger", "offset": "-PT5M"}, "action": "email"});
    let e = refused("events/timed.ics", json!({"alerts/4": mail}));
    assert_eq!(e.fields, ["alerts/4/action"]);
    // A participant without an address has no line to stand on.
    let nobody = json!({"name": "N. N.", "roles": {"attendee": true}});
    let e = refused("events/timed.ics", json!({"participants/x": nobody}));
    assert_eq!(e.fields, ["participants/x"]);
    // The bytes of an embedded photo are not in the document: no edit of
    // it would reach the card.
    let e = refused("contacts/vcard3_apple.vcf", json!({"photos": null}));
    assert_eq!(e.fields, ["photos/0"]);
    let e = refused(
        "contacts/vcard3_apple.vcf",
        json!({"emails/0/contexts": ["home"]}),
    );
    assert_eq!(e.fields, ["emails/0"]);
}

/// Shapes `project` keeps that an edit in place did not reach
/// (`project_proptest.rs` found each refused): alarms removed or changed,
/// a participant renamed, added or removed, another zone.
#[test]
fn alarms_participants_and_the_zone_are_rewritten_in_place() {
    let written = |patch: Value| text_of(encode("events/timed.ics", patch).expect("written"));
    let base = text_of(raw("events/timed.ics"));
    let lines = |t: &str, start: &str| t.lines().filter(|l| l.starts_with(start)).count();

    let out = written(json!({"alerts": null}));
    assert_eq!(
        (lines(&base, "BEGIN:VALARM"), lines(&out, "BEGIN:VALARM")),
        (3, 0)
    );
    // One trigger changes; the alarms keep their other lines.
    let quarter =
        json!({"trigger": {"@type": "OffsetTrigger", "offset": "-PT15M"}, "action": "display"});
    let out = written(json!({"alerts/1/trigger/offset": "-PT45M"}));
    assert_eq!(lines(&out, "BEGIN:VALARM"), 3);
    assert!(
        out.contains("TRIGGER:-PT45M") && out.contains("ACTION:EMAIL"),
        "{out}"
    );
    let out = written(json!({"alerts/4": quarter}));
    assert_eq!(lines(&out, "BEGIN:VALARM"), 4);

    let out = written(json!({"participants/blake@example.com/name": "B."}));
    assert!(
        out.contains("ATTENDEE;CN=B.;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:Blake@Example.com"),
        "{out}"
    );
    let dana = json!({"email": "dana@example.com", "name": "Dana", "roles": {"optional": true},
        "participationStatus": "needs-action", "expectReply": true});
    let out = written(
        json!({"participants/dana@example.com": dana, "participants/casey@example.org": null}),
    );
    assert!(
        out.contains("ATTENDEE;CN=Dana;ROLE=OPT-PARTICIPANT;RSVP=TRUE:mailto:dana@example.com"),
        "{out}"
    );
    assert_eq!(
        (lines(&out, "ATTENDEE;"), out.contains("casey")),
        (3, false)
    );

    let out = written(json!({"timeZone": "Europe/Berlin"}));
    assert!(
        out.contains("DTSTART;TZID=Europe/Berlin:20261110T170000"),
        "{out}"
    );
    assert!(
        out.contains("TZID:Europe/Berlin") && !out.contains("Europe/Prague"),
        "{out}"
    );
    assert!(
        out.contains("SUMMARY:") && lines(&out, "BEGIN:VALARM") == 3,
        "{out}"
    );
}

#[test]
fn an_empty_patch_returns_the_body_unchanged() {
    for path in [
        "events/series.ics",
        "tasks/recurring.ics",
        "contacts/vcard4.vcf",
    ] {
        assert_eq!(encode(path, json!({})).expect(path).body, raw(path).body);
    }
}

/// A lift of an edited body is the patch that, encoded over the base,
/// gives that edit back.
#[test]
fn lift_inverts_encode() {
    let base = raw("events/series.ics");
    let item = match <IcalCodec as musubi_model::provider::Codec<Event>>::decode(&base) {
        musubi_model::provider::Decoded::Canonical(i) => i,
        _ => panic!("decodes"),
    };
    let patch =
        json!({"recurrenceOverrides/2026-11-09T09:00:00": {"excluded": true}, "title": "Daily"});
    let edited = encode("events/series.ics", patch).expect("encodes");
    let lifted = <IcalCodec as CodecWrite<Event>>::lift(&item, &edited).expect("lifts");
    let again = <IcalCodec as CodecWrite<Event>>::encode(Some(&base), &lifted).expect("re-encodes");
    assert_eq!(again.body, edited.body);
}

/// A create composes a new body from the patch alone.
#[test]
fn create_from_a_patch() {
    let event = object(json!({
        "uid": "new-1@example.com",
        "title": "Kickoff",
        "start": "2026-12-01T10:00:00",
        "timeZone": "Europe/Prague",
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
    }));
    let out = <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(event)).expect("event");
    insta::assert_snapshot!(String::from_utf8(out.body).expect("utf-8"));
    let card = object(json!({
        "uid": "new-card-1",
        "name": {"full": "Sam Example"},
        "emails": [{"address": "sam@example.com"}],
    }));
    let out = <VCardCodec as CodecWrite<Contact>>::encode(None, &ContactPatch(card)).expect("card");
    insta::assert_snapshot!(String::from_utf8(out.body).expect("utf-8"));
}

/// Bodies as iCloud stores them (K13b: a long historical VTIMEZONE after the
/// components) take the same edits: only the target lines change.
#[test]
fn icloud_rewritten_bodies_are_patched() {
    let dir = format!(
        "{}/../musubi-testkit/fixtures/dav/icloud-k13",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut seen = 0;
    for name in ["a", "b", "c", "d", "e"] {
        let path = format!("{dir}/body.k13-{name}.ics.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let fixture: Value = serde_json::from_str(&text).expect("json");
        let base = Raw {
            media_type: MediaType::Calendar,
            body: fixture["got"].as_str().expect("got").as_bytes().to_vec(),
        };
        let item = match <IcalCodec as musubi_model::provider::Codec<Task>>::decode(&base) {
            musubi_model::provider::Decoded::Canonical(i) => i,
            other => panic!("{path}: {other:?}"),
        };
        let encode = |patch: Value| {
            let out =
                <IcalCodec as CodecWrite<Task>>::encode(Some(&base), &TaskPatch(object(patch)))
                    .unwrap_or_else(|e| panic!("{path}: {e:?}"));
            region(&base.body, &out.body)
        };
        let title = encode(json!({"title": "renamed"}));
        assert!(
            title
                .lines()
                .filter(|l| !l.starts_with('@'))
                .all(|l| l.contains("SUMMARY:")),
            "{path}: {title}"
        );
        for key in item.recurrence_overrides.keys() {
            let pointer = format!("recurrenceOverrides/{key}");
            let changed = encode(json!({ (pointer.clone() + "/title"): "one off" }));
            assert_eq!(
                changed.lines().filter(|l| !l.starts_with('@')).count(),
                2,
                "{path} {key}: {changed}"
            );
            seen += 1;
        }
    }
    assert!(seen > 0, "the fixtures have overrides");
}

/// An encoded line (`CHARSET`, `QUOTED-PRINTABLE`, `ENCODING`) is never
/// rewritten: a value edit on it is refused, and edits elsewhere keep it.
#[test]
fn encoded_lines_are_kept_or_refused() {
    let body = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:enc-1\r\nFN:Ada\r\nN:;Ada;;;\r\n\
                NOTE;CHARSET=UTF-8:caf\u{e9}\r\nTITLE;ENCODING=QUOTED-PRINTABLE:Chef=20de\r\n\
                ORG;QUOTED-PRINTABLE:Caf=C3=A9\r\nEND:VCARD\r\n";
    let base = Raw {
        media_type: MediaType::VCard,
        body: body.as_bytes().to_vec(),
    };
    let encode = |patch: Value| {
        <VCardCodec as CodecWrite<Contact>>::encode(Some(&base), &ContactPatch(object(patch)))
    };
    for pointer in ["notes/0", "titles/0", "organizations/0/name"] {
        assert!(
            encode(json!({ pointer: "X" })).is_err(),
            "{pointer} was rewritten"
        );
    }
    let out = encode(json!({"name/full": "Ada L."})).expect("FN is plain");
    assert_eq!(region(&base.body, &out.body), "@4\n-FN:Ada\n+FN:Ada L.\n");
}

fn event_of(raw: &Raw) -> musubi_model::CalendarEvent {
    match <IcalCodec as musubi_model::provider::Codec<Event>>::decode(raw) {
        musubi_model::provider::Decoded::Canonical(i) => i,
        other => panic!("{other:?}"),
    }
}

fn body_raw(body: &str) -> Raw {
    Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    }
}

/// A moved start whose end falls in the repeated hour after a DST end: a
/// local DTEND would name the first of the two hours, so the end is written
/// as an exact DURATION and reads back as the patched item.
#[test]
fn an_end_in_the_repeated_hour_is_written_as_a_duration() {
    let path = "events/dst_crossing.ics";
    let base = event_of(&raw(path));
    let out = encode(path, json!({"start": "2026-10-24T14:00:00"})).expect("written");
    assert_eq!(
        region(&raw(path).body, &out.body),
        "@8\n-DTSTART;TZID=Europe/Prague:20261024T200000\n-DTEND;TZID=Europe/Prague:20261025T080000\n\
         +DTSTART;TZID=Europe/Prague:20261024T140000\n+DURATION:PT13H\n"
    );
    let after = event_of(&out);
    assert_eq!(after.start.to_string(), "2026-10-24T14:00:00");
    assert_eq!(after.duration, base.duration);
}

/// The overrides of a series that starts at another time are keyed by its
/// new occurrences: a patch that leaves them keyed by the old ones is refused
/// (`series_move.rs` has the moves that are written).
#[test]
fn a_moved_series_with_overrides_at_the_old_times_is_refused() {
    let e = refused("events/series.ics", json!({"start": "2026-11-02T10:00:00"}));
    assert_eq!(e.fields, ["start", "recurrenceOverrides"]);
    let e = refused(
        "tasks/recurring.ics",
        json!({"start": "2026-11-09T09:00:00"}),
    );
    assert_eq!(e.fields, ["start", "recurrenceOverrides"]);
}

/// The occurrences of another rule are at the same times: the overrides stay.
#[test]
fn another_rule_leaves_the_exceptions_alone() {
    let path = "events/series.ics";
    let out = encode(
        path,
        json!({"recurrenceRules": ["FREQ=WEEKLY;COUNT=12;BYDAY=MO"]}),
    );
    assert_eq!(
        region(&raw(path).body, &out.expect("written").body),
        "@25\n-RRULE:FREQ=WEEKLY;COUNT=10;BYDAY=MO\n+RRULE:FREQ=WEEKLY;COUNT=12;BYDAY=MO\n"
    );
}

/// A cancelled exception that comes back is edited in place: its own
/// properties and its SEQUENCE stay (M2).
#[test]
fn a_restored_exception_keeps_its_own_lines() {
    let body = String::from_utf8(raw("events/series.ics").body)
        .expect("utf-8")
        .replace(
            "SUMMARY:Standup\nSTATUS:CANCELLED\n",
            "SUMMARY:Standup\nSTATUS:CANCELLED\nSEQUENCE:4\nX-KEEP:yes\n",
        );
    let base = body_raw(&body);
    let patch = json!({"recurrenceOverrides/2026-11-30T09:00:00": {"title": "Back"}});
    let out = encode_raw("events/series.ics", &base, patch).expect("restores");
    assert_eq!(
        region(&base.body, &out.body),
        "@53\n-SUMMARY:Standup\n-STATUS:CANCELLED\n+SUMMARY:Back\n"
    );
    let item = event_of(&out);
    let back = &item.recurrence_overrides[&"2026-11-30T09:00:00".parse().expect("key")];
    assert_eq!(back.get("sequence"), Some(&json!(4)), "{back:?}");
}

/// A new DESCRIPTION drops the HTML twin that would keep the old text (M3).
#[test]
fn a_description_edit_drops_x_alt_desc() {
    let body = String::from_utf8(raw("events/timed.ics").body)
        .expect("utf-8")
        .replace(
            "LOCATION:Room 4\n",
            "LOCATION:Room 4\nX-ALT-DESC;FMTTYPE=text/html:<p>Quarterly planning</p>\n",
        );
    let base = body_raw(&body);
    let out = encode_raw("events/timed.ics", &base, json!({"description": "New"})).expect("edits");
    let text = String::from_utf8(out.body).expect("utf-8");
    assert!(!text.contains("X-ALT-DESC"), "{text}");
    assert!(text.contains("DESCRIPTION:New\n"), "{text}");
}

fn create(patch: Value) -> Result<Raw, Unsupported> {
    <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(object(patch)))
}

fn text_of(raw: Raw) -> String {
    String::from_utf8(raw.body).expect("utf-8")
}

fn ts(s: &str) -> jiff::Timestamp {
    s.parse().expect("timestamp")
}

/// The offset the VTIMEZONE of `zone` in `text` gives at a time. Every
/// observance's onset is read here; from the last one on, yearly rules go
/// through the decoder under a renamed TZID (as a POSIX string, from the
/// observances with an RRULE), so it reads the rules, not the IANA name.
fn zone_offsets(text: &str, zone: &str) -> Box<dyn Fn(jiff::Timestamp) -> jiff::tz::Offset> {
    let offset = |v: &str| {
        let d =
            |r: std::ops::Range<usize>| v.get(r).map_or(0, |n| n.parse::<i32>().expect("offset"));
        let secs =
            (d(1..3) * 3600 + d(3..5) * 60 + d(5..7)) * if v.starts_with('-') { -1 } else { 1 };
        jiff::tz::Offset::from_seconds(secs).expect("offset")
    };
    let mut onsets = Vec::new();
    let (mut start, mut from) = (None, None);
    let (mut yearly, mut block, mut rule) = (Vec::new(), Vec::new(), false);
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if line == "BEGIN:STANDARD" || line == "BEGIN:DAYLIGHT" || !block.is_empty() {
            block.push(line);
            rule |= line.starts_with("RRULE:");
            if line == "END:STANDARD" || line == "END:DAYLIGHT" {
                if rule {
                    yearly.append(&mut block);
                }
                (block, rule) = (Vec::new(), false);
            }
        }
        if let Some(v) = line
            .strip_prefix("DTSTART:")
            .filter(|_| from.is_none() && start.is_none())
        {
            start = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", v).ok();
        } else if let Some(v) = line.strip_prefix("TZOFFSETFROM:") {
            from = Some(offset(v));
        } else if let (Some(v), Some(s), Some(f)) = (line.strip_prefix("TZOFFSETTO:"), start, from)
        {
            onsets.push((f.to_timestamp(s).expect("onset"), offset(v)));
            (start, from) = (None, None);
        }
    }
    onsets.sort_by_key(|o| o.0);
    let rules = (!yearly.is_empty()).then(|| {
        let a = ["BEGIN:STANDARD", "BEGIN:DAYLIGHT"]
            .iter()
            .filter_map(|k| text.find(k))
            .min()
            .expect("an observance");
        let b = text.find("END:VTIMEZONE").expect("end");
        let only = format!("{}{}\r\n{}", &text[..a], yearly.join("\r\n"), &text[b..]);
        let item = event_of(&body_raw(&only.replace(zone, "Musubi Renamed")));
        assert_eq!(item.time_zone.as_deref(), Some("/Musubi Renamed"), "{only}");
        jiff::tz::TimeZone::posix(&item.time_zones["/Musubi Renamed"]).expect("posix")
    });
    let last = onsets.last().expect("an onset").0;
    Box::new(move |t| match &rules {
        Some(r) if t >= last => r.to_offset(t),
        _ => {
            onsets
                .iter()
                .rev()
                .find(|o| o.0 <= t)
                .expect("an onset before")
                .1
        }
    })
}

/// The VTIMEZONE of `zone` in `text` gives the tzdb offsets from `from` to
/// `to`, checked every six hours (M4).
fn assert_offsets(text: &str, zone: &str, from: &str, to: &str) {
    assert!(text.contains(&format!("TZID:{zone}\r\n")), "{text}");
    assert_eq!(event_of(&body_raw(text)).time_zone.as_deref(), Some(zone));
    let ours = zone_offsets(text, zone);
    let tzdb = jiff::tz::TimeZone::get(zone).expect("tzdb");
    let (mut t, to) = (ts(from), ts(to));
    while t <= to {
        assert_eq!(ours(t), tzdb.to_offset(t), "{zone} at {t}: {text}");
        t = t
            .checked_add(jiff::SignedDuration::from_hours(6))
            .expect("t");
    }
}

fn zoned(zone: &str, start: &str) -> Value {
    json!({
        "uid": "z@example.com",
        "start": start,
        "timeZone": zone,
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
    })
}

#[test]
fn a_create_in_a_zone_carries_its_vtimezone() {
    for (zone, start, rules) in [
        ("Europe/Prague", "2026-12-01T10:00:00", true),
        ("America/New_York", "2026-07-01T10:00:00", false),
        ("Asia/Kolkata", "2026-12-01T10:00:00", true),
    ] {
        let mut patch = zoned(zone, start);
        if rules {
            patch["recurrenceRules"] = json!(["FREQ=WEEKLY;COUNT=60"]);
        }
        let text = text_of(create(patch).unwrap_or_else(|e| panic!("{zone}: {e:?}")));
        assert_offsets(&text, zone, "2026-01-01T00:00:00Z", "2031-01-01T00:00:00Z");
    }
    // Morocco's 2026 transitions (Ramadan, then a fixed +00 from 20
    // September) follow no yearly rule: explicit observances.
    let single = zoned("Africa/Casablanca", "2026-09-10T10:00:00");
    let text = text_of(create(single.clone()).expect("explicit transitions"));
    assert!(!text.contains("RRULE:FREQ=YEARLY"), "{text}");
    assert_offsets(
        &text,
        "Africa/Casablanca",
        "2026-09-10T09:00:00Z",
        "2026-09-10T11:00:00Z",
    );
    // An open series: the 2026 transitions, then the fixed +00.
    let mut recurring = single;
    recurring["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
    let text = text_of(create(recurring).expect("explicit, then fixed"));
    assert_offsets(
        &text,
        "Africa/Casablanca",
        "2026-09-10T09:00:00Z",
        "2056-11-19T00:00:00Z",
    );
}

/// A fixed observance starts before an item before 1970 (and 1601).
#[test]
fn a_create_before_1970_is_covered() {
    for (zone, start) in [
        ("Europe/Prague", "1965-06-01T10:00:00"),
        ("Asia/Kolkata", "1960-03-01T10:00:00"),
    ] {
        let text = text_of(create(zoned(zone, start)).unwrap_or_else(|e| panic!("{zone}: {e:?}")));
        assert!(!text.contains("DTSTART:1970"), "{text}");
        let first = start.replace(['-', ':'], "");
        let onsets: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim_end().strip_prefix("DTSTART:"))
            .filter(|v| v.len() == 15)
            .collect();
        assert!(onsets.iter().all(|o| *o < first.as_str()), "{text}");
        let day = &start[..10];
        assert_offsets(
            &text,
            zone,
            &format!("{day}T00:00:00Z"),
            &format!("{day}T23:00:00Z"),
        );
    }
}

/// A VTIMEZONE this codec wrote follows the item's times: Paraguay left
/// DST in October 2024, so a create in September and a move to November
/// need other observances.
#[test]
fn a_moved_item_gets_its_vtimezone_regenerated() {
    let zone = "America/Asuncion";
    let created = create(zoned(zone, "2024-09-01T10:00:00")).expect("creates");
    let patch = EventPatch(object(json!({"start": "2024-11-01T10:00:00"})));
    let moved = <IcalCodec as CodecWrite<Event>>::encode(Some(&created), &patch).expect("moves");
    let (before, after) = (text_of(created), text_of(moved));
    assert_ne!(before, after);
    assert_offsets(&after, zone, "2024-11-01T12:00:00Z", "2024-11-01T15:00:00Z");
    assert!(
        after.contains("DTSTART;TZID=America/Asuncion:20241101T100000"),
        "{after}"
    );
}

/// An item that becomes a series needs its zone over the series: Cairo
/// follows no yearly rule, so an open series gets every transition tzdb
/// has up to the horizon (30 years past the item's stamp) and none after,
/// a bounded one a VTIMEZONE over its occurrences. An edit of the series
/// writes the VTIMEZONE anew, counted from that edit.
#[test]
fn a_new_series_rebuilds_its_vtimezone() {
    let zone = "Africa/Cairo";
    let created = create(zoned(zone, "2026-12-01T10:00:00")).expect("creates");
    let rules = |r: &str| EventPatch(object(json!({"recurrenceRules": [r]})));
    let open = <IcalCodec as CodecWrite<Event>>::encode(Some(&created), &rules("FREQ=WEEKLY"))
        .expect("open series");
    let text = text_of(open.clone());
    assert_offsets(&text, zone, "2026-12-01T00:00:00Z", "2056-11-01T00:00:00Z");
    assert!(
        !text.contains("RRULE:FREQ=YEARLY"),
        "no rule is guessed: {text}"
    );
    let last = |t: &str| {
        let onsets = t.lines().filter_map(|l| l.strip_prefix("DTSTART:"));
        onsets.map(str::to_owned).max().expect("an observance")
    };
    assert!(last(&text).starts_with("2056"), "{}", last(&text));
    // Edited ten years on, the same series is covered ten years further.
    let later = EventPatch(object(json!({
        "title": "Still on", "duration": "PT2H", "updated": "2036-12-01T10:00:00Z",
    })));
    let edited = <IcalCodec as CodecWrite<Event>>::encode(Some(&open), &later).expect("edited");
    let text = text_of(edited);
    assert!(last(&text).starts_with("2066"), "{}", last(&text));
    assert_offsets(&text, zone, "2026-12-01T00:00:00Z", "2066-11-01T00:00:00Z");
    let out =
        <IcalCodec as CodecWrite<Event>>::encode(Some(&created), &rules("FREQ=WEEKLY;COUNT=40"))
            .expect("bounded series");
    assert_offsets(
        &text_of(out),
        zone,
        "2026-12-01T00:00:00Z",
        "2027-09-08T00:00:00Z",
    );
}

fn vtimezone_of(t: &str) -> String {
    let (a, b) = (
        t.find("BEGIN:VTIMEZONE").expect("begin"),
        t.find("END:VTIMEZONE").expect("end"),
    );
    t[a..b].to_owned()
}

fn moved(base: &Raw, start: &str) -> Result<Raw, Unsupported> {
    let patch = EventPatch(object(json!({"start": start})));
    <IcalCodec as CodecWrite<Event>>::encode(Some(base), &patch)
}

/// A VTIMEZONE from elsewhere that matches tzdb over the moved item stays
/// byte for byte.
#[test]
fn a_client_vtimezone_is_left_alone() {
    let body = text_of(raw("events/timed.ics"));
    let out = moved(&body_raw(&body), "2027-03-01T10:00:00").expect("moves");
    assert_eq!(vtimezone_of(&text_of(out)), vtimezone_of(&body));
}

/// A VTIMEZONE not recognised as ours is checked against tzdb when the item
/// moves: a wrong client offset, or a generated one changed by a byte (a
/// tzdb or format change does that) that is stale for the new start.
#[test]
fn an_unrecognised_vtimezone_is_checked_when_the_item_moves() {
    let body = text_of(raw("events/timed.ics")).replacen("TZOFFSETTO:+0100", "TZOFFSETTO:+0300", 1);
    // A wrong VTIMEZONE under the item's IANA name is replaced by ours.
    let out = text_of(moved(&body_raw(&body), "2027-03-01T10:00:00").expect("regenerated"));
    assert_ne!(vtimezone_of(&out), vtimezone_of(&body));
    let crlf = out.replace("\r\n", "\n").replace('\n', "\r\n");
    assert_offsets(
        &crlf,
        "Europe/Prague",
        "2027-03-01T00:00:00Z",
        "2027-03-02T00:00:00Z",
    );
    // Under a Windows name it is client data that is not rewritten.
    let windows = body.replace("Europe/Prague", "W. Europe Standard Time");
    let e = moved(&body_raw(&windows), "2027-03-01T10:00:00").expect_err("wrong offset");
    assert_eq!(e.fields, ["start", "timeZone"]);
    let created =
        text_of(create(zoned("America/Asuncion", "2024-09-01T10:00:00")).expect("creates"));
    assert!(created.contains("TZNAME:-04"), "{created}");
    let mutated = created.replacen("TZNAME:-04", "TZNAME:PYT", 1);
    let out = text_of(moved(&body_raw(&mutated), "2024-11-01T10:00:00").expect("stale"));
    assert_ne!(vtimezone_of(&out), vtimezone_of(&mutated));
    let out = moved(&body_raw(&mutated), "2024-09-02T10:00:00").expect("still matches");
    assert_eq!(vtimezone_of(&text_of(out)), vtimezone_of(&mutated));
}

/// An open series is checked 30 years past its last modification, not its
/// start: these zones changed their rules after 1972.
#[test]
fn an_old_open_series_is_checked_up_to_now() {
    for zone in [
        "America/Indiana/Indianapolis",
        "Pacific/Apia",
        "Pacific/Fakaofo",
    ] {
        let mut patch = zoned(zone, "1972-03-01T10:00:00");
        patch["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
        match create(patch) {
            Ok(out) => assert_offsets(
                &text_of(out),
                zone,
                "2026-01-01T00:00:00Z",
                "2036-01-01T00:00:00Z",
            ),
            Err(e) => assert_eq!(e.fields, ["timeZone", "recurrenceRules"], "{zone}"),
        }
    }
}

/// An open series that started before its zone's current rules gets
/// explicit transitions up to them, then the yearly rules: its offsets
/// match tzdb from its start to the horizon.
#[test]
fn an_old_open_series_gets_explicit_then_yearly_observances() {
    for (zone, start) in [
        ("America/New_York", "2005-03-01T10:00:00"),
        ("America/Mexico_City", "2021-03-01T10:00:00"),
        ("Australia/Sydney", "2000-03-01T10:00:00"),
        ("Europe/Moscow", "2010-03-01T10:00:00"),
    ] {
        let mut patch = zoned(zone, start);
        patch["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
        let text = text_of(create(patch).unwrap_or_else(|e| panic!("{zone}: {e:?}")));
        assert_offsets(
            &text,
            zone,
            &format!("{}Z", &start[..19]),
            "2056-11-19T00:00:00Z",
        );
    }
    // DST ends there for good in November 2026: a fixed offset after it.
    for zone in ["America/Vancouver", "America/Edmonton", "America/Winnipeg"] {
        for start in ["2005-03-01T10:00:00", "2026-12-01T10:00:00"] {
            let mut patch = zoned(zone, start);
            patch["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
            let text = text_of(create(patch).unwrap_or_else(|e| panic!("{zone} {start}: {e:?}")));
            assert_offsets(&text, zone, &format!("{start}Z"), "2056-11-19T00:00:00Z");
        }
    }
    // No yearly rule: every transition up to the horizon.
    for zone in ["Africa/Cairo", "America/Santiago", "America/Nuuk"] {
        let mut patch = zoned(zone, "2026-12-01T10:00:00");
        patch["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
        let text = text_of(create(patch).unwrap_or_else(|e| panic!("{zone}: {e:?}")));
        assert_offsets(&text, zone, "2026-12-01T10:00:00Z", "2056-11-01T00:00:00Z");
    }
}

/// A body with a VTIMEZONE that carries only current rules from 1970, as
/// Thunderbird, Outlook and Google exports do.
fn current_rules_body(zone: &str, start: &str, rule: Option<&str>) -> Raw {
    let (std, dst) = match zone {
        "America/New_York" => (
            ("-0400", "-0500", "1101T020000", "11;BYDAY=1SU"),
            ("-0500", "-0400", "0308T020000", "3;BYDAY=2SU"),
        ),
        // Vancouver before its 2026 end of DST.
        "America/Vancouver" => (
            ("-0700", "-0800", "1101T020000", "11;BYDAY=1SU"),
            ("-0800", "-0700", "0308T020000", "3;BYDAY=2SU"),
        ),
        // Mexico before 2022: DST from the first Sunday of April.
        "America/Mexico_City" => (
            ("-0500", "-0600", "1025T020000", "10;BYDAY=-1SU"),
            ("-0600", "-0500", "0405T020000", "4;BYDAY=1SU"),
        ),
        _ => (
            ("+0200", "+0100", "1025T030000", "10;BYDAY=-1SU"),
            ("+0100", "+0200", "0329T020000", "3;BYDAY=-1SU"),
        ),
    };
    let obs = |kind: &str, (from, to, at, by): (&str, &str, &str, &str)| {
        format!(
            "BEGIN:{kind}\r\nTZOFFSETFROM:{from}\r\nTZOFFSETTO:{to}\r\nDTSTART:1970{at}\r\nRRULE:FREQ=YEARLY;BYMONTH={by}\r\nEND:{kind}\r\n"
        )
    };
    let rule = rule.map(|r| format!("RRULE:{r}\r\n")).unwrap_or_default();
    body_raw(&format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//current rules//EN\r\nBEGIN:VTIMEZONE\r\nTZID:{zone}\r\n{}{}END:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:cr@example.com\r\nDTSTAMP:20261108T101500Z\r\nDTSTART;TZID={zone}:{}\r\nDURATION:PT1H\r\n{rule}SUMMARY:Weekly\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        obs("DAYLIGHT", dst),
        obs("STANDARD", std),
        start.replace(['-', ':'], ""),
    ))
}

/// A client VTIMEZONE is checked where an edit may make it wrong: the newly
/// covered past and everything from the base's earliest stamp on. One that
/// fails there under the item's IANA name is replaced by the generated one.
#[test]
fn a_client_vtimezone_is_kept_or_replaced_over_the_new_span() {
    let encode = |base: &Raw, patch: Value| {
        <IcalCodec as CodecWrite<Event>>::encode(Some(base), &EventPatch(object(patch)))
    };
    let ny = current_rules_body(
        "America/New_York",
        "2005-03-01T10:00:00",
        Some("FREQ=WEEKLY"),
    );
    let block = vtimezone_of(&text_of(ny.clone()));
    let out =
        encode(&ny, json!({"start": "2005-03-08T10:00:00"})).expect("a move within the series");
    assert_eq!(vtimezone_of(&text_of(out)), block);
    let out = encode(
        &ny,
        json!({"recurrenceRules": ["FREQ=WEEKLY;UNTIL=20261201T000000Z"]}),
    )
    .expect("split");
    assert_eq!(vtimezone_of(&text_of(out)), block);
    let prague = current_rules_body("Europe/Prague", "1990-03-01T10:00:00", Some("FREQ=WEEKLY"));
    encode(&prague, json!({"duration": "PT2H"})).expect("a longer occurrence");
    // A VTIMEZONE wrong where the edit puts occurrences is replaced by the
    // generated one (its TZID is the item's IANA zone).
    let regenerated = |base: &Raw, patch: Value, zone: &str, from: &str, to: &str| {
        let out = text_of(encode(base, patch).unwrap_or_else(|e| panic!("{zone}: {e:?}")));
        assert_ne!(vtimezone_of(&out), vtimezone_of(&text_of(base.clone())));
        assert_offsets(&out, zone, from, to);
    };
    // Mexico has had no DST since 2022: occurrences moved to June.
    let mexico = current_rules_body(
        "America/Mexico_City",
        "2020-01-10T10:00:00",
        Some("FREQ=YEARLY"),
    );
    let (mx, end) = ("America/Mexico_City", "2056-11-01T00:00:00Z");
    regenerated(
        &mexico,
        json!({"start": "2020-06-10T10:00:00"}),
        mx,
        "2020-06-10T00:00:00Z",
        end,
    );
    regenerated(
        &mexico,
        json!({"recurrenceRules": ["FREQ=WEEKLY"]}),
        mx,
        "2020-01-10T00:00:00Z",
        end,
    );
    // A far-future LAST-MODIFIED does not shrink the check of the future.
    let bounded = current_rules_body(
        "America/Mexico_City",
        "2020-01-10T10:00:00",
        Some("FREQ=YEARLY;UNTIL=20400101T000000Z"),
    );
    let future =
        text_of(bounded).replacen("DTSTAMP:", "LAST-MODIFIED:20991231T000000Z\r\nDTSTAMP:", 1);
    let end = "2039-12-01T00:00:00Z";
    regenerated(
        &body_raw(&future),
        json!({"start": "2020-06-10T10:00:00"}),
        mx,
        "2020-06-10T00:00:00Z",
        end,
    );
    // Vancouver ends DST in November 2026: a VTIMEZONE written before.
    let vancouver = current_rules_body(
        "America/Vancouver",
        "2025-03-01T10:00:00",
        Some("FREQ=WEEKLY"),
    );
    let (va, end) = ("America/Vancouver", "2056-11-01T00:00:00Z");
    regenerated(
        &vancouver,
        json!({"start": "2025-03-01T11:00:00"}),
        va,
        "2025-03-01T00:00:00Z",
        end,
    );
    regenerated(
        &vancouver,
        json!({"duration": "PT2H"}),
        va,
        "2025-03-01T00:00:00Z",
        end,
    );
    let single = current_rules_body("America/Vancouver", "2026-06-01T10:00:00", None);
    let out = text_of(moved(&single, "2027-12-01T10:00:00").expect("a move ahead"));
    assert_offsets(&out, va, "2027-12-01T00:00:00Z", "2027-12-02T00:00:00Z");
    // 2005 kept the April start of DST: on 20 March New York was at -05.
    let single = current_rules_body("America/New_York", "2026-06-01T10:00:00", None);
    let out = text_of(moved(&single, "2005-03-20T10:00:00").expect("a move back"));
    assert_offsets(
        &out,
        "America/New_York",
        "2005-03-20T00:00:00Z",
        "2005-03-21T00:00:00Z",
    );
}

/// A rule is client text: one that is no recurrence rule is refused, never
/// a panic.
#[test]
fn a_malformed_rule_is_refused() {
    let mut patch = zoned("Europe/Prague", "2026-12-01T10:00:00");
    patch["recurrenceRules"] = json!(["FREQ=DAILY;UNTIL=2027010é"]);
    let e = create(patch).expect_err("not a rule");
    assert!(e.fields.contains(&"recurrenceRules".to_owned()), "{e:?}");
}

/// A time that replaces another keeps the zone form of the body (its
/// Windows TZID and VTIMEZONE), never a bare IANA TZID (M4).
#[test]
fn a_replacing_time_keeps_the_body_s_tzid() {
    let body = String::from_utf8(raw("tasks/child.ics").body)
        .expect("utf-8")
        .replace("Europe/Prague", "\"W. Europe Standard Time\"")
        .replace("DUE;TZID=\"W. Europe Standard Time\":20261113T170000\n", "");
    let base = body_raw(&body);
    let patch = json!({"start": null, "due": "2026-11-14T17:00:00"});
    let out = <IcalCodec as CodecWrite<Task>>::encode(Some(&base), &TaskPatch(object(patch)))
        .expect("moves");
    let text = String::from_utf8(out.body).expect("utf-8");
    assert!(
        text.contains("DUE;TZID=\"W. Europe Standard Time\":20261114T170000"),
        "{text}"
    );
}

/// The form and zone of a task's times go with its last time and come with
/// its first: without a time they say nothing, so nothing keeps them.
#[test]
fn the_form_of_a_task_s_times_goes_and_comes_with_them() {
    let encode = <IcalCodec as CodecWrite<Task>>::encode;
    let task = |raw: &Raw| match <IcalCodec as Codec<Task>>::decode(raw) {
        Decoded::Canonical(t) => t,
        d => panic!("no task: {d:?}"),
    };
    let body = |due: &str| {
        body_raw(&format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VTODO\r\nUID:u\r\n\
             DTSTAMP:20260101T000000Z\r\nSUMMARY:t\r\n{due}END:VTODO\r\nEND:VCALENDAR\r\n"
        ))
    };
    for (due, back) in [
        ("DUE;VALUE=DATE:20261201\r\n", "2026-12-01T00:00:00"),
        ("DUE:20261201T100000Z\r\n", "2026-12-01T10:00:00"),
    ] {
        let base = body(due);
        let mut entity = task(&base);
        entity.due = None;
        let projected = <IcalCodec as CodecWrite<Task>>::project(&entity);
        let of = |t: &musubi_model::CalendarTask| serde_json::to_value(t).expect("json");
        let patch = diff(&object(of(&task(&base))), &object(of(&projected)));
        let bare = encode(Some(&base), &TaskPatch(patch.clone())).expect("no due date");
        assert!(!text_of(bare.clone()).contains("DUE"), "{patch:?}");
        assert_eq!(task(&bare), projected);
        entity.due = Some(back.parse().expect("a time"));
        let again = diff(&object(of(&projected)), &object(of(&entity)));
        let again = encode(Some(&bare), &TaskPatch(again)).expect("a due date");
        assert!(text_of(again.clone()).contains(due), "{}", text_of(again));
    }
}

/// Members the create path does not write, with the reason (M5): the rest
/// of each fixture's projection is created from the patch alone.
const NOT_CREATED: &[(&str, &[&str])] = &[
    // RELATED-TO is not written.
    ("tasks/child.ics", &["relatedTo"]),
    // Kinds other than individual, anniversaries, online services and
    // photos are not written to vCard. A label needs an Apple group
    // (`itemN.X-ABLabel`); a new card is vCard 3, where only `pref: 1` has a
    // form.
    ("contacts/org.vcf", &["kind"]),
    (
        "contacts/vcard3_apple.vcf",
        &[
            "anniversaries",
            "onlineServices",
            "photos",
            "emails/1",
            "phones/1",
            "links/0",
        ],
    ),
    (
        "contacts/vcard4.vcf",
        &["anniversaries", "photos", "emails/1", "addresses/0"],
    ),
    // An item made only of exceptions has no master to create; attendees
    // are the organizer flow of K8.
    (
        "events/exceptions_only.ics",
        &["recurrenceId", "recurrenceIdTimeZone", "participants"],
    ),
    // EMAIL alarms need a recipient; attendees are the organizer flow of K8.
    ("events/timed.ics", &["alerts", "participants"]),
    // RDATEs are not written.
    (
        "events/series.ics",
        &["recurrenceOverrides/2026-11-25T09:00:00"],
    ),
    ("events/rdate_moved.ics", &["recurrenceOverrides"]),
    ("events/rdate_period.ics", &["recurrenceOverrides"]),
    // Custom zones are not written.
    ("events/zone_custom.ics", &["timeZone", "timeZones"]),
    ("events/zone_fixed_offset.ics", &["timeZone", "timeZones"]),
    ("events/zone_unconvertible.ics", &["timeZone", "timeZones"]),
];

#[test]
fn every_fixture_is_created_from_its_projection() {
    let dir = format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR"));
    let mut failures = Vec::new();
    for kind in ["events", "tasks", "contacts"] {
        let mut names: Vec<_> = std::fs::read_dir(format!("{dir}/{kind}"))
            .expect("dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("name"))
            .collect();
        names.sort();
        for name in names {
            let path = format!("{kind}/{name}");
            let base = raw(&path);
            let strip = NOT_CREATED
                .iter()
                .find(|(p, _)| *p == path)
                .map_or(&[][..], |(_, s)| *s);
            let result = match kind {
                "events" => create_from::<Event, IcalCodec>(&base, strip),
                "tasks" => create_from::<Task, IcalCodec>(&base, strip),
                _ => create_from::<Contact, VCardCodec>(&base, strip),
            };
            match result {
                None => {}
                Some(Ok(())) => {}
                Some(Err(e)) => failures.push(format!("{path}: {e:?}")),
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A create from the canonical JSON of `base` without `strip`, or `None`
/// when the fixture does not decode to one item of `K`.
fn create_from<K, C>(base: &Raw, strip: &[&str]) -> Option<Result<(), Unsupported>>
where
    K: musubi_model::write::KindWrite,
    C: CodecWrite<K>,
{
    let musubi_model::provider::Decoded::Canonical(item) = C::decode(base) else {
        return None;
    };
    let Ok(Value::Object(mut m)) = serde_json::to_value(C::project(&item)) else {
        panic!("canonical JSON is an object");
    };
    for s in strip {
        match s.split_once('/') {
            Some((member, key)) => match m.get_mut(member) {
                Some(Value::Object(o)) => {
                    o.remove(key);
                }
                Some(Value::Array(a)) => {
                    a.remove(key.parse::<usize>().expect("an index"));
                }
                _ => panic!("{s} is not in the projection"),
            },
            None => {
                m.remove(*s);
            }
        }
    }
    // The engine stamps every create (plan K7): `encode` has no clock for DTSTAMP.
    m.entry("updated").or_insert(json!("2026-11-29T12:00:00Z"));
    let patch: K::Patch = serde_json::from_value(Value::Object(m)).expect("a patch");
    Some(C::encode(None, &patch).map(|_| ()))
}

fn name(order: &[(&str, &str)]) -> Value {
    let components: Vec<Value> = order
        .iter()
        .map(|(kind, value)| json!({ "kind": kind, "value": value }))
        .collect();
    json!({ "components": components, "full": "Ada Lovelace" })
}

/// `N` keeps no order of the components: a name in any order is written
/// and decodes in `N`'s (surname, given).
#[test]
fn name_components_round_trip_in_either_order() {
    let given_first = [("given", "Ada"), ("surname", "Lovelace")];
    let surname_first = [("surname", "Lovelace"), ("given", "Ada")];
    for (create, update) in [(given_first, surname_first), (surname_first, given_first)] {
        let card = object(json!({ "uid": "n-1", "name": name(&create) }));
        let raw = <VCardCodec as CodecWrite<Contact>>::encode(None, &ContactPatch(card))
            .unwrap_or_else(|e| panic!("create {create:?}: {e}"));
        let mut changed = update;
        changed[0].1 = if changed[0].0 == "given" {
            "Augusta"
        } else {
            "Byron"
        };
        let patch = object(json!({ "name": name(&changed) }));
        let raw = <VCardCodec as CodecWrite<Contact>>::encode(Some(&raw), &ContactPatch(patch))
            .unwrap_or_else(|e| panic!("update {changed:?}: {e}"));
        let decoded = match <VCardCodec as musubi_model::provider::Codec<Contact>>::decode(&raw) {
            musubi_model::provider::Decoded::Canonical(c) => c,
            _ => panic!("decodes"),
        };
        let kinds: Vec<Value> = serde_json::to_value(&decoded.name.expect("name").components)
            .expect("json")
            .as_array()
            .expect("list")
            .iter()
            .map(|c| c["kind"].clone())
            .collect();
        assert_eq!(kinds, [json!("surname"), json!("given")]);
    }
}
