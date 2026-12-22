//! A random patch over a random fixture (plan K4), in its LF or CRLF form,
//! either gives a body with the base's line ending whose calcard AST differs
//! from the base only in the target properties and decodes to exactly the
//! patched item, or is refused as `Unsupported`. A known-good subset (text
//! and times of single items) must not be refused.

use calcard::icalendar::ICalendar;
use calcard::vcard::VCard;
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::event::PatchObject;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch, Unsupported};
use musubi_model::{Contact, Event, Raw, Task};
use proptest::prelude::*;
use serde_json::{Value, json};

const EVENTS: &[&str] = &[
    "all_day",
    "dst_crossing",
    "exceptions_only",
    "floating",
    "rdate_moved",
    "rdate_period",
    "series",
    "this_and_future",
    "timed",
    "utc",
    "zone_custom",
    "zone_fixed_offset",
    "zone_path_prefix",
    "zone_unconvertible",
    "zone_x_lic",
];
const TASKS: &[&str] = &["apple_reminder", "child", "completed", "recurring"];
const CONTACTS: &[&str] = &["group_apple", "group_v4", "org", "vcard3_apple", "vcard4"];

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

/// A member and the properties a change of it may touch. An override edit
/// adds or removes components: only the master is compared, `targets`
/// apart.
#[derive(Debug, Clone)]
struct Edit {
    pointer: String,
    value: Value,
    targets: &'static [&'static str],
    master_only: bool,
    /// Component types the edit adds, removes or rewrites whole.
    skip: &'static [&'static str],
}

impl Edit {
    fn new(pointer: &str, value: Value, targets: &'static [&'static str]) -> Self {
        Edit {
            pointer: pointer.into(),
            value,
            targets,
            master_only: false,
            skip: &[],
        }
    }
}

fn text() -> impl Strategy<Value = Value> {
    "[ -~äöüě€\n,;:\\\\\"]{0,90}".prop_map(Value::from)
}

fn time() -> impl Strategy<Value = Value> {
    (2026..2028i32, 1..13u8, 1..29u8, 0..24u8, 0..4u8)
        .prop_map(|(y, mo, d, h, q)| json!(format!("{y}-{mo:02}-{d:02}T{h:02}:{:02}:00", q * 15)))
}

fn day() -> impl Strategy<Value = Value> {
    (2026..2028i32, 1..13u8, 1..29u8)
        .prop_map(|(y, mo, d)| json!(format!("{y}-{mo:02}-{d:02}T00:00:00")))
}

fn duration() -> impl Strategy<Value = Value> {
    (0..48u32, 0..4u32).prop_map(|(h, q)| json!(format!("PT{h}H{}M", q * 15)))
}

fn text_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit::new("title", v, &["SUMMARY"])),
        text().prop_map(|v| Edit::new("description", v, &["DESCRIPTION"])),
    ]
}

const TIMES: &[&str] = &["DTSTART", "DTEND", "DURATION", "DUE"];
const FRAME: &[&str] = &["DTSTART", "DTEND", "DURATION", "DUE", "EXDATE", "RDATE"];
const ZONES: &[&str] = &["VTimezone", "Standard", "Daylight"];

fn event_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit::new("title", v, &["SUMMARY"])),
        text().prop_map(|v| Edit::new("description", v, &["DESCRIPTION"])),
        time().prop_map(|v| Edit::new("start", v, TIMES)),
        duration().prop_map(|v| Edit::new("duration", v, TIMES)),
        prop::sample::select(vec!["confirmed", "tentative"]).prop_map(|v| Edit::new(
            "status",
            v.into(),
            &["STATUS"]
        )),
        // A cancelled series has no live occurrence: its exceptions go,
        // each for an EXDATE.
        Just(Edit {
            master_only: true,
            ..Edit::new("status", "cancelled".into(), &["STATUS", "EXDATE"])
        }),
        prop::sample::select(vec!["public", "private", "secret"]).prop_map(|v| Edit::new(
            "privacy",
            v.into(),
            &["CLASS"]
        )),
        (0..100u64).prop_map(|v| Edit::new("sequence", v.into(), &["SEQUENCE"])),
        prop::sample::select(vec!["accepted", "declined", "tentative"]).prop_map(|v| Edit::new(
            "participants/blake@example.com/participationStatus",
            v.into(),
            &["ATTENDEE"]
        )),
        Just(Edit {
            skip: &["VAlarm"],
            ..Edit::new("alerts", Value::Null, &[])
        }),
        // Another zone: the times are written anew, with its VTIMEZONE.
        Just(Edit {
            skip: ZONES,
            ..Edit::new("timeZone", "Asia/Tokyo".into(), FRAME)
        }),
    ]
}

