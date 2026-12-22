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
//! (`itemN.X-ABLabel`). An item whose types, preference or label change,
//! and a new item, get a line of their own written anew (with its group
//! for a label); the other items' lines stay as they are. What a card does
//! not store of a contact ([`super::project`]) is [`Unsupported`] when a
//! patch sets it.

use calcard::vcard::{VCard, VCardEntry};
use musubi_model::contact::NameComponentKind;
use musubi_model::event::PatchObject;
use musubi_model::write::{CodecWrite, ContactPatch, Unsupported};
use serde_json::Value;

use super::{Contact, ContactCard, MediaType, Raw, VCardCodec, card, non_empty, texts};
use crate::patch::{
    self, Block, Doc, Map, Res, differing, escape, members, naming, obj, param_value, raw_value,
    refuse, refuse_fields, str_of,
};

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
    let mut groups = Groups::of(b);
    for (k, props, primary) in [
        ("emails", &["EMAIL"][..], "address"),
        ("phones", &["TEL"][..], "number"),
        ("links", &["URL"][..], "uri"),
        ("addresses", &["ADR"][..], ""),
        (
            "onlineServices",
            &["IMPP", "SOCIALPROFILE", "X-SOCIALPROFILE"][..],
            "",
        ),
        ("photos", &["PHOTO"][..], ""),
    ] {
        if !changed(k) {
            continue;
        }
        // In place where only values change; else the changed items' lines
        // are written anew.
        let mut trial = b.clone();
        let in_place = match k {
            "emails" | "phones" | "links" => {
                let value = |v: &Value| Ok(item_value(k, v));
                let none = |_: &Value| Ok(None);
                list(&mut trial, (k, props[0], primary), old, new, &value, &none)
            }
            "addresses" => addresses(&mut trial, v4, old, new),
            _ => refuse("not edited in place"),
        };
        match in_place {
            Ok(()) => *b = trial,
            Err(_) => relist(b, v4, (k, props), old, new, &mut groups)?,
        }
    }
    if changed("anniversaries") {
        const DATES: [(&str, &str); 3] = [
            ("BDAY", "birth"),
            ("ANNIVERSARY", "wedding"),
            ("DEATHDATE", "death"),
        ];
        for (prop, _) in DATES {
            b.put(prop, None)?;
        }
        for a in items(new, "anniversaries") {
            let kind = str_of(a.get("kind"));
            let Some((prop, _)) = DATES.iter().find(|(_, k)| *k == kind) else {
                return refuse_fields(vec!["anniversaries".into()], "unknown anniversary");
            };
            let part = |k: &str| a.get("date").and_then(|d| d.get(k)).and_then(Value::as_u64);
            let (Some(m), Some(d)) = (part("month"), part("day")) else {
                return refuse_fields(vec!["anniversaries".into()], "a date without its day");
            };
            b.insert(match (part("year"), v4) {
                (Some(y), _) => format!("{prop}:{y:04}{m:02}{d:02}"),
                (None, true) => format!("{prop}:--{m:02}{d:02}"),
                // vCard 3.0 has no date without a year; Apple's form.
                (None, false) => format!("{prop};X-APPLE-OMIT-YEAR=1604:1604{m:02}{d:02}"),
            });
        }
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

/// Lines `prop` that decode to the items of member `k`: those with a
/// non-empty first value, in order.
fn item_lines_of(b: &Block<VCardEntry>, prop: &str) -> Vec<usize> {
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
    let lines = item_lines_of(b, prop);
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

/// The value of an `EMAIL`, `TEL` or `URL` line.
fn item_value(k: &str, v: &Value) -> String {
    match k {
        "emails" => escape(str_of(v.get("address"))),
        "phones" => escape(str_of(v.get("number"))),
        _ => str_of(v.get("uri")).to_owned(),
    }
}

/// Apple groups (`itemN.`) for lines with a label.
struct Groups(u32);

impl Groups {
    /// Past the groups `b` uses.
    fn of(b: &Block<VCardEntry>) -> Groups {
        let used = b.lines.iter().filter_map(|l| {
            let (group, _) = l.text.split([':', ';']).next()?.rsplit_once('.')?;
            group
                .to_ascii_lowercase()
                .strip_prefix("item")?
                .parse()
                .ok()
        });
        Groups(used.max().unwrap_or(0))
    }

    fn next(&mut self) -> String {
        self.0 += 1;
        format!("item{}", self.0)
    }
}

/// The lines of item `v` of list member `k`: its property with contexts,
/// features and preference as `TYPE`/`PREF`, and for a label the Apple
/// `X-ABLabel` line of its group.
fn item_lines(v4: bool, k: &str, v: &Value, groups: &mut Groups) -> Res<Vec<String>> {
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
    let (prop, value) = match k {
        "emails" => ("EMAIL", item_value(k, v)),
        "phones" => ("TEL", item_value(k, v)),
        "links" => ("URL", item_value(k, v)),
        "addresses" => ("ADR", address_value(None, None, v)),
        "onlineServices" => ("IMPP", str_of(v.get("uri")).to_owned()),
        "photos" => ("PHOTO", str_of(v.get("uri")).to_owned()),
        _ => return refuse_fields(vec![k.into()], "not a list of lines"),
    };
    if k == "photos" && v.get("source").and_then(Value::as_str) != Some("uri") {
        return refuse_fields(
            vec![k.into()],
            "the bytes of a photo are not in the document",
        );
    }
    let mut types = words("features");
    types.extend(words("contexts"));
    let mut line = prop.to_owned();
    if let Some(service) = v.get("service").and_then(Value::as_str) {
        line.push_str(&format!(";X-SERVICE-TYPE={}", param_value(service)));
    }
    if let (true, Some(full)) = (k == "addresses", v.get("full").and_then(Value::as_str)) {
        line.push_str(&format!(";LABEL=\"{}\"", full.replace('\n', "\\n")));
    }
    let pref = v.get("pref").and_then(Value::as_u64);
    if v4 {
        if !types.is_empty() {
            line.push_str(&format!(";TYPE={}", types.join(",")));
        }
        if let Some(p) = pref {
            line.push_str(&format!(";PREF={p}"));
        }
    } else {
        match k {
            "emails" => line.push_str(";TYPE=INTERNET"),
            "photos" => line.push_str(";VALUE=uri"),
            _ => {}
        }
        for t in &types {
            line.push_str(&format!(";TYPE={}", t.to_ascii_uppercase()));
        }
        // vCard 3.0 marks the preferred entry by a type; a rank beyond the
        // first is the 4.0 parameter, which 3.0 readers pass over.
        match pref {
            Some(1) => line.push_str(";TYPE=pref"),
            Some(p) => line.push_str(&format!(";PREF={p}")),
            None => {}
        }
    }
    Ok(match v.get("label").and_then(Value::as_str) {
        Some(label) => {
            let group = groups.next();
            vec![
                format!("{group}.{line}:{value}"),
                format!("{group}.X-ABLabel:{}", escape(label)),
            ]
        }
        None => vec![format!("{line}:{value}")],
    })
}

/// The lines of list member `k` after a change an edit in place does not
/// reach (types, a preference, a label, an item in between): an unchanged
/// item keeps its line, a changed one gets new lines in its place, a
/// removed one loses its line and group, new ones are appended.
fn relist(
    b: &mut Block<VCardEntry>,
    v4: bool,
    (k, props): (&str, &[&str]),
    old: &Map,
    new: &Map,
    groups: &mut Groups,
) -> Res<()> {
    let (o, n) = (items(old, k), items(new, k));
    let lines: Vec<usize> = (0..b.lines.len())
        .filter(|&i| {
            let l = &b.lines[i];
            l.own
                && !l.text.is_empty()
                && props.contains(&l.name().as_str())
                && l.entry.as_ref().is_some_and(|e| {
                    // An embedded photo is not an item of the projection.
                    !matches!(
                        e.values.first(),
                        Some(calcard::vcard::VCardValue::Binary(_))
                    ) && (texts(e).iter().any(|t| non_empty(t).is_some())
                        || (k == "addresses" && super::address(e).is_some()))
                })
        })
        .collect();
    if lines.len() != o.len() {
        return refuse_fields(vec![k.into()], "lines do not match the items");
    }
    let mut added = Vec::new();
    for item in n.iter().skip(o.len()) {
        added.extend(item_lines(v4, k, item, groups)?);
    }
    // From the last line up, so the earlier indices stay.
    for i in (0..o.len()).rev() {
        match n.get(i) {
            Some(item) if *item == o[i] => {}
            Some(item) => {
                for line in item_lines(v4, k, item, groups)?.into_iter().rev() {
                    b.insert_after(lines[i], line);
                }
                remove_grouped(b, lines[i]);
            }
            None => remove_grouped(b, lines[i]),
        }
    }
    // After the member's last line, as an edit in place appends.
    let mut last = (0..b.lines.len()).rev().find(|&i| {
        let l = &b.lines[i];
        l.own && !l.text.is_empty() && props.contains(&l.name().as_str())
    });
    // Past the other lines of its group (its label).
    let group = |t: &str| {
        let name = t.split([':', ';']).next().unwrap_or("");
        name.rsplit_once('.').map(|(g, _)| g.to_ascii_uppercase())
    };
    while let Some(i) = last {
        let grouped = group(&b.lines[i].text);
        let next = b.lines.get(i + 1).map(|l| group(&l.text));
        if grouped.is_none() || next != Some(grouped) {
            break;
        }
        last = Some(i + 1);
    }
    for line in added {
        match last {
            Some(i) => {
                b.insert_after(i, line);
                last = Some(i + 1);
            }
            None => b.insert(line),
        }
    }
    Ok(())
}

/// The value of an `ADR` line for address `v`: with the raw PO box and
/// extended parts of the line it replaces (`raw`, of `o`) while its street
/// is unchanged.
fn address_value(raw: Option<&str>, o: Option<&Value>, v: &Value) -> String {
    const PARTS: [&str; 4] = ["locality", "region", "postcode", "country"];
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
}

/// `ADR` lines edited in place: the parts of an existing address change,
/// the street keeps its raw PO box and extended parts while unchanged, the
/// last addresses go.
fn addresses(b: &mut Block<VCardEntry>, _v4: bool, old: &Map, new: &Map) -> Res<()> {
    const PARTS: [&str; 5] = ["street", "locality", "region", "postcode", "country"];
    let (o, n) = (items(old, "addresses"), items(new, "addresses"));
    let lines = item_lines_of(b, "ADR");
    if lines.len() != o.len() {
        return refuse_fields(vec!["addresses".into()], "lines do not match the items");
    }
    let rest = |v: &Value| {
        let mut v = v.clone();
        if let Some(m) = v.as_object_mut() {
            for k in PARTS {
                m.remove(k);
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
                let v = address_value(Some(raw_value(b.text(l))), Some(ov), nv);
                b.set_value(l, &v)?;
            }
            (Some((&l, _)), None) => remove_grouped(b, l),
            (None, Some(_)) => return refuse_fields(field(), "a new line"),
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
