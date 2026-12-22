//! The untouched law on persons as Google returns them (this repo's
//! fixtures and one with the documented members a contact source can
//! hold): one patch changes, adds, removes and reorders the entries of one
//! list, and an accepted edit must leave every entry it keeps value for
//! value, a changed entry with every field but the one that changed, and
//! every other field of the person. A refusal names its fields.

use musubi_google::PeopleCodec;
use musubi_model::Raw;
use musubi_model::patch::Map;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch};
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

const FIXTURES: &[&str] = &[
    "full",
    "email_only",
    "unknown_field",
    "birthday_without_year",
    "two_sources",
];

/// A person with what the People API documents for a contact source and
/// the canonical form does not hold: a PO box and an extended address, a
/// country code, types `other`, `main` and `googleVoice`, an organization's
/// dates and description, per-entry `metadata`.
fn documented() -> Value {
    let meta = |id: u8| json!({"source": {"type": "CONTACT", "id": format!("c{id}")}});
    json!({
        "resourceName": "people/c2",
        "etag": "%EgUBAgMuNz0=",
        "metadata": {"sources": [{"type": "CONTACT", "id": "c2", "etag": "#x"}], "objectType": "PERSON"},
        "names": [{"metadata": meta(0), "givenName": "Petr", "familyName": "Dvořák", "displayName": "Petr Dvořák"}],
        "addresses": [
            {"metadata": meta(1), "type": "home", "formattedType": "Home", "poBox": "12", "streetAddress": "Dlouha 1",
             "extendedAddress": "Apt 3", "city": "Praha", "postalCode": "110 00", "country": "CZ", "countryCode": "CZ",
             "formattedValue": "12\nDlouha 1\nApt 3\nPraha 110 00\nCZ"},
            {"metadata": meta(2), "type": "work", "formattedType": "Work", "streetAddress": "Kratka 2", "city": "Brno",
             "country": "CZ", "countryCode": "CZ"},
            {"metadata": meta(3), "type": "other", "formattedType": "Other", "city": "Ostrava"},
        ],
        "phoneNumbers": [
            {"metadata": meta(4), "value": "+420 111", "canonicalForm": "+420111", "type": "googleVoice", "formattedType": "Google Voice"},
            {"metadata": meta(5), "value": "+420 222", "canonicalForm": "+420222", "type": "main", "formattedType": "Main"},
            {"metadata": meta(6), "value": "+420 333", "type": "workMobile", "formattedType": "Work Mobile"},
        ],
        "emailAddresses": [
            {"metadata": meta(7), "value": "petr@example.cz", "type": "other", "formattedType": "Other", "displayName": "Petr D."},
            {"metadata": meta(8), "value": "pd@example.com", "type": "work", "formattedType": "Work"},
        ],
        "organizations": [
            {"metadata": meta(9), "name": "Acme", "department": "R&D", "title": "Engineer", "jobDescription": "Builds",
             "startDate": {"year": 2020, "month": 1, "day": 1}, "current": true, "type": "work"},
            {"metadata": meta(10), "name": "Globex", "title": "Advisor", "endDate": {"year": 2019, "month": 12, "day": 31}},
        ],
        "urls": [
            {"metadata": meta(11), "value": "https://example.cz", "type": "homePage", "formattedType": "Home Page"},
            {"metadata": meta(12), "value": "https://blog.example.cz", "type": "blog", "formattedType": "Blog"},
        ],
        "nicknames": [{"metadata": meta(13), "value": "Péťa", "type": "DEFAULT"}],
        "biographies": [{"metadata": meta(14), "value": "Poznámka", "contentType": "TEXT_PLAIN"}],
        "birthdays": [{"metadata": meta(15), "date": {"year": 1980, "month": 2, "day": 3}, "text": "3. 2. 1980"}],
        "events": [{"metadata": meta(16), "date": {"month": 6, "day": 1}, "type": "anniversary"}],
        "imClients": [{"metadata": meta(17), "username": "petr", "protocol": "jabber"}],
        "relations": [{"metadata": meta(18), "person": "Jana", "type": "spouse"}],
        "userDefined": [{"metadata": meta(19), "key": "k", "value": "v"}],
        "memberships": [{"metadata": meta(20), "contactGroupMembership": {"contactGroupId": "myContacts"}}],
    })
}

fn person(i: usize) -> Map {
    if i == FIXTURES.len() {
        return documented().as_object().cloned().unwrap_or_default();
    }
    let path = format!(
        "{}/tests/fixtures/people/{}.json",
        env!("CARGO_MANIFEST_DIR"),
        FIXTURES[i]
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn raw(m: &Map) -> Raw {
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(m).expect("JSON"),
    }
}

fn decode(m: &Map) -> Option<Map> {
    match PeopleCodec::decode(&raw(m)) {
        Decoded::Canonical(c) => match serde_json::to_value(&c) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        },
        _ => None,
    }
}

