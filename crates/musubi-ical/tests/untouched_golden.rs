//! Edits that must not reach what they do not name: the cases a review of
//! this codec found written wrongly (each is refused on the base branch),
//! pinned next to the law of `untouched_proptest.rs`.

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch};
use musubi_model::{Event, Raw};
use serde_json::{Value, json};

fn event(lines: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:e1\r\n\
         DTSTAMP:20261101T000000Z\r\nDTSTART:20261112T100000Z\r\nDTEND:20261112T110000Z\r\n\
         SUMMARY:Call\r\n{lines}"
    )
}

fn patched(body: &str, patch: Value) -> Result<String, Vec<String>> {
    let card = body.starts_with("BEGIN:VCARD");
    let raw = Raw {
        media_type: if card {
            MediaType::VCard
        } else {
            MediaType::Calendar
        },
        body: body.as_bytes().to_vec(),
    };
    let patch = patch.as_object().cloned().expect("a patch");
    let out = match card {
        true => VCardCodec::encode(Some(&raw), &ContactPatch(patch)),
        false => <IcalCodec as CodecWrite<Event>>::encode(Some(&raw), &EventPatch(patch)),
    };
    // Unfolded, to look for whole lines.
    out.map(|r| {
        String::from_utf8(r.body)
            .expect("utf-8")
            .replace("\r\n ", "")
    })
    .map_err(|e| e.fields)
}

const ALARMS: &str = "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:one\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n\
    BEGIN:VALARM\r\nACTION:EMAIL\r\nSUMMARY:two\r\nDESCRIPTION:two\r\nATTENDEE:mailto:a@example.com\r\n\
    TRIGGER:-PT1H\r\nEND:VALARM\r\n\
    BEGIN:VALARM\r\nACTION:AUDIO\r\nATTACH:Basso\r\nTRIGGER:-P1D\r\nEND:VALARM\r\n";

/// An alert is its own alarm component, whatever the others do.
#[test]
fn removing_one_alarm_leaves_the_others_as_they_are() {
    let base = event(&format!("{ALARMS}END:VEVENT\r\nEND:VCALENDAR\r\n"));
    let out = patched(&base, json!({"alerts/1": null})).expect("written");
    assert!(!out.contains("DESCRIPTION:one"), "{out}");
    let rest = &ALARMS[ALARMS.find("BEGIN:VALARM\r\nACTION:EMAIL").expect("two")..];
    assert!(out.contains(rest), "the other alarms byte for byte\n{out}");
    // A new trigger for the third, a new alert after it.
    let out = patched(&base, json!({
        "alerts/3/trigger": {"@type": "OffsetTrigger", "offset": "-PT2H"},
        "alerts/9": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT3M"}, "action": "display"},
    }))
    .expect("written");
    assert!(
        out.contains("ACTION:AUDIO\r\nATTACH:Basso\r\nTRIGGER:-PT2H\r\n"),
        "{out}"
    );
    assert!(
        out.contains("TRIGGER:-PT1H") && out.contains("TRIGGER:-PT5M"),
        "{out}"
    );
    assert!(
        out.ends_with("TRIGGER:-PT3M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"),
        "{out}"
    );
}