/// Occurrences of `events/series.ics`: moved, cancelled, excluded, and
/// plain ones.
const SERIES: &[&str] = &[
    "2026-11-02T09:00:00",
    "2026-11-09T09:00:00",
    "2026-11-16T09:00:00",
    "2026-11-23T09:00:00",
    "2026-11-30T09:00:00",
];

/// An override added, edited, excluded or removed.
fn override_edit() -> impl Strategy<Value = Edit> {
    let change = prop_oneof![
        text().prop_map(|t| json!({"title": t})),
        Just(json!({"excluded": true})),
        Just(Value::Null),
    ];
    (prop::sample::select(SERIES), change, any::<bool>()).prop_map(|(key, value, member)| {
        let (pointer, value) = match (member, value.get("title")) {
            (true, Some(t)) => (format!("recurrenceOverrides/{key}/title"), t.clone()),
            _ => (format!("recurrenceOverrides/{key}"), value),
        };
        Edit {
            pointer,
            value,
            targets: &["EXDATE"],
            master_only: true,
            skip: &[],
        }
    })
}

fn task_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit::new("title", v, &["SUMMARY"])),
        text().prop_map(|v| Edit::new("description", v, &["DESCRIPTION"])),
        time().prop_map(|v| Edit::new("start", v, TIMES)),
        time().prop_map(|v| Edit::new("due", v, TIMES)),
        (0..10u64).prop_map(|v| Edit::new("priority", v.into(), &["PRIORITY"])),
        (0..101u64).prop_map(|v| Edit::new("percentComplete", v.into(), &["PERCENT-COMPLETE"])),
        prop::sample::select(vec!["needs-action", "in-process", "completed", "cancelled"])
            .prop_map(|v| Edit::new("progress", v.into(), &["STATUS"])),
        Just(Edit::new("relatedTo", Value::Null, &["RELATED-TO"])),
    ]
}

fn contact_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit::new("name/full", v, &["FN"])),
        text().prop_map(|v| Edit::new("notes/0", v, &["NOTE"])),
        text().prop_map(|v| Edit::new("titles/0", v, &["TITLE"])),
        "[a-z]{1,12}@example\\.(com|org)".prop_map(|v| Edit::new(
            "emails/0/address",
            v.into(),
            &["EMAIL"]
        )),
        "\\+1 555 0[0-9]{3}".prop_map(|v| Edit::new("phones/0/number", v.into(), &["TEL"])),
        Just(Edit::new("photos", Value::Null, &["PHOTO"])),
    ]
}

/// The (component, property) entries of `body` outside `targets`, per
/// component, as calcard reads them.
fn untouched(body: &[u8], card: bool, edit: &Edit) -> Vec<(String, Vec<String>)> {
    let targets = edit.targets;
    let text = String::from_utf8_lossy(body);
    let keep = |name: &str| !targets.iter().any(|t| t.eq_ignore_ascii_case(name));
    if card {
        let card = VCard::parse(&*text).expect("vCard");
        let entries = card
            .entries
            .iter()
            .filter(|e| keep(e.name.as_str()))
            .map(|e| format!("{e:?}"))
            .collect();
        return vec![("VCARD".into(), entries)];
    }
    let cal = ICalendar::parse(&*text).expect("iCalendar");
    cal.components
        .iter()
        .filter(|c| {
            !edit
                .skip
                .contains(&format!("{:?}", c.component_type).as_str())
        })
        .filter(|c| {
            !edit.master_only
                || c.entries.iter().any(|e| {
                    e.name.as_str() == "RRULE"
                        && c.entries.iter().all(|e| e.name.as_str() != "TZOFFSETTO")
                })
        })
        .map(|c| {
            let entries = c
                .entries
                .iter()
                .filter(|e| keep(e.name.as_str()))
                .map(|e| format!("{e:?}"))
                .collect();
            (format!("{:?}", c.component_type), entries)
        })
        .collect()
}

