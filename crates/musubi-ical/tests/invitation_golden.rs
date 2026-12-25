//! An invitation to some occurrences of a series is a calendar object of
//! exceptions only: components with a `RECURRENCE-ID` and no master. An
//! edit of one occurrence changes only the lines of its component that the
//! edit names, byte for byte; a VTIMEZONE that does not match tzdb over the
//! edited span stays untouched while the edit keeps its local times in it,
//! and the edit is refused where it would need that VTIMEZONE to be right.

use musubi_ical::IcalCodec;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch, Unsupported};
use musubi_model::{CalendarEvent, Event, Raw};
use proptest::prelude::*;
use serde_json::{Value, json};

fn body(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/events/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn raw(body: &str) -> Raw {
    Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    }
}

fn decoded(body: &str) -> CalendarEvent {
    match <IcalCodec as Codec<Event>>::decode(&raw(body)) {
        Decoded::Canonical(e) => e,
        other => panic!("{other:?}"),
    }
}

fn encode(base: &str, patch: Value) -> Result<String, Unsupported> {
    let Value::Object(patch) = patch else {
        panic!("a patch is an object")
    };
    let out = <IcalCodec as CodecWrite<Event>>::encode(Some(&raw(base)), &EventPatch(patch))?;
    Ok(String::from_utf8(out.body).expect("utf-8"))
}

/// `base` with each `(old, new)` replaced once.
fn replaced(base: &str, swaps: &[(&str, &str)]) -> String {
    let mut out = base.to_owned();
    for (old, new) in swaps {
        assert_eq!(out.matches(old).count(), 1, "{old:?} once in {base}");
        out = out.replacen(old, new, 1);
    }
    out
}

/// Each edit gives exactly the base with the named lines swapped, in LF
/// and in CRLF.
fn assert_edit(name: &str, patch: Value, swaps: &[(&str, &str)]) {
    let base = body(name);
    let out = encode(&base, patch.clone()).unwrap_or_else(|e| panic!("{name} {patch}: {e:?}"));
    assert_eq!(out, replaced(&base, swaps), "{name} {patch}");
    let crlf = base.replace('\n', "\r\n");
    let out = encode(&crlf, patch.clone()).unwrap_or_else(|e| panic!("{name} CRLF: {e:?}"));
    assert_eq!(
        out,
        replaced(&base, swaps).replace('\n', "\r\n"),
        "{name} CRLF {patch}"
    );
}

#[test]
fn a_google_invitation_to_one_occurrence_is_edited_in_place() {
    let name = "invite_google.ics";
    assert_edit(
        name,
        json!({"participants/blake@example.com/participationStatus": "accepted"}),
        &[(
            "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=\n TRUE;CN=blake@example.com;X-NUM-GUESTS=0:mailto:blake@example.com\n",
            "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=ACCEPTED;RSVP=TRUE\n ;CN=blake@example.com;X-NUM-GUESTS=0:mailto:blake@example.com\n",
        )],
    );
    assert_edit(
        name,
        json!({"title": "Design review (notes)"}),
        &[("SUMMARY:Design review\n", "SUMMARY:Design review (notes)\n")],
    );
    // Across the DST start of 14 March: the VTIMEZONE matches tzdb and stays.
    assert_edit(
        name,
        json!({"start": "2027-03-18T09:30:00"}),
        &[
            (
                "DTSTART;TZID=America/New_York:20270311T093000\n",
                "DTSTART;TZID=America/New_York:20270318T093000\n",
            ),
            (
                "DTEND;TZID=America/New_York:20270311T100000\n",
                "DTEND;TZID=America/New_York:20270318T100000\n",
            ),
        ],
    );
}

#[test]
fn an_outlook_invitation_to_one_occurrence_is_edited_in_place() {
    let name = "invite_outlook.ics";
    assert_edit(
        name,
        json!({"participants/blake@example.com/participationStatus": "accepted"}),
        &[(
            "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;CN=Blake:mailto:blake@example.com\n",
            "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=ACCEPTED;RSVP=TRUE;CN=Blake:mailto:b\n lake@example.com\n",
        )],
    );
    assert_edit(
        name,
        json!({"duration": "PT45M"}),
        &[(
            "DTEND;TZID=W. Europe Standard Time:20261209T113000\n",
            "DTEND;TZID=W. Europe Standard Time:20261209T114500\n",
        )],
    );
    // The Windows zone matches tzdb's Europe/Berlin over the new span.
    assert_edit(
        name,
        json!({"start": "2027-07-14T09:00:00"}),
        &[
            (
                "DTSTART;TZID=W. Europe Standard Time:20261209T110000\n",
                "DTSTART;TZID=W. Europe Standard Time:20270714T090000\n",
            ),
            (
                "DTEND;TZID=W. Europe Standard Time:20261209T113000\n",
                "DTEND;TZID=W. Europe Standard Time:20270714T093000\n",
            ),
        ],
    );
}

