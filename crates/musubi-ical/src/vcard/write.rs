//! [`CodecWrite`] for vCard 3.0 and 4.0 contacts over the raw patch layer
//! ([`crate::patch`]), checked like the iCalendar one: the result must
//! decode to exactly the patched card.
//!
//! | member | property |
//! | --- | --- |
//! | `name` | `FN` (`full`) and `N` (components) |
//! | `nicknames` | the one `NICKNAME` line |
//! | `titles`, `notes`, `organizations` | one `TITLE`, `NOTE`, `ORG` line per item |
//! | `emails`, `phones`, `links` | one `EMAIL`, `TEL`, `URL` line per item: a changed address, number or URI is a value edit; new items are appended with their types |
//! | `addresses` | one `ADR` line per item (street, locality, region, postcode, country) |
//! | `updated` | `REV` |
//!
//! A removed item removes its line and the lines of its Apple group
//! (`itemN.X-ABLabel`). Changed types, preferences, labels and the other
//! members are [`Unsupported`].

use calcard::vcard::{VCard, VCardEntry};
use musubi_model::contact::NameComponentKind;
use musubi_model::event::PatchObject;
use musubi_model::write::{CodecWrite, ContactPatch, Unsupported};
use serde_json::Value;

use super::{Contact, ContactCard, MediaType, Raw, VCardCodec, card, non_empty, texts};
use crate::patch::{
    self, Block, Doc, Map, Res, differing, escape, members, naming, obj, raw_value, refuse,
    refuse_fields, str_of,
};

impl CodecWrite<Contact> for VCardCodec {
    fn encode(base: Option<&Raw>, patch: &ContactPatch) -> Result<Raw, Unsupported> {
        encode(base, &patch.0).map_err(|e| naming(e, || members(&patch.0)))
    }

    /// `N` keeps components by kind, not in order: they are put in the
    /// order they decode in (stable, so repeated kinds keep theirs).
    fn project(canonical: &ContactCard) -> ContactCard {
        let mut c = canonical.clone();
        if let Some(n) = &mut c.name {
            n.components.sort_by_key(|p| {
                super::N_ORDER
                    .iter()
                    .position(|k| *k == p.kind)
                    .unwrap_or(super::N_ORDER.len())
            });
        }
        c
    }

    fn lift(base: &ContactCard, current: &Raw) -> Result<ContactPatch, Unsupported> {
        let current = super::parse(current)
            .and_then(|c| card(&c))
            .map_err(Unsupported::new)?;
        Ok(ContactPatch(patch::diff(&obj(base)?, &obj(&current)?)))
    }
}

const FIELDS: &[&str] = &[
    "name",
    "nicknames",
    "organizations",
    "titles",
    "emails",
    "phones",
    "addresses",
    "links",
    "notes",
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
    let old_json = obj(&old)?;
    let mut new_json = Value::Object(old_json.clone());
    patch::apply(&mut new_json, patch)?;
    let expected: ContactCard = serde_json::from_value(new_json)
        .map_err(|e| Unsupported::new(format!("patched card is invalid: {e}")))?;
    let new_json = obj(&<VCardCodec as CodecWrite<Contact>>::project(&expected))?;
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
    let wrong = differing(&obj(&got)?, &new_json);
    if !wrong.is_empty() {
        return refuse_fields(
            wrong,
            "the patched body does not decode to the patched card",
        );
    }
    Ok(out)
}