/// Whether a refusal fails the case.
#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Any,
    Written,
}

fn check<K, C>(
    path: &str,
    crlf: bool,
    edit: &Edit,
    expect: Expect,
    wrap: impl Fn(PatchObject) -> C::Patch,
) -> Result<(), TestCaseError>
where
    K: musubi_model::Kind,
    C: Codec<K> + Patching<K>,
    K::Canonical: serde::Serialize + serde::de::DeserializeOwned,
{
    let mut base = raw(path);
    if crlf {
        let text = String::from_utf8(base.body).expect("utf-8");
        base.body = text
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .into_bytes();
    }
    let mut patch = PatchObject::new();
    patch.insert(edit.pointer.clone(), edit.value.clone());
    let out = match C::encode(Some(&base), &wrap(patch)) {
        Err(e) if expect == Expect::Any => {
            prop_assert!(
                !e.fields.is_empty(),
                "{} {:?}: a refusal names no member",
                path,
                edit
            );
            return Ok(());
        }
        Err(e) => {
            return Err(TestCaseError::fail(format!(
                "{path} {edit:?}: refused: {e:?}"
            )));
        }
        Ok(out) => out,
    };
    let text = String::from_utf8_lossy(&out.body);
    let lf = text.matches('\n').count();
    let cr = text.matches("\r\n").count();
    prop_assert!(
        if crlf { cr == lf } else { cr == 0 },
        "{} {:?}: the line ending of the base is not kept",
        path,
        edit
    );
    let card = base.media_type == MediaType::VCard;
    prop_assert_eq!(
        untouched(&base.body, card, edit),
        untouched(&out.body, card, edit),
        "{} {:?}: a property outside the target changed",
        path,
        edit
    );
    // The patched item, applied by hand: decode, set the pointer, round-trip.
    let Decoded::Canonical(before) = C::decode(&base) else {
        return Err(TestCaseError::fail(format!(
            "{path}: encoded over an undecodable base"
        )));
    };
    let Decoded::Canonical(after) = C::decode(&out) else {
        return Err(TestCaseError::fail(format!(
            "{path}: the result does not decode"
        )));
    };
    let mut expected = serde_json::to_value(&before).expect("json");
    let mut at = &mut expected;
    let tokens: Vec<&str> = edit.pointer.split('/').collect();
    for t in &tokens[..tokens.len() - 1] {
        at = match at {
            Value::Array(a) => &mut a[t.parse::<usize>().expect("index")],
            v => &mut v[*t],
        };
    }
    let last = tokens[tokens.len() - 1];
    match at {
        Value::Array(a) => a[last.parse::<usize>().expect("index")] = edit.value.clone(),
        Value::Object(m) if edit.value.is_null() => {
            m.remove(last);
        }
        v => v[last] = edit.value.clone(),
    }
    let expected: K::Canonical = serde_json::from_value(expected).expect("patched item");
    // As far as the format holds it: an override that repeats its base's
    // value reads back without it.
    prop_assert_eq!(
        serde_json::to_value(C::project(&after)).expect("json"),
        serde_json::to_value(C::project(&expected)).expect("json"),
        "{} {:?}: the result is not the patched item",
        path,
        edit
    );
    Ok(())
}

/// `CodecWrite` with its patch type named, so `check` serves every kind.
trait Patching<K: musubi_model::Kind> {
    type Patch;
    fn encode(base: Option<&Raw>, patch: &Self::Patch) -> Result<Raw, Unsupported>;
    fn project(item: &K::Canonical) -> K::Canonical;
}

