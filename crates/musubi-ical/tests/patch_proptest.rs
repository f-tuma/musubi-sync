//! A random patch over a random fixture (plan K4) either gives a body whose
//! calcard AST differs from the base only in the target properties and
//! decodes to exactly the patched item, or is refused as `Unsupported`.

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

/// A member and the properties a change of it may touch.
#[derive(Debug, Clone)]
struct Edit {
    pointer: &'static str,
    value: Value,
    targets: &'static [&'static str],
}

fn text() -> impl Strategy<Value = Value> {
    "[ -~äöüě€\n,;:\\\\\"]{0,90}".prop_map(Value::from)
}

fn time() -> impl Strategy<Value = Value> {
    (2026..2028i32, 1..13u8, 1..29u8, 0..24u8, 0..4u8)
        .prop_map(|(y, mo, d, h, q)| json!(format!("{y}-{mo:02}-{d:02}T{h:02}:{:02}:00", q * 15)))
}

fn duration() -> impl Strategy<Value = Value> {
    (0..48u32, 0..4u32).prop_map(|(h, q)| json!(format!("PT{h}H{}M", q * 15)))
}

const TIMES: &[&str] = &["DTSTART", "DTEND", "DURATION", "DUE"];

fn event_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit {
            pointer: "title",
            value: v,
            targets: &["SUMMARY"]
        }),
        text().prop_map(|v| Edit {
            pointer: "description",
            value: v,
            targets: &["DESCRIPTION"]
        }),
        time().prop_map(|v| Edit {
            pointer: "start",
            value: v,
            targets: TIMES
        }),
        duration().prop_map(|v| Edit {
            pointer: "duration",
            value: v,
            targets: TIMES
        }),
        prop::sample::select(vec!["confirmed", "tentative", "cancelled"]).prop_map(|v| Edit {
            pointer: "status",
            value: v.into(),
            targets: &["STATUS"]
        }),
        prop::sample::select(vec!["public", "private", "secret"]).prop_map(|v| Edit {
            pointer: "privacy",
            value: v.into(),
            targets: &["CLASS"]
        }),
        (0..100u64).prop_map(|v| Edit {
            pointer: "sequence",
            value: v.into(),
            targets: &["SEQUENCE"]
        }),
        prop::sample::select(vec!["accepted", "declined", "tentative"]).prop_map(|v| Edit {
            pointer: "participants/blake@example.com/participationStatus",
            value: v.into(),
            targets: &["ATTENDEE"],
        }),
        Just(Edit {
            pointer: "alerts",
            value: Value::Null,
            targets: &[]
        }),
        Just(Edit {
            pointer: "timeZone",
            value: "Asia/Tokyo".into(),
            targets: &[]
        }),
    ]
}

fn task_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit {
            pointer: "title",
            value: v,
            targets: &["SUMMARY"]
        }),
        text().prop_map(|v| Edit {
            pointer: "description",
            value: v,
            targets: &["DESCRIPTION"]
        }),
        time().prop_map(|v| Edit {
            pointer: "start",
            value: v,
            targets: TIMES
        }),
        time().prop_map(|v| Edit {
            pointer: "due",
            value: v,
            targets: TIMES
        }),
        (0..10u64).prop_map(|v| Edit {
            pointer: "priority",
            value: v.into(),
            targets: &["PRIORITY"]
        }),
        (0..101u64).prop_map(|v| Edit {
            pointer: "percentComplete",
            value: v.into(),
            targets: &["PERCENT-COMPLETE"],
        }),
        prop::sample::select(vec!["needs-action", "in-process", "completed", "cancelled"])
            .prop_map(|v| Edit {
                pointer: "progress",
                value: v.into(),
                targets: &["STATUS"]
            }),
        Just(Edit {
            pointer: "relatedTo",
            value: Value::Null,
            targets: &[]
        }),
    ]
}

fn contact_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        text().prop_map(|v| Edit {
            pointer: "name/full",
            value: v,
            targets: &["FN"]
        }),
        text().prop_map(|v| Edit {
            pointer: "notes/0",
            value: v,
            targets: &["NOTE"]
        }),
        text().prop_map(|v| Edit {
            pointer: "titles/0",
            value: v,
            targets: &["TITLE"]
        }),
        "[a-z]{1,12}@example\\.(com|org)".prop_map(|v| Edit {
            pointer: "emails/0/address",
            value: v.into(),
            targets: &["EMAIL"]
        }),
        "\\+1 555 0[0-9]{3}".prop_map(|v| Edit {
            pointer: "phones/0/number",
            value: v.into(),
            targets: &["TEL"]
        }),
        Just(Edit {
            pointer: "photos",
            value: Value::Null,
            targets: &[]
        }),
    ]
}

/// The (component, property) entries of `body` outside `targets`, per
/// component, as calcard reads them.
fn untouched(body: &[u8], card: bool, targets: &[&str]) -> Vec<(String, Vec<String>)> {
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

fn check<K, C>(
    path: &str,
    edit: &Edit,
    wrap: impl Fn(PatchObject) -> C::Patch,
) -> Result<(), TestCaseError>
where
    K: musubi_model::Kind,
    C: Codec<K> + Patching<K>,
    K::Canonical: serde::Serialize + serde::de::DeserializeOwned,
{
    let base = raw(path);
    let mut patch = PatchObject::new();
    patch.insert(edit.pointer.into(), edit.value.clone());
    let out = match C::encode(Some(&base), &wrap(patch)) {
        Err(Unsupported { .. }) => return Ok(()),
        Ok(out) => out,
    };
    let card = base.media_type == MediaType::VCard;
    prop_assert_eq!(
        untouched(&base.body, card, edit.targets),
        untouched(&out.body, card, edit.targets),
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
    prop_assert_eq!(
        serde_json::to_value(&after).expect("json"),
        serde_json::to_value(&expected).expect("json"),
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
}

impl Patching<Event> for IcalCodec {
    type Patch = EventPatch;
    fn encode(base: Option<&Raw>, patch: &EventPatch) -> Result<Raw, Unsupported> {
        <IcalCodec as CodecWrite<Event>>::encode(base, patch)
    }
}

impl Patching<Task> for IcalCodec {
    type Patch = TaskPatch;
    fn encode(base: Option<&Raw>, patch: &TaskPatch) -> Result<Raw, Unsupported> {
        <IcalCodec as CodecWrite<Task>>::encode(base, patch)
    }
}

impl Patching<Contact> for VCardCodec {
    type Patch = ContactPatch;
    fn encode(base: Option<&Raw>, patch: &ContactPatch) -> Result<Raw, Unsupported> {
        <VCardCodec as CodecWrite<Contact>>::encode(base, patch)
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn event_patches_touch_only_their_target(name in prop::sample::select(EVENTS), edit in event_edit()) {
        check::<Event, IcalCodec>(&format!("events/{name}.ics"), &edit, EventPatch)?;
    }

    #[test]
    fn task_patches_touch_only_their_target(name in prop::sample::select(TASKS), edit in task_edit()) {
        check::<Task, IcalCodec>(&format!("tasks/{name}.ics"), &edit, TaskPatch)?;
    }

    #[test]
    fn contact_patches_touch_only_their_target(name in prop::sample::select(CONTACTS), edit in contact_edit()) {
        check::<Contact, VCardCodec>(&format!("contacts/{name}.vcf"), &edit, ContactPatch)?;
    }
}
