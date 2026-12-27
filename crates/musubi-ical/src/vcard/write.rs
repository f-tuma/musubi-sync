//! [`CodecWrite`] for vCard 3.0 and 4.0 contacts over the raw patch layer
//! ([`crate::patch`]), checked like the iCalendar one: the result must
//! decode to exactly the patched card.
//!
//! | member | property |
//! | --- | --- |
//! | `name` | `FN` (`full`) and `N` (components) |
//! | `nicknames` | the one `NICKNAME` line |
//! | `titles`, `notes`, `organizations` | one `TITLE`, `NOTE`, `ORG` line per item |
//! | `emails`, `phones`, `links` | one `EMAIL`, `TEL`, `URL` line per item: a changed address, number or URI is a value edit |
//! | `addresses` | one `ADR` line per item (street, locality, region, postcode, country; the label as `LABEL`) |
//! | `onlineServices`, `photos` (addresses) | one `IMPP`, `PHOTO` line per item |
//! | `anniversaries` | `BDAY`, `ANNIVERSARY`, `DEATHDATE` |
//! | `kind` | `KIND` (4.0), else `X-ADDRESSBOOKSERVER-KIND` |
//! | `updated` | `REV` |
//!
//! A removed item removes its line and the lines of its Apple group
//! (`itemN.X-ABLabel`). A changed item's line is edited in place and keeps
//! what no member carries (parameters of another client, Apple's
//! `itemN.X-ABADR`); a new item gets a line of its own (with its group for
//! a label); the other items' lines stay as they are. What a card does
//! not store of a contact ([`super::project`]) is [`Unsupported`] when a
//! patch sets it.

use calcard::vcard::{VCard, VCardEntry};
use musubi_model::contact::NameComponentKind;
use musubi_model::event::PatchObject;
use musubi_model::write::{CodecWrite, ContactPatch, Unsupported};
use serde_json::Value;

use super::{Contact, ContactCard, MediaType, Raw, VCardCodec, card};
use crate::patch::{
    self, Block, Doc, Map, Res, differing, escape, members, naming, obj, raw_value, refuse,
    refuse_fields, str_of,
};

mod lists;

use lists::{Groups, Lines, items};

impl CodecWrite<Contact> for VCardCodec {
    fn encode(base: Option<&Raw>, patch: &ContactPatch) -> Result<Raw, Unsupported> {
        encode(base, &patch.0).map_err(|e| naming(e, || members(&patch.0)))
    }

    fn project(canonical: &ContactCard) -> ContactCard {
        super::project::contact(canonical).0
    }

    fn lift(base: &ContactCard, current: &Raw) -> Result<ContactPatch, Unsupported> {
        let current = super::parse(current)
            .and_then(|c| card(&c))
            .map_err(Unsupported::new)?;
        let (base, current) = (
            super::project::contact(base).0,
            super::project::contact(&current).0,
        );
        Ok(ContactPatch(patch::diff(&obj(&base)?, &obj(&current)?)))
    }
}

const FIELDS: &[&str] = &[
    "kind",
    "name",
    "nicknames",
    "organizations",
    "titles",
    "emails",
    "phones",
    "addresses",
    "onlineServices",
    "links",
    "notes",
    "anniversaries",
    "photos",
    "updated",
];

fn encode(base: Option<&Raw>, patch: &PatchObject) -> Res<Raw> {
    let body = match base {
        Some(b) if b.media_type == MediaType::VCard => b.body.clone(),
        Some(_) => return refuse("base is not a vCard"),
        None => template(patch)?.into_bytes(),
    };
    let doc = Doc::<VCard>::parse(&body)?;
    let old = card(&doc.ast).map_err(Unsupported::new)?;
    let read = obj(&old)?;
    let mut patched = Value::Object(read.clone());
    patch::apply(&mut patched, patch)?;
    let expected: ContactCard = serde_json::from_value(patched)
        .map_err(|e| Unsupported::new(format!("patched card is invalid: {e}")))?;
    let patched = obj(&expected)?;
    // What the card does not store may stay as it is, never be set or changed.
    let (old, before) = super::project::contact(&old);
    let (expected, lost) = super::project::contact(&expected);
    let lost = lost.refused(&before, &read, &patched);
    if !lost.is_empty() {
        return refuse_fields(lost, "not stored in a vCard");
    }
    let old_json = obj(&old)?;
    let new_json = obj(&expected)?;
    let raw = |body: Vec<u8>| Raw {
        media_type: MediaType::VCard,
        body,
    };
    if new_json == old_json {
        return Ok(raw(body));
    }
    let fields: Vec<String> = old_json
        .keys()
        .chain(new_json.keys())
        .filter(|k| old_json.get(*k) != new_json.get(*k) && !FIELDS.contains(&k.as_str()))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if !fields.is_empty() {
        return refuse_fields(fields, "not written to vCard");
    }
    let changed = || differing(&old_json, &new_json);
    let mut b = doc.block(0);
    let v4 = b
        .first("VERSION")
        .is_some_and(|i| raw_value(b.text(i)).trim().starts_with('4'));
    edit(&mut b, v4, &old_json, &new_json).map_err(|e| naming(e, changed))?;
    let c = &doc.comps[0];
    let out = doc
        .render(vec![(c.begin, c.end + 1, b.lines)])
        .map_err(|e| naming(e, changed))?;
    let out = raw(out.into_bytes());
    let got = super::parse(&out)
        .and_then(|c| card(&c))
        .map_err(|e| naming(Unsupported::new(e), changed))?;
    let wrong = differing(&obj(&super::project::contact(&got).0)?, &new_json);
    if !wrong.is_empty() {
        return refuse_fields(
            wrong,
            "the patched body does not decode to the patched card",
        );
    }
    Ok(out)
}

