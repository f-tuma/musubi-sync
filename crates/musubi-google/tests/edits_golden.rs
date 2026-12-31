//! Ordinary edits of Google bodies the law of the forms' edits
//! (`musubi-syncd`, `ordinary_edits`) found refused or written wrongly.

use musubi_google::{GoogleCodec, PeopleCodec};
use musubi_model::Raw;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch};
use serde_json::{Value, json};

fn raw(v: &Value) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(v).expect("JSON"),
    }
}

fn read(raw: Raw) -> Value {
    serde_json::from_slice(&raw.body).expect("JSON")
}

/// `organizations` after an edit of a contact that has `jobs`.
fn jobs(jobs: Value, patch: Value) -> Result<Value, Vec<String>> {
    let base = raw(&json!({"resourceName": "people/c1", "organizations": jobs}));
    let patch = ContactPatch(patch.as_object().cloned().expect("a patch"));
    PeopleCodec::encode(Some(&base), &patch)
        .map(|r| read(r)["organizations"].clone())
        .map_err(|e| e.fields)
}

/// Every entry has a field no member reads, to see which entry it became.
#[test]
fn a_title_is_edited_at_its_organization() {
    let same = json!([
        {"name": "Acme", "title": "Engineer", "location": "1"},
        {"name": "Globex", "title": "Engineer", "location": "2"},
    ]);
    assert_eq!(
        jobs(same, json!({"titles/1": "Manager"})),
        Ok(json!([
            {"name": "Acme", "title": "Engineer", "location": "1"},
            {"name": "Globex", "title": "Manager", "location": "2"},
        ]))
    );
    let middle = json!([
        {"name": "Acme", "title": "Engineer", "location": "1"},
        {"name": "Globex", "location": "2"},
        {"name": "Initech", "title": "Clerk", "location": "3"},
    ]);
    let with = |i: usize, k: &str, v: &str| {
        let mut m = middle.clone();
        m[i][k] = json!(v);
        m
    };
    let edits = [
        (json!({"titles/0": "Manager"}), with(0, "title", "Manager")),
        (json!({"titles/1": "Manager"}), with(2, "title", "Manager")),
        (
            json!({"organizations/1/name": "Hooli"}),
            with(1, "name", "Hooli"),
        ),
    ];
    for (patch, want) in edits {
        assert_eq!(jobs(middle.clone(), patch.clone()), Ok(want), "{patch}");
    }
}

#[test]
fn an_organization_put_before_one_with_a_title_does_not_take_it() {
    let one = json!([{"name": "Acme", "title": "Engineer", "location": "1"}]);
    let both = json!({"organizations": [{"name": "Globex"}, {"name": "Acme"}]});
    assert_eq!(
        jobs(one.clone(), both),
        Ok(json!([{"name": "Globex"}, one[0]]))
    );
}

/// The lists do not say whether the people changed jobs or titles, and
/// Google has one department.
#[test]
fn swapped_titles_and_a_second_unit_are_refused() {
    let two = json!([
        {"name": "Acme", "title": "Engineer", "location": "1"},
        {"name": "Globex", "title": "Clerk", "location": "2"},
    ]);
    let refused = jobs(two.clone(), json!({"titles": ["Clerk", "Engineer"]}));
    assert!(refused.is_err(), "{refused:?}");
    let refused = jobs(two, json!({"organizations/0/units": ["Lab", "R&D"]}));
    assert_eq!(refused, Err(vec!["organizations/0".to_owned()]));
}

fn event(base: &Value, patch: Value) -> Value {
    let patch = EventPatch(patch.as_object().cloned().expect("a patch"));
    read(GoogleCodec::encode(Some(&raw(base)), &patch).expect("written"))
}