impl Patching<Event> for IcalCodec {
    type Patch = EventPatch;
    fn encode(base: Option<&Raw>, patch: &EventPatch) -> Result<Raw, Unsupported> {
        <IcalCodec as CodecWrite<Event>>::encode(base, patch)
    }
    fn project(
        item: &<Event as musubi_model::Kind>::Canonical,
    ) -> <Event as musubi_model::Kind>::Canonical {
        <IcalCodec as CodecWrite<Event>>::project(item)
    }
}

impl Patching<Task> for IcalCodec {
    type Patch = TaskPatch;
    fn encode(base: Option<&Raw>, patch: &TaskPatch) -> Result<Raw, Unsupported> {
        <IcalCodec as CodecWrite<Task>>::encode(base, patch)
    }
    fn project(
        item: &<Task as musubi_model::Kind>::Canonical,
    ) -> <Task as musubi_model::Kind>::Canonical {
        <IcalCodec as CodecWrite<Task>>::project(item)
    }
}

impl Patching<Contact> for VCardCodec {
    type Patch = ContactPatch;
    fn encode(base: Option<&Raw>, patch: &ContactPatch) -> Result<Raw, Unsupported> {
        <VCardCodec as CodecWrite<Contact>>::encode(base, patch)
    }
    fn project(
        item: &<Contact as musubi_model::Kind>::Canonical,
    ) -> <Contact as musubi_model::Kind>::Canonical {
        <VCardCodec as CodecWrite<Contact>>::project(item)
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn event_patches_touch_only_their_target(name in prop::sample::select(EVENTS), crlf in any::<bool>(), edit in event_edit()) {
        check::<Event, IcalCodec>(&format!("events/{name}.ics"), crlf, &edit, Expect::Any, EventPatch)?;
    }

    #[test]
    fn override_patches_touch_only_the_occurrences(crlf in any::<bool>(), edit in override_edit()) {
        check::<Event, IcalCodec>("events/series.ics", crlf, &edit, Expect::Any, EventPatch)?;
    }

    #[test]
    fn task_patches_touch_only_their_target(name in prop::sample::select(TASKS), crlf in any::<bool>(), edit in task_edit()) {
        check::<Task, IcalCodec>(&format!("tasks/{name}.ics"), crlf, &edit, Expect::Any, TaskPatch)?;
    }

    #[test]
    fn contact_patches_touch_only_their_target(name in prop::sample::select(CONTACTS), crlf in any::<bool>(), edit in contact_edit()) {
        check::<Contact, VCardCodec>(&format!("contacts/{name}.vcf"), crlf, &edit, Expect::Any, ContactPatch)?;
    }

    #[test]
    fn text_and_times_of_single_events_are_written(
        (name, edit) in prop_oneof![
            (prop::sample::select(vec!["all_day", "dst_crossing", "utc"]), text_edit()),
            (prop::sample::select(vec!["dst_crossing", "utc"]), time().prop_map(|v| Edit::new("start", v, TIMES))),
        ],
        crlf in any::<bool>(),
    ) {
        check::<Event, IcalCodec>(&format!("events/{name}.ics"), crlf, &edit, Expect::Written, EventPatch)?;
    }

    #[test]
    fn text_and_times_of_single_tasks_are_written(
        (name, edit) in prop_oneof![
            (Just("child"), prop_oneof![
                text_edit(),
                time().prop_map(|v| Edit::new("start", v, TIMES)),
                time().prop_map(|v| Edit::new("due", v, TIMES)),
            ]),
            // An all-day task: its times are dates.
            (Just("completed"), prop_oneof![
                text_edit(),
                day().prop_map(|v| Edit::new("start", v, TIMES)),
                day().prop_map(|v| Edit::new("due", v, TIMES)),
            ]),
        ],
        crlf in any::<bool>(),
    ) {
        check::<Task, IcalCodec>(&format!("tasks/{name}.ics"), crlf, &edit, Expect::Written, TaskPatch)?;
    }
}