/// A name nobody edits does not stand in the way of a reply.
#[test]
fn a_reply_is_written_whatever_the_attendees_name() {
    let base = event(
        "ATTENDEE;CN=\"Joe ^'JJ^' Doe\";X-NUM=1;PARTSTAT=NEEDS-ACTION:mailto:jane@example.com\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let patch = json!({"participants/jane@example.com/participationStatus": "accepted"});
    let out = patched(&base, patch).expect("written");
    assert!(
        out.contains(
            "ATTENDEE;CN=\"Joe ^'JJ^' Doe\";X-NUM=1;PARTSTAT=ACCEPTED:mailto:jane@example.com"
        ),
        "{out}"
    );
}

const SERIES: &str = "RRULE:FREQ=DAILY;COUNT=5\r\nX-MASTER:1\r\nEND:VEVENT\r\n\
    BEGIN:VEVENT\r\nUID:e1\r\nDTSTAMP:20261101T000000Z\r\nRECURRENCE-ID:20261113T100000Z\r\n\
    DTSTART:20261113T120000Z\r\nDTEND:20261113T130000Z\r\nSUMMARY:Moved\r\n\
    ATTACH:https://example.org/agenda.pdf\r\nX-KEEP:1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// An exception's own lines (an attachment, another client's property) are
/// not rebuilt from the master, and its component does not go for an edit
/// that does not name its occurrence.
#[test]
fn an_exception_keeps_its_own_lines_or_the_edit_is_refused() {
    let base = event(SERIES);
    let at = "recurrenceOverrides/2026-11-13T10:00:00";
    // Another zone with the override changed too: the exception goes along,
    // each time where the patched item has it.
    let moved = patched(
        &base,
        json!({"timeZone": "Europe/Prague", (format!("{at}/title")): "Later"}),
    )
    .expect("written");
    for kept in [
        "RECURRENCE-ID;TZID=Europe/Prague:20261113T100000\r\n",
        "DTSTART;TZID=Europe/Prague:20261113T120000\r\n",
        "SUMMARY:Later\r\n",
        "ATTACH:https://example.org/agenda.pdf\r\nX-KEEP:1\r\n",
    ] {
        assert!(moved.contains(kept), "{kept}\n{moved}");
    }
    // The exception of a cancelled series is cancelled with it.
    let cancelled = patched(&base, json!({"status": "cancelled"})).expect("written");
    let kept = "ATTACH:https://example.org/agenda.pdf\r\nX-KEEP:1\r\nSTATUS:CANCELLED\r\n";
    assert_eq!(cancelled.matches("STATUS:CANCELLED").count(), 2);
    assert!(
        cancelled.contains(kept) && !cancelled.contains("EXDATE"),
        "{cancelled}"
    );
    // Named, the occurrence goes; an edit of it keeps every other line.
    let out = patched(&base, json!({(at): {"excluded": true}})).expect("written");
    assert!(
        out.contains("EXDATE:20261113T100000Z") && !out.contains("ATTACH"),
        "{out}"
    );
    let out = patched(&base, json!({(format!("{at}/title")): "Later"})).expect("written");
    assert!(
        out.contains("SUMMARY:Later\r\nATTACH:https://example.org/agenda.pdf\r\nX-KEEP:1\r\n"),
        "{out}"
    );
}

fn card(lines: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:c1\r\nFN:Ann\r\nN:;Ann;;;\r\n{lines}END:VCARD\r\n")
}

/// A date line is its anniversary: the others stay byte for byte, and a
/// line no anniversary reads is not ours to place the others around.
#[test]
fn adding_an_anniversary_leaves_the_birthday_alone() {
    let wedding = json!({"anniversaries/1": {"kind": "wedding", "date": {"year": 2010, "month": 5, "day": 6}}});
    let kept = "BDAY;X-K=1;VALUE=date:19850412\r\n";
    let out = patched(&card(kept), wedding.clone()).expect("written");
    assert!(
        out.contains(kept) && out.contains("ANNIVERSARY:20100506\r\n"),
        "{out}"
    );
    let first = json!({"anniversaries": [{"kind": "wedding", "date": {"year": 2010, "month": 5, "day": 6}}]});
    for unread in [
        "BDAY;VALUE=text:circa 1800",
        "BDAY:1985",
        "BDAY:--04",
        "BDAY:1985-04",
    ] {
        let refused = patched(&card(&format!("{unread}\r\n")), first.clone());
        let named = refused.expect_err(unread);
        assert!(
            named.iter().all(|f| f.starts_with("anniversaries")),
            "{unread}: {named:?}"
        );
    }
}

/// An item is its line: one removed or changed does not move another's
/// parameters, and a line that holds more than the item keeps it.
#[test]
fn a_list_edit_touches_the_lines_of_the_items_it_names() {
    let base = card(
        "EMAIL;X-A=1:a@example.com\r\nEMAIL;TYPE=work:b@example.com\r\nEMAIL;X-C=3:c@example.com\r\n\
         X-SOCIALPROFILE;TYPE=twitter;X-USER=ann:https://twitter.com/ann\r\n",
    );
    let out = patched(&base, json!({"emails/0": null})).expect("written");
    assert!(!out.contains("a@example.com"), "{out}");
    assert!(
        out.contains("EMAIL;TYPE=work:b@example.com\r\nEMAIL;X-C=3:c@example.com\r\n"),
        "{out}"
    );
    // The first goes and the second gets a label: the third is not named.
    let both = json!({"emails": [
        {"address": "b@example.com", "contexts": ["work"], "label": "Club"},
        {"address": "c@example.com"},
    ]});
    let out = patched(&base, both).expect("written");
    assert!(
        out.contains("item1.EMAIL;TYPE=work:b@example.com\r\nitem1.X-ABLabel:Club\r\n"),
        "{out}"
    );
    assert!(out.contains("EMAIL;X-C=3:c@example.com\r\n"), "{out}");
    // A changed item keeps the parameter of another client's.
    let out = patched(&base, json!({"emails/2/address": "d@example.com"})).expect("written");
    assert!(out.contains("EMAIL;X-C=3:d@example.com\r\n"), "{out}");
    let out = patched(&base, json!({"emails/2/pref": 1})).expect("written");
    assert!(out.contains("X-C=3:c@example.com\r\n"), "{out}");
    // Not as the property it is read from: a profile has no preference.
    assert_eq!(
        patched(&base, json!({"onlineServices/0/pref": 1})),
        Err(vec!["onlineServices/0".to_owned()])
    );
}

/// Another type of an address keeps the country Apple lays it out
/// for, and an address that goes takes it along.
#[test]
fn an_apple_address_changes_its_type() {
    let base = card(
        "item1.ADR;type=HOME;X-A=1:PO Box 5;;Long 1;Prague;;110 00;CZ\r\nitem1.X-ABADR:cz\r\n\
         item2.ADR;TYPE=WORK:;;Short 2;Brno;;602 00;CZ\r\nitem2.X-ABADR:cz\r\n\
         item2.X-ABLabel:Shop\r\n",
    );
    let out = patched(&base, json!({"addresses/0/contexts": ["work"]})).expect("written");
    assert!(
        out.contains(
            "item1.ADR;TYPE=work;X-A=1:PO Box 5;;Long 1;Prague;;110 00;CZ\r\nitem1.X-ABADR:cz\r\n\
             item2.ADR;TYPE=WORK:;;Short 2"
        ),
        "{out}"
    );
    // Both go for two others: which became which is not told.
    let new = json!({"street": "New 3", "locality": "Olomouc", "contexts": ["private"]});
    let other = json!({"street": "New 4", "locality": "Opava", "contexts": ["private"]});
    let plain = base.replace(";X-A=1", "");
    let out = patched(&plain, json!({ "addresses": [new, other] })).expect("written");
    assert!(
        out.contains("ADR;TYPE=home:;;New 3;Olomouc;;;\r\nADR;TYPE=home:;;New 4;Opava;;;\r\n")
            && !out.contains("item"),
        "{out}"
    );
}

/// A label comes, changes and goes in the group the line already has.
#[test]
fn a_label_changes_in_the_group_of_its_line() {
    let base = card(
        "item1.TEL;TYPE=CELL;X-A=1:+420 111\r\nitem1.X-B:kept\r\n\
         item2.TEL;TYPE=WORK:+420 222\r\nitem2.X-ABLabel:Shop\r\n",
    );
    let out = patched(&base, json!({"phones/0/label": "Cottage"})).expect("written");
    assert!(
        out.contains("X-A=1:+420 111\r\nitem1.X-B:kept\r\nitem1.X-ABLabel:Cottage\r\nitem2.TEL"),
        "{out}"
    );
    let out = patched(&base, json!({"phones/1/label": "Office"})).expect("written");
    assert!(
        out.contains(":+420 222\r\nitem2.X-ABLabel:Office\r\n") && !out.contains("Shop"),
        "{out}"
    );
    let out = patched(&base, json!({"phones/1/label": null})).expect("written");
    assert!(
        out.contains(":+420 222\r\n") && !out.contains("ABLabel"),
        "{out}"
    );
}

/// An entry edited while another is added is the same entry edited: its
/// line keeps what it holds besides the item (`main` wrote these edits, a
/// stricter rule refused them for a while).
#[test]
fn a_change_next_to_an_addition_keeps_the_line() {
    let base = card(
        "EMAIL;X-A=1:a@example.com\r\nitem3.ADR;TYPE=HOME:;;Long 1;Prague;;110 00;CZ\r\nitem3.X-ABADR:cz\r\n\
         NOTE;LANGUAGE=cs;X-A=1:ahoj\r\nBDAY;X-B=1:19850412\r\n",
    );
    let out = patched(
        &base,
        json!({"emails": [{"address": "a2@example.com"}, {"address": "b@example.com"}]}),
    )
    .expect("written");
    assert!(
        out.contains("EMAIL;X-A=1:a2@example.com\r\nEMAIL:b@example.com\r\n"),
        "{out}"
    );
    let out = patched(&base, json!({"addresses": [
        {"street": "Long 1", "locality": "Brno", "postcode": "110 00", "country": "CZ", "contexts": ["private"]},
        {"street": "New 2"},
    ]}))
    .expect("written");
    assert!(
        out.contains("item3.ADR;TYPE=HOME:;;Long 1;Brno;;110 00;CZ\r\nitem3.X-ABADR:cz\r\n"),
        "{out}"
    );
    let out = patched(&base, json!({"notes": ["ahoj!", "second"]})).expect("written");
    assert!(
        out.contains("NOTE;LANGUAGE=cs;X-A=1:ahoj!\r\nNOTE:second\r\n"),
        "{out}"
    );
    let out = patched(
        &base,
        json!({"anniversaries": [
            {"kind": "birth", "date": {"year": 1985, "month": 4, "day": 13}},
            {"kind": "wedding", "date": {"year": 2010, "month": 5, "day": 6}},
        ]}),
    )
    .expect("written");
    assert!(
        out.contains("BDAY;X-B=1:19850413\r\n") && out.contains("ANNIVERSARY:20100506\r\n"),
        "{out}"
    );
    // Several replaced by several others with nothing in common: not told.
    let base = card("EMAIL;X-A=1:a@example.com\r\nEMAIL;TYPE=work;X-B=2:b@example.com\r\n");
    let others = json!({"emails": [
        {"address": "x@example.com", "contexts": ["private"], "pref": 1},
        {"address": "y@example.com", "label": "Club"},
    ]});
    assert_eq!(patched(&base, others), Err(vec!["emails".to_owned()]));
}