/// Excluded and added dates are written in the zone and the date form of the
/// start, so they go along when that changes.
#[test]
fn the_dates_of_a_series_follow_its_zone_and_form() {
    let at = |d: &str| json!({"dateTime": d, "timeZone": "Europe/Prague"});
    let base = json!({
        "id": "e1", "iCalUID": "e1@google.com", "status": "confirmed", "summary": "Standup",
        "start": at("2026-12-07T09:00:00+01:00"), "end": at("2026-12-07T09:30:00+01:00"),
        "recurrence": [
            "RRULE:FREQ=WEEKLY;COUNT=5",
            "EXDATE;TZID=Europe/Prague:20261214T090000",
            "RDATE;TZID=Europe/Prague:20261230T090000",
        ],
    });
    let out = event(&base, json!({"timeZone": "America/New_York"}));
    assert_eq!(out["start"]["timeZone"], "America/New_York");
    assert_eq!(
        out["recurrence"],
        json!([
            "RRULE:FREQ=WEEKLY;COUNT=5",
            "EXDATE;TZID=America/New_York:20261214T090000",
            "RDATE;TZID=America/New_York:20261230T090000",
        ])
    );
}

/// One occurrence of a timed series made all-day stays that occurrence.
#[test]
fn an_all_day_exception_keeps_the_occurrence_it_is_of() {
    let at = |d: &str| json!({"dateTime": d, "timeZone": "Europe/Prague"});
    let base = json!({
        "id": "e1_20261214T080000Z", "recurringEventId": "e1", "iCalUID": "e1@google.com",
        "status": "confirmed", "summary": "Standup",
        "originalStartTime": at("2026-12-14T09:00:00+01:00"),
        "start": at("2026-12-14T09:00:00+01:00"), "end": at("2026-12-14T09:30:00+01:00"),
    });
    let day = json!({"start": "2026-12-14T00:00:00", "duration": "P1D", "showWithoutTime": true, "timeZone": null});
    let out = event(&base, day);
    assert_eq!(out["start"]["date"], "2026-12-14");
    assert_eq!(out["originalStartTime"], base["originalStartTime"]);
}

#[test]
fn join_link_and_source_are_read_and_never_written() {
    let event = |extra: Value| {
        let mut e = json!({ "id": "a", "iCalUID": "a@google.com", "status": "confirmed",
            "start": { "dateTime": "2026-11-20T10:00:00Z", "timeZone": "UTC" },
            "end": { "dateTime": "2026-11-20T11:00:00Z", "timeZone": "UTC" } });
        e.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        raw(&e)
    };
    let view = |raw: &Raw| match GoogleCodec::decode(raw) {
        Decoded::Canonical(e) => serde_json::to_value(e).unwrap(),
        other => panic!("{other:?}"),
    };
    let points = json!({ "entryPoints": [
        { "entryPointType": "phone", "uri": "tel:+420-000" },
        { "entryPointType": "video", "uri": "https://zoom.example/j/1" }] });
    let zoom = event(json!({ "conferenceData": points.clone(),
        "source": { "url": "https://crm.example/7", "title": "CRM" } }));
    let v = view(&zoom);
    assert_eq!(
        v["virtualLocations"],
        json!({ "1": { "uri": "https://zoom.example/j/1" } })
    );
    assert_eq!(
        v["links"],
        json!({ "1": { "href": "https://crm.example/7" } })
    );
    let meet = event(
        json!({ "hangoutLink": "https://meet.example/abc", "conferenceData": points.clone() }),
    );
    assert_eq!(
        view(&meet)["virtualLocations"]["1"]["uri"],
        "https://meet.example/abc"
    );

    for member in ["virtualLocations", "links"] {
        let patch = EventPatch(json!({ member: null }).as_object().unwrap().clone());
        let e = GoogleCodec::encode(Some(&zoom), &patch).unwrap_err();
        assert_eq!(e.fields, [member]);
    }
    let title = EventPatch(json!({ "title": "B" }).as_object().unwrap().clone());
    let out = GoogleCodec::encode(Some(&zoom), &title).unwrap();
    let out = read(out);
    assert_eq!(
        (&out["summary"], &out["conferenceData"]),
        (&json!("B"), &points)
    );
}