/// A VTIMEZONE with a name and rules of its own: the item keeps its times
/// in it, so a move writes local times in that zone and leaves its lines.
#[test]
fn a_custom_zone_stays_untouched_by_a_move() {
    let name = "invite_custom_zone.ics";
    let base = body(name);
    let patch = json!({"start": "2027-10-10T09:00:00"});
    assert_edit(
        name,
        patch.clone(),
        &[
            (
                "DTSTART;TZID=Atlantis Standard Time:20261209T110000\n",
                "DTSTART;TZID=Atlantis Standard Time:20271010T090000\n",
            ),
            (
                "DTEND;TZID=Atlantis Standard Time:20261209T113000\n",
                "DTEND;TZID=Atlantis Standard Time:20271010T093000\n",
            ),
        ],
    );
    let (before, after) = (
        decoded(&base),
        decoded(&encode(&base, patch).expect("moved")),
    );
    assert_eq!(after.time_zones, before.time_zones);
    assert_eq!(after.time_zone, before.time_zone);
}

/// A Windows zone whose rules differ from tzdb's over the new span (its
/// summer time ending in September) is never rewritten under its name: the
/// move is refused, naming the zone. Edits within the span it matches, and
/// edits of no time, are written.
#[test]
fn an_unmatched_windows_zone_refuses_a_move_out_of_its_span() {
    let base = body("invite_outlook.ics").replace("BYMONTH=10", "BYMONTH=9");
    let e = encode(&base, json!({"start": "2027-10-10T09:00:00"})).expect_err("refused");
    assert!(e.fields.contains(&"timeZone".to_owned()), "{e:?}");
    let out = encode(&base, json!({"start": "2026-12-10T09:00:00"})).expect("same offsets");
    assert_eq!(
        out,
        replaced(
            &base,
            &[
                (
                    "DTSTART;TZID=W. Europe Standard Time:20261209T110000\n",
                    "DTSTART;TZID=W. Europe Standard Time:20261210T090000\n",
                ),
                (
                    "DTEND;TZID=W. Europe Standard Time:20261209T113000\n",
                    "DTEND;TZID=W. Europe Standard Time:20261210T093000\n",
                ),
            ]
        )
    );
    let out = encode(&base, json!({"title": "Renamed"})).expect("no time");
    assert_eq!(
        out,
        replaced(
            &base,
            &[(
                "SUMMARY;LANGUAGE=en-US:Weekly sync\n",
                "SUMMARY;LANGUAGE=en-US:Renamed\n"
            )]
        )
    );
}

/// With two occurrences, an edit of the later one stays in its component;
/// one that is excluded is cancelled in place, and comes back with its
/// override.
#[test]
fn one_of_two_occurrences_is_edited_in_its_component() {
    let name = "exceptions_only.ics";
    let key = "recurrenceOverrides/2026-12-10T15:00:00";
    assert_edit(
        name,
        json!({format!("{key}/title"): "Sync (moved)"}),
        &[("SUMMARY:Sync (later)\n", "SUMMARY:Sync (moved)\n")],
    );
    assert_edit(
        name,
        json!({format!("{key}/start"): "2026-12-10T17:00:00"}),
        &[("DTSTART:20261210T160000Z\n", "DTSTART:20261210T170000Z\n")],
    );
    let cancel = "ORGANIZER:mailto:alex@example.com\nEND:VEVENT\nBEGIN:VEVENT\n";
    let cancelled =
        "ORGANIZER:mailto:alex@example.com\nSTATUS:CANCELLED\nEND:VEVENT\nBEGIN:VEVENT\n";
    assert_edit(
        name,
        json!({key: {"excluded": true}}),
        &[(cancel, cancelled)],
    );
    let base = replaced(&body(name), &[(cancel, cancelled)]);
    let back = json!({key: {"title": "Sync (later)", "start": "2026-12-10T16:00:00"}});
    assert_eq!(encode(&base, back).expect("restored"), body(name));
    // Without an override no rule makes the occurrence: its component goes.
    let gone = encode(&body(name), json!({key: null})).expect("removed");
    let later = body(name);
    let (a, b) = (
        later.find("BEGIN:VEVENT").expect("one"),
        later.find("END:VEVENT\n").expect("end"),
    );
    assert_eq!(
        gone,
        format!("{}{}", &later[..a], &later[b + "END:VEVENT\n".len()..])
    );
}