fn items<'a>(m: &'a Map, k: &str) -> &'a [Value] {
    m.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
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
    let text = |v: &Value| Ok(escape(v.as_str().unwrap_or("")));
    if changed("titles") {
        let to_line = |v: &Value| Ok(Some(format!("TITLE:{}", escape(v.as_str().unwrap_or("")))));
        list(b, ("titles", "TITLE", ""), old, new, &text, &to_line)?;
    }
    if changed("notes") {
        let to_line = |v: &Value| Ok(Some(format!("NOTE:{}", escape(v.as_str().unwrap_or("")))));
        list(b, ("notes", "NOTE", ""), old, new, &text, &to_line)?;
    }
    if changed("organizations") {
        let org = |v: &Value| {
            let mut parts = vec![escape(str_of(v.get("name")))];
            parts.extend(
                v.get("units")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(escape),
            );
            Ok(parts.join(";"))
        };
        let to_line = |v: &Value| Ok(Some(format!("ORG:{}", org(v)?)));
        list(b, ("organizations", "ORG", ""), old, new, &org, &to_line)?;
    }
    if changed("emails") {
        let value = |v: &Value| Ok(escape(str_of(v.get("address"))));
        let to_line = |v: &Value| typed(v4, "EMAIL", v, &value(v)?);
        list(
            b,
            ("emails", "EMAIL", "address"),
            old,
            new,
            &value,
            &to_line,
        )?;
    }
    if changed("phones") {
        let value = |v: &Value| Ok(escape(str_of(v.get("number"))));
        let to_line = |v: &Value| typed(v4, "TEL", v, &value(v)?);
        list(b, ("phones", "TEL", "number"), old, new, &value, &to_line)?;
    }
    if changed("links") {
        let value = |v: &Value| Ok(str_of(v.get("uri")).to_owned());
        let to_line = |v: &Value| typed(v4, "URL", v, &value(v)?);
        list(b, ("links", "URL", "uri"), old, new, &value, &to_line)?;
    }
    if changed("addresses") {
        addresses(b, v4, old, new)?;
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

/// Lines `prop` that decode to the items of member `k`: those with a
/// non-empty first value, in order.
fn item_lines(b: &Block<VCardEntry>, prop: &str) -> Vec<usize> {
    b.all(prop)
        .into_iter()
        .filter(|&i| {
            b.lines[i]
                .entry
                .as_ref()
                .is_some_and(|e| texts(e).iter().any(|t| non_empty(t).is_some()))
        })
        .collect()
}

/// Edits the lines `prop` of list member `k`, one line per item: a changed
/// item whose members other than `primary` (all of it when empty) are equal
/// gets its value replaced, a removed one loses its line, a new one is appended by `to_line`.
fn list(
    b: &mut Block<VCardEntry>,
    (k, prop, primary): (&str, &str, &str),
    old: &Map,
    new: &Map,
    value: &dyn Fn(&Value) -> Res<String>,
    to_line: &dyn Fn(&Value) -> Res<Option<String>>,
) -> Res<()> {
    let (o, n) = (items(old, k), items(new, k));
    let lines = item_lines(b, prop);
    if lines.len() != o.len() {
        return refuse_fields(vec![k.into()], "lines do not match the items");
    }
    // An empty `primary`: the value is the whole item.
    let rest = |v: &Value| {
        let mut v = v.clone();
        match v.as_object_mut() {
            _ if primary.is_empty() => return Value::Null,
            Some(m) => {
                m.remove(primary);
            }
            None => {}
        }
        v
    };
    for i in 0..o.len().max(n.len()) {
        let field = || vec![format!("{k}/{i}")];
        match (lines.get(i).zip(o.get(i)), n.get(i)) {
            (Some((&l, ov)), Some(nv)) if ov != nv => {
                if rest(ov) != rest(nv) {
                    return refuse_fields(field(), "only the value of an existing item is written");
                }
                b.set_value(l, &value(nv)?)?;
            }
            (Some((&l, _)), None) => remove_grouped(b, l),
            (None, Some(nv)) => {
                let Some(line) = to_line(nv)? else {
                    return refuse_fields(field(), "new items are not written");
                };
                match b.all(prop).last() {
                    Some(&l) => b.insert_after(l, line),
                    None => b.insert(line),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Removes line `i` and the other lines of its group (`itemN.`).
fn remove_grouped(b: &mut Block<VCardEntry>, i: usize) {
    let group = |t: &str| {
        let name = t.split([':', ';']).next().unwrap_or("");
        name.rsplit_once('.').map(|(g, _)| g.to_ascii_uppercase())
    };
    if let Some(g) = group(b.text(i)) {
        for k in 0..b.lines.len() {
            if b.lines[k].own && group(&b.lines[k].text).as_deref() == Some(g.as_str()) {
                b.remove(k);
            }
        }
    }
    b.remove(i);
}

/// A new `EMAIL`, `TEL` or `URL` line with its contexts, features and
/// preference as `TYPE`/`PREF`.
fn typed(v4: bool, prop: &str, v: &Value, value: &str) -> Res<Option<String>> {
    if v.get("label").is_some() {
        // shortcut: a label needs an Apple group (`itemN.X-ABLabel`); upgrade if labels are written.
        return Ok(None);
    }
    let words = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|t| {
                if t == "private" {
                    "home".to_owned()
                } else {
                    t.to_owned()
                }
            })
            .collect()
    };
    let mut types = words("features");
    types.extend(words("contexts"));
    let pref = v.get("pref").and_then(Value::as_u64);
    let mut line = prop.to_owned();
    if v4 {
        if !types.is_empty() {
            line.push_str(&format!(";TYPE={}", types.join(",")));
        }
        if let Some(p) = pref {
            line.push_str(&format!(";PREF={p}"));
        }
    } else {
        if prop == "EMAIL" {
            line.push_str(";TYPE=INTERNET");
        }
        for t in &types {
            line.push_str(&format!(";TYPE={}", t.to_ascii_uppercase()));
        }
        match pref {
            None => {}
            Some(1) => line.push_str(";TYPE=pref"),
            Some(_) => return Ok(None),
        }
    }
    Ok(Some(format!("{line}:{value}")))
}

/// `ADR` lines: the street keeps its raw PO box and extended parts while
/// unchanged.
fn addresses(b: &mut Block<VCardEntry>, v4: bool, old: &Map, new: &Map) -> Res<()> {
    const PARTS: [&str; 4] = ["locality", "region", "postcode", "country"];
    let value = |raw: Option<&str>, o: Option<&Value>, v: &Value| -> String {
        let kept: Vec<String> = match (raw, o) {
            (Some(raw), Some(o)) if str_of(o.get("street")) == str_of(v.get("street")) => {
                split_unescaped(raw).into_iter().take(3).collect()
            }
            _ => vec![
                String::new(),
                String::new(),
                escape(str_of(v.get("street"))),
            ],
        };
        let mut parts = kept;
        parts.resize(3, String::new());
        parts.extend(PARTS.iter().map(|p| escape(str_of(v.get(p)))));
        parts.join(";")
    };
    let (o, n) = (items(old, "addresses"), items(new, "addresses"));
    let lines = item_lines(b, "ADR");
    if lines.len() != o.len() {
        return refuse_fields(vec!["addresses".into()], "lines do not match the items");
    }
    let rest = |v: &Value| {
        let mut v = v.clone();
        if let Some(m) = v.as_object_mut() {
            for k in PARTS.iter().chain(&["street"]) {
                m.remove(*k);
            }
        }
        v
    };
    for i in 0..o.len().max(n.len()) {
        let field = || vec![format!("addresses/{i}")];
        match (lines.get(i).zip(o.get(i)), n.get(i)) {
            (Some((&l, ov)), Some(nv)) if ov != nv => {
                if rest(ov) != rest(nv) {
                    return refuse_fields(
                        field(),
                        "only the parts of an existing address are written",
                    );
                }
                let v = value(Some(raw_value(b.text(l))), Some(ov), nv);
                b.set_value(l, &v)?;
            }
            (Some((&l, _)), None) => remove_grouped(b, l),
            (None, Some(nv)) => {
                if nv.get("full").is_some() {
                    return refuse_fields(field(), "an address label is not written");
                }
                let Some(line) = typed(v4, "ADR", nv, &value(None, None, nv))? else {
                    return refuse_fields(field(), "new items are not written");
                };
                match b.all("ADR").last() {
                    Some(&l) => b.insert_after(l, line),
                    None => b.insert(line),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The parts of a structured value, split at unescaped `;`, kept escaped.
fn split_unescaped(raw: &str) -> Vec<String> {
    let (mut out, mut cur, mut esc) = (Vec::new(), String::new(), false);
    for c in raw.chars() {
        match c {
            ';' if !esc => out.push(std::mem::take(&mut cur)),
            c => {
                esc = c == '\\' && !esc;
                cur.push(c);
            }
        }
    }
    out.push(cur);
    out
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