/// The members of a list, the People field of each, the member of an item
/// that a plain change replaces and the People field that holds it.
const LISTS: [(&str, &str, &str, &str); 6] = [
    ("emails", "emailAddresses", "address", "value"),
    ("phones", "phoneNumbers", "number", "value"),
    ("addresses", "addresses", "locality", "city"),
    ("links", "urls", "uri", "value"),
    ("organizations", "organizations", "name", "name"),
    ("nicknames", "nicknames", "", "value"),
];

/// The entries of `field` that read as an item of `member` alone, in order.
fn entries(person: &Map, member: &str, field: &str) -> Vec<Value> {
    let all = person
        .get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    all.into_iter()
        .filter(|e| {
            let alone = Map::from_iter([
                ("resourceName".to_owned(), json!("people/x")),
                (field.to_owned(), json!([e])),
            ]);
            decode(&alone).is_some_and(|d| {
                d.get(member)
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    Keep,
    Value,
    Remove,
}

proptest! {
    #[test]
    fn a_list_edit_on_a_real_person_leaves_the_rest_alone(
        which in 0..=FIXTURES.len(),
        list in 0..LISTS.len(),
        fates in prop::collection::vec(prop_oneof![4 => Just(Fate::Keep), 2 => Just(Fate::Value), 2 => Just(Fate::Remove)], 4),
        adds in prop::collection::vec(any::<Index>(), 0..3),
        swap in prop::option::weighted(0.3, (any::<Index>(), any::<Index>())),
    ) {
        let before = person(which);
        let Some(d) = decode(&before) else {
            return Ok(());
        };
        let (member, field, primary, held) = LISTS[list];
        let old: Vec<Value> = d.get(member).and_then(Value::as_array).cloned().unwrap_or_default();
        let raws = entries(&before, member, field);
        // Organizations and titles share entries: only where each has one.
        prop_assume!(raws.len() == old.len());
        let mut new: Vec<Value> = Vec::new();
        let mut fate_of = Vec::new();
        for (i, item) in old.iter().enumerate() {
            let fate = fates[i % fates.len()];
            match fate {
                Fate::Value => {
                    let text = format!("Changed {i}");
                    let mut v = item.clone();
                    match (primary, v.as_object_mut()) {
                        ("", _) => v = json!(text),
                        (k, Some(m)) => {
                            m.insert(k.to_owned(), json!(text));
                        }
                        _ => {}
                    }
                    new.push(v);
                }
                Fate::Keep => new.push(item.clone()),
                Fate::Remove => {}
            }
            fate_of.push(fate);
        }
        for (k, at) in adds.iter().enumerate() {
            let item = match primary {
                "" => json!(format!("added {k}")),
                p => json!({p: format!("added {k}")}),
            };
            let _ = at;
            new.push(item);
        }
        // A reorder alone: with a change beside it, which entry changed is
        // told by its place.
        let still = fate_of.iter().all(|f| *f == Fate::Keep) && adds.is_empty();
        if let (Some((a, b)), true) = (&swap, new.len() > 1 && still) {
            let (a, b) = (a.index(new.len()), b.index(new.len()));
            new.swap(a, b);
        }
        prop_assume!(new != old);
        let patch = Map::from_iter([(member.to_owned(), Value::Array(new))]);
        let out = match PeopleCodec::encode(Some(&raw(&before)), &ContactPatch(patch)) {
            Err(e) => {
                prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}");
                return Ok(());
            }
            Ok(out) => serde_json::from_slice::<Map>(&out.body).expect("JSON"),
        };
        let show = || format!("{fate_of:?}\n{}", serde_json::to_string(&out.get(field)).unwrap_or_default());
        for (k, v) in &before {
            if k != field {
                prop_assert_eq!(out.get(k), Some(v), "{} changed", k);
            }
        }
        let now = out.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
        for (entry, fate) in raws.iter().zip(&fate_of) {
            match fate {
                Fate::Keep => prop_assert!(now.contains(entry), "a kept entry changed: {entry}\n{}", show()),
                Fate::Value => {
                    // Every field but the one that holds the value.
                    let rest = |e: &Value| {
                        let mut e = e.as_object().cloned().unwrap_or_default();
                        e.remove(held);
                        e
                    };
                    let kept = now.iter().any(|n| rest(n) == rest(entry) && n.get(held) != entry.get(held));
                    prop_assert!(kept, "a changed entry lost its other fields: {entry}\n{}", show());
                }
                Fate::Remove => {}
            }
        }
        // An entry that reads as no item stays.
        let all = before.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
        for e in all.iter().filter(|e| !raws.contains(e)) {
            prop_assert!(now.contains(e), "an entry no item reads is gone: {e}\n{}", show());
        }
    }
}

/// The entry is the contact's own; others (the Google profile) are not the
/// contact's to write.
fn own(e: &Value) -> bool {
    let source = &e["metadata"]["source"]["type"];
    source.as_str().is_none_or(|t| t == "CONTACT")
}

/// One value of a contact: its member, the People field, and the members of
/// the entry that hold the value.
const SINGLES: [(&str, &str, &[&str]); 3] = [
    (
        "name",
        "names",
        &["givenName", "displayName", "unstructuredName"],
    ),
    ("notes", "biographies", &["value"]),
    ("anniversaries", "birthdays", &["date", "text"]),
];

fn edited(member: &str, old: Option<&Value>) -> Value {
    match member {
        "name" => {
            let mut name = old.cloned().unwrap_or_else(|| json!({}));
            let mut parts = name["components"].as_array().cloned().unwrap_or_default();
            let given = json!({"kind": "given", "value": "Changed"});
            match parts.iter_mut().find(|c| c["kind"] == "given") {
                Some(part) => *part = given,
                None => parts.insert(0, given),
            }
            name["components"] = parts.into();
            name["full"] = json!("Changed");
            name
        }
        "notes" => json!(["Changed"]),
        _ => json!([{"kind": "birth", "date": {"year": 2001, "month": 2, "day": 3}}]),
    }
}

/// Every person, every single value, changed and removed: the entries of
/// other sources and the other fields of the person stay, the contact's own
/// entry keeps what the value does not say. Only removing a value that the
/// profile has too is refused: the person would still show it.
#[test]
fn a_single_value_is_edited_in_the_contacts_own_entry() {
    for which in 0..=FIXTURES.len() {
        let before = person(which);
        let d = decode(&before).expect("a contact");
        for (member, field, held) in SINGLES {
            let at = format!("{which} {member}");
            let old = before
                .get(field)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let others =
                |all: &[Value]| all.iter().filter(|e| !own(e)).cloned().collect::<Vec<_>>();
            for remove in [false, true] {
                if remove && !d.contains_key(member) {
                    continue;
                }
                let new = if remove {
                    Value::Null
                } else {
                    edited(member, d.get(member))
                };
                let patch = ContactPatch(Map::from_iter([(member.to_owned(), new.clone())]));
                let out = match PeopleCodec::encode(Some(&raw(&before)), &patch) {
                    Ok(out) => serde_json::from_slice::<Map>(&out.body).expect("JSON"),
                    Err(e) => {
                        assert!(remove && !others(&old).is_empty(), "{at}: {e}");
                        assert!(e.fields.iter().all(|f| f.starts_with(member)), "{at}: {e}");
                        continue;
                    }
                };
                for (k, v) in before.iter().filter(|(k, _)| *k != field) {
                    assert_eq!(out.get(k), Some(v), "{at}: {k} changed");
                }
                let now = out
                    .get(field)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                assert_eq!(others(&now), others(&old), "{at}");
                let after = decode(&out).expect("a contact");
                if remove {
                    assert!(!now.iter().any(own), "{at}: {now:?}");
                    assert_eq!(after.get(member), None, "{at}");
                    continue;
                }
                assert_eq!(after.get(member), Some(&new), "{at}");
                // The rest of an own entry stays with it.
                let rest = |e: &Value| {
                    let mut e = e.as_object().cloned().unwrap_or_default();
                    held.iter().for_each(|h| drop(e.remove(*h)));
                    e
                };
                for e in old.iter().filter(|e| own(e)) {
                    assert!(
                        now.iter().any(|n| rest(n) == rest(e)),
                        "{at}: {e} in {now:?}"
                    );
                }
            }
        }
    }
}

/// The contact's own value is the one the user sees and edits, also when
/// Google calls the profile's primary.
#[test]
fn the_contacts_own_value_is_read_before_the_profiles() {
    let i = FIXTURES
        .iter()
        .position(|f| *f == "two_sources")
        .expect("listed");
    let d = decode(&person(i)).expect("a contact");
    assert_eq!(d["name"]["full"], "Jana Nová");
    assert_eq!(d["notes"], json!(["Met in Brno"]));
    let day = json!([{"kind": "birth", "date": {"year": 1990, "month": 5, "day": 7}}]);
    assert_eq!(d["anniversaries"], day);
}
