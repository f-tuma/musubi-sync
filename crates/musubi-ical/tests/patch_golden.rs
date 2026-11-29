//! Golden fixtures of the patch layer (plan K4, chapter 7): a patch of one
//! shared field changes only its lines, and every other byte stays as it was.
//! Each snapshot is the changed region: the lines removed (`-`) and added
//! (`+`) between the unchanged head and tail of the body.

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::event::PatchObject;
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch, Unsupported};
use musubi_model::{Contact, Event, Raw, Task};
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
    let e = refused("events/timed.ics", json!({"alerts": null}));
    assert_eq!(e.fields, ["alerts"]);
    let e = refused("events/timed.ics", json!({"timeZone": "Europe/Berlin"}));
    assert!(e.fields.contains(&"timeZone".to_owned()), "{e:?}");
    let e = refused(
        "events/timed.ics",
        json!({"participants/blake@example.com/name": "B."}),
    );
    assert_eq!(e.fields, ["participants/blake@example.com"]);
    let e = refused("contacts/vcard3_apple.vcf", json!({"photos": null}));
    assert_eq!(e.fields, ["photos"]);
    let e = refused(
        "contacts/vcard3_apple.vcf",
        json!({"emails/0/contexts": ["home"]}),
    );
    assert_eq!(e.fields, ["emails/0"]);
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

/// A series with overrides or EXDATEs keeps its start, zone and rules: the
/// overrides are keyed by the old occurrence times (H1).
#[test]
fn moving_a_series_with_overrides_is_refused() {
    for (patch, fields) in [
        (
            json!({"start": "2026-11-02T10:00:00"}),
            vec!["start", "recurrenceOverrides"],
        ),
        (
            json!({"recurrenceRules": ["FREQ=WEEKLY;COUNT=10;BYDAY=TU"]}),
            vec!["recurrenceRules", "recurrenceOverrides"],
        ),
        (
            json!({"timeZone": "Europe/London"}),
            vec!["timeZone", "recurrenceOverrides"],
        ),
    ] {
        let e = refused("events/series.ics", patch.clone());
        assert_eq!(e.fields, fields, "{patch}");
    }
    let e = refused("tasks/recurring.ics", json!({"due": "2026-11-03T08:00:00"}));
    assert!(
        e.fields.contains(&"recurrenceOverrides".to_owned()),
        "{e:?}"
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

/// The VTIMEZONE of a create, renamed so that the decoder must read its
/// rules (as a POSIX string), gives the tzdb offsets over the years (M4).
fn assert_vtimezone_matches(zone: &str, start: &str, rules: bool) {
    let mut patch = json!({
        "uid": "z@example.com",
        "start": start,
        "timeZone": zone,
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
    });
    if rules {
        patch["recurrenceRules"] = json!(["FREQ=WEEKLY;COUNT=60"]);
    }
    let out = create(patch).unwrap_or_else(|e| panic!("{zone}: {e:?}"));
    let text = String::from_utf8(out.body).expect("utf-8");
    assert!(text.contains(&format!("TZID:{zone}\r\n")), "{text}");
    assert_eq!(event_of(&body_raw(&text)).time_zone.as_deref(), Some(zone));
    let renamed = body_raw(&text.replace(zone, "Musubi Renamed"));
    let item = event_of(&renamed);
    assert_eq!(item.time_zone.as_deref(), Some("/Musubi Renamed"), "{text}");
    let posix = &item.time_zones["/Musubi Renamed"];
    let ours = jiff::tz::TimeZone::posix(posix).expect("posix");
    let tzdb = jiff::tz::TimeZone::get(zone).expect("tzdb");
    let mut t: jiff::Timestamp = "2026-01-01T00:00:00Z".parse().expect("t");
    while t < "2031-01-01T00:00:00Z".parse().expect("t") {
        assert_eq!(
            ours.to_offset(t),
            tzdb.to_offset(t),
            "{zone} at {t}: {posix}"
        );
        t = t
            .checked_add(jiff::SignedDuration::from_hours(24 * 7))
            .expect("t");
    }
}

#[test]
fn a_create_in_a_zone_carries_its_vtimezone() {
    assert_vtimezone_matches("Europe/Prague", "2026-12-01T10:00:00", true);
    assert_vtimezone_matches("America/New_York", "2026-07-01T10:00:00", false);
    assert_vtimezone_matches("Asia/Kolkata", "2026-12-01T10:00:00", true);
    // Ramadan moves the transitions every year: no yearly rule fits.
    let single = json!({
        "uid": "c@example.com",
        "start": "2027-02-10T10:00:00",
        "timeZone": "Africa/Casablanca",
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
    });
    let out = create(single.clone()).expect("explicit transitions");
    let text = String::from_utf8(out.body).expect("utf-8");
    assert!(
        text.contains("TZID:Africa/Casablanca") && !text.contains("RRULE:FREQ=YEARLY"),
        "{text}"
    );
    let mut recurring = single;
    recurring["recurrenceRules"] = json!(["FREQ=WEEKLY"]);
    let e = create(recurring).expect_err("open span");
    assert_eq!(e.fields, ["timeZone", "recurrenceRules"]);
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