fn edit(b: &mut Block<VCardEntry>, v4: bool, old: &Map, new: &Map) -> Res<()> {
    let changed = |k: &str| old.get(k) != new.get(k);
    if changed("name") {
        name(b, old.get("name"), new.get("name"))?;
    }
    if changed("nicknames") {
        let lines = b.all("NICKNAME");
        if lines.len() > 1 {
            return refuse_fields(vec!["nicknames".into()], "several NICKNAME lines");
        }
        let all: Vec<String> = items(new, "nicknames")
            .iter()
            .filter_map(Value::as_str)
            .map(escape)
            .collect();
        b.put(
            "NICKNAME",
            (!all.is_empty()).then(|| all.join(",")).as_deref(),
        )?;
    }
    let mut groups = Groups::of(b);
    for (member, props, primary) in [
        ("titles", &["TITLE"][..], ""),
        ("notes", &["NOTE"][..], ""),
        ("organizations", &["ORG"][..], ""),
        ("emails", &["EMAIL"][..], "address"),
        ("phones", &["TEL"][..], "number"),
        ("links", &["URL"][..], "uri"),
        ("addresses", &["ADR"][..], "*"),
        (
            "onlineServices",
            &["IMPP", "SOCIALPROFILE", "X-SOCIALPROFILE"][..],
            "uri",
        ),
        ("photos", &["PHOTO"][..], "uri"),
    ] {
        if changed(member) {
            let lines = Lines {
                member,
                props,
                primary,
            };
            lines.write(b, v4, old, new, &mut groups)?;
        }
    }
    if changed("anniversaries") {
        lists::anniversaries(b, v4, old, new)?;
    }
    if changed("kind") {
        let kind = str_of(new.get("kind"));
        let kind = (kind != "individual" && !kind.is_empty()).then_some(kind);
        let prop = ["KIND", "X-ADDRESSBOOKSERVER-KIND"]
            .into_iter()
            .find(|p| b.first(p).is_some())
            .unwrap_or(if v4 {
                "KIND"
            } else {
                "X-ADDRESSBOOKSERVER-KIND"
            });
        for other in ["KIND", "X-ADDRESSBOOKSERVER-KIND"] {
            b.put(other, kind.filter(|_| other == prop))?;
        }
    }
    if changed("updated") {
        let t: Option<jiff::Timestamp> = match new.get("updated") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| Unsupported::new(format!("updated: {e}")))?,
            None => None,
        };
        let extended = b
            .first("REV")
            .map_or(!v4, |i| raw_value(b.text(i)).contains('-'));
        let fmt = if extended {
            "%Y-%m-%dT%H:%M:%SZ"
        } else {
            "%Y%m%dT%H%M%SZ"
        };
        b.put("REV", t.map(|t| format!("{}", t.strftime(fmt))).as_deref())?;
    }
    Ok(())
}

/// `FN` from `full`, `N` from the components (in [`super::N_ORDER`]).
fn name(b: &mut Block<VCardEntry>, old: Option<&Value>, new: Option<&Value>) -> Res<()> {
    let part = |v: Option<&Value>, k: &str| v.and_then(|n| n.get(k)).cloned();
    if part(old, "full") != part(new, "full") {
        let full = new
            .and_then(|n| n.get("full"))
            .and_then(Value::as_str)
            .unwrap_or("");
        // FN is required: an empty one reads as no full name.
        b.put("FN", Some(&escape(full)))?;
    }
    if part(old, "components") != part(new, "components") {
        let mut slots: Vec<Vec<String>> = vec![Vec::new(); super::N_ORDER.len()];
        for c in new
            .and_then(|n| n.get("components"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = c.get("kind").cloned().map(serde_json::from_value);
            let Some(slot) = kind
                .and_then(Result::ok)
                .and_then(|k: NameComponentKind| super::N_ORDER.iter().position(|s| *s == k))
            else {
                return refuse_fields(vec!["name/components".into()], "unknown name component");
            };
            slots[slot].push(escape(str_of(c.get("value"))));
        }
        let used = slots
            .iter()
            .rposition(|s| !s.is_empty())
            .map_or(0, |i| i + 1)
            .max(5);
        let value: Vec<String> = slots[..used].iter().map(|s| s.join(",")).collect();
        b.put("N", Some(&value.join(";")))?;
    }
    Ok(())
}

/// The body of a create: a vCard 3.0 (the version every CardDAV server
/// stores) with `UID` and empty `FN` and `N`, composed line by line; the
/// patch fills in the rest.
fn template(patch: &PatchObject) -> Res<String> {
    let uid = patch.get("uid").and_then(Value::as_str).unwrap_or("");
    if uid.is_empty() {
        return refuse_fields(vec!["uid".into()], "a new card needs a uid");
    }
    let lines = [
        "BEGIN:VCARD".to_owned(),
        "VERSION:3.0".to_owned(),
        "PRODID:-//musubi-sync//musubi-ical//EN".to_owned(),
        format!("UID:{}", escape(uid)),
        "FN:".to_owned(),
        "N:;;;;".to_owned(),
        "END:VCARD".to_owned(),
    ];
    Ok(lines.iter().map(|l| format!("{l}\r\n")).collect())
}