/// What needs a master is refused, naming its member: a new occurrence and
/// a rule.
#[test]
fn what_needs_a_master_is_refused() {
    let base = body("exceptions_only.ics");
    let key = "recurrenceOverrides/2026-12-17T15:00:00";
    let e = encode(&base, json!({key: {"title": "Another"}})).expect_err("refused");
    assert_eq!(e.fields, vec![key.to_owned()]);
    for rule in ["recurrenceRules", "excludedRecurrenceRules"] {
        let e = encode(&base, json!({rule: ["FREQ=WEEKLY"]})).expect_err("refused");
        assert_eq!(e.fields, vec![rule.to_owned()]);
    }
}

const INVITATIONS: &[&str] = &[
    "exceptions_only.ics",
    "invite_custom_zone.ics",
    "invite_google.ics",
    "invite_outlook.ics",
];

/// A random edit of one occurrence of an invitation.
fn edit() -> impl Strategy<Value = (Option<&'static str>, String, Value)> {
    let text = "[A-Za-z0-9 ,;:]{1,40}".prop_map(Value::from);
    let time = (1i8..29, 6i8..20).prop_map(|(d, h)| json!(format!("2027-02-{d:02}T{h:02}:15:00")));
    let partstat = prop::sample::select(vec!["accepted", "declined", "tentative"]);
    prop_oneof![
        text.clone().prop_map(|v| (None, "title".to_owned(), v)),
        text.clone()
            .prop_map(|v| (None, "description".to_owned(), v)),
        time.clone().prop_map(|v| (None, "start".to_owned(), v)),
        prop::sample::select(vec!["PT15M", "PT1H", "PT2H30M"]).prop_map(|v| (
            None,
            "duration".to_owned(),
            json!(v)
        )),
        partstat.prop_map(|v| (
            None,
            "participants/blake@example.com/participationStatus".to_owned(),
            json!(v)
        )),
        text.prop_map(|v| (
            Some("2026-12-10T15:00:00"),
            "recurrenceOverrides/2026-12-10T15:00:00/title".to_owned(),
            v
        )),
        time.prop_map(|v| (
            Some("2026-12-10T15:00:00"),
            "recurrenceOverrides/2026-12-10T15:00:00/start".to_owned(),
            v
        )),
    ]
}

/// The lines of each component, by its `RECURRENCE-ID` line, and the lines
/// outside components of events.
fn components(body: &str) -> Vec<(String, Vec<String>)> {
    let mut out = vec![(String::new(), Vec::new())];
    let mut inside = false;
    for line in body.split_inclusive('\n') {
        if line.starts_with("BEGIN:VEVENT") {
            inside = true;
            out.push((String::new(), Vec::new()));
        }
        let at = if inside { out.len() - 1 } else { 0 };
        if inside && line.starts_with("RECURRENCE-ID") {
            out[at].0 = line.to_owned();
        }
        out[at].1.push(line.to_owned());
        inside &= !line.starts_with("END:VEVENT");
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Every edit is written, and every component but the edited one (the
    /// base, the earliest occurrence, unless an override is named) keeps
    /// its bytes, as does everything outside them. A member of the base that
    /// another occurrence does not set is shared with it (JSCalendar), so
    /// with two occurrences only the members both set are edited alone.
    #[test]
    fn an_edit_of_one_occurrence_keeps_every_other_byte(
        name in prop::sample::select(INVITATIONS),
        crlf in any::<bool>(),
        (rid, pointer, value) in edit(),
    ) {
        let mut base = body(name);
        let two = name == "exceptions_only.ics";
        prop_assume!(rid.is_none() || two);
        prop_assume!(!two || rid.is_some() || pointer == "title" || pointer == "start");
        if crlf {
            base = base.replace('\n', "\r\n");
        }
        let out = encode(&base, json!({pointer.clone(): value.clone()}))
            .map_err(|e| TestCaseError::fail(format!("{name} {pointer}: {e:?}")))?;
        let edited = decoded(&base).recurrence_id.map(|r| r.to_string());
        let target = rid.map(str::to_owned).or(edited).expect("an occurrence");
        let compact = target.replace(['-', ':'], "");
        let (before, after) = (components(&base), components(&out));
        prop_assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(&after) {
            prop_assert_eq!(&b.0, &a.0);
            if !b.0.contains(&compact) {
                prop_assert_eq!(&b.1, &a.1, "{} {}: outside the edit", name, pointer);
            }
        }
        let mut expected = serde_json::to_value(decoded(&base)).expect("json");
        let mut at = &mut expected;
        let tokens: Vec<&str> = pointer.split('/').collect();
        for t in &tokens[..tokens.len() - 1] {
            at = &mut at[*t];
        }
        at[tokens[tokens.len() - 1]] = value;
        let expected: CalendarEvent = serde_json::from_value(expected).expect("patched");
        prop_assert_eq!(decoded(&out), expected);
    }
}
