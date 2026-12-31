//! The link and the online addresses of an item: `URL`, `CONFERENCE` and
//! Google's `X-GOOGLE-CONFERENCE`.

use musubi_ical::IcalCodec;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use musubi_model::{CalendarEvent, Event, Raw, Task};
use serde_json::{Value, json};

const MEET: &str = "X-GOOGLE-CONFERENCE:https://meet.example/abc\r\n";
const ROOM: &str = "CONFERENCE;VALUE=URI;LABEL=Room:https://room.example/1\r\n";

fn raw(lines: &str) -> Raw {
    let body = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\nUID:a\r\n\
         DTSTAMP:20261101T000000Z\r\nDTSTART:20261120T100000Z\r\nSUMMARY:A\r\n{lines}\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    Raw {
        media_type: MediaType::Calendar,
        body: body.into_bytes(),
    }
}

fn read(raw: &Raw) -> CalendarEvent {
    match <IcalCodec as Codec<Event>>::decode(raw) {
        Decoded::Canonical(e) => e,
        other => panic!("{other:?}"),
    }
}

fn patch(raw: &Raw, patch: Value) -> Result<Raw, Unsupported> {
    let patch = EventPatch(patch.as_object().unwrap().clone());
    <IcalCodec as CodecWrite<Event>>::encode(Some(raw), &patch)
}

fn body(raw: &Raw) -> &str {
    std::str::from_utf8(&raw.body).unwrap()
}

#[test]
fn conference_and_url_are_read_once_each() {
    let twice = "CONFERENCE;VALUE=URI:https://meet.example/abc\r\n";
    let e = read(&raw(&format!(
        "URL:https://example.com/a\r\n{ROOM}{MEET}{twice}"
    )));
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(
        v["links"],
        json!({ "1": { "href": "https://example.com/a" } })
    );
    assert_eq!(
        v["virtualLocations"],
        json!({ "1": { "uri": "https://room.example/1" }, "2": { "uri": "https://meet.example/abc" } })
    );
    let bare = serde_json::to_value(read(&raw(""))).unwrap();
    assert!(bare.get("links").is_none() && bare.get("virtualLocations").is_none());
}

#[test]
fn an_edit_of_one_address_keeps_the_other_lines() {
    let base = raw(&format!("{ROOM}{MEET}"));
    let out = patch(
        &base,
        json!({ "virtualLocations": { "1": { "uri": "https://room.example/1" },
            "2": { "uri": "https://new.example/x" } } }),
    )
    .unwrap();
    assert!(body(&out).contains(ROOM), "{}", body(&out));
    assert!(!body(&out).contains("meet.example"));
    assert!(body(&out).contains("CONFERENCE;VALUE=URI:https://new.example/x\r\n"));

    let gone = patch(&base, json!({ "virtualLocations": null })).unwrap();
    assert_eq!(gone.body, raw("").body);
    let title = patch(&base, json!({ "title": "B" })).unwrap();
    assert_eq!(body(&title), body(&base).replace("SUMMARY:A", "SUMMARY:B"));
}

#[test]
fn links_of_events_and_tasks_are_the_url() {
    let link = json!({ "1": { "href": "https://example.com/b" } });
    let out = patch(&raw(""), json!({ "links": link })).unwrap();
    assert!(body(&out).contains("URL:https://example.com/b\r\n"));

    let task =
        json!({ "uid": "t", "title": "T", "updated": "2026-11-01T00:00:00Z", "links": link });
    let new = <IcalCodec as CodecWrite<Task>>::encode(
        None,
        &TaskPatch(task.as_object().unwrap().clone()),
    )
    .unwrap();
    assert!(body(&new).contains("URL:https://example.com/b\r\n"));
    match <IcalCodec as Codec<Task>>::decode(&new) {
        Decoded::Canonical(t) => assert_eq!(t.links["1"].href, "https://example.com/b"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn what_is_no_address_or_too_much_is_refused_by_name() {
    let refused = |member: &str, value: Value| {
        let e = patch(&raw(""), json!({ member: value })).unwrap_err();
        assert_eq!(e.fields, [member], "{e:?}");
    };
    refused(
        "links",
        json!({ "1": { "href": "https://a.example\r\nX-EVIL:1" } }),
    );
    refused("links", json!({ "1": { "href": "no scheme" } }));
    refused(
        "links",
        json!({ "1": { "href": "https://a.example" }, "2": { "href": "https://b.example" } }),
    );
    refused("virtualLocations", json!({ "1": { "uri": "" } }));
}
