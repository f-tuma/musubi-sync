//! The People fields of a contact: its name in place, and its lists on
//! the entries Google gave us.

use std::collections::BTreeSet;

use musubi_model::ContactCard;
use musubi_model::contact::{AnniversaryKind, NameComponentKind};
use musubi_model::patch::{self, Map};
use serde_json::{Value, json};

use super::{Res, done, opt, to_raw};
use crate::people::{FieldMetadata, NAME_FIELDS, SINGLES, chosen, metadata};

/// The list members of a contact and the People field each is read from.
const LISTS: [(&str, &str); 8] = [
    ("nicknames", "nicknames"),
    ("organizations", "organizations"),
    ("titles", "organizations"),
    ("emails", "emailAddresses"),
    ("phones", "phoneNumbers"),
    ("addresses", "addresses"),
    ("links", "urls"),
    ("notes", "biographies"),
];

pub(super) fn write_contact(
    raw: &mut Map,
    c: &ContactCard,
    changed: &BTreeSet<&str>,
    _: bool,
) -> Res<()> {
    let mut bad = Vec::new();
    let mut fields: Vec<(&str, &str)> = Vec::new();
    for &k in changed {
        match k {
            "name" => bad.extend(write_name(raw, c)),
            "anniversaries" => fields.push((k, "birthdays")),
            _ => match LISTS.iter().find(|(member, _)| *member == k) {
                Some(&(_, field)) if !fields.iter().any(|f| f.1 == field) => {
                    fields.push((k, field))
                }
                Some(_) => {}
                None => bad.push(k.to_owned()),
            },
        }
    }
    for (member, field) in fields {
        let items = pictures(c, field, &mut bad);
        // What an entry Google gave us says, as the same picture: decoded
        // alone and written as a new item would be.
        let picture = |entry: &Value| -> Option<Value> {
            let alone = json!({ "resourceName": "people/entry", field: [entry] });
            let card = crate::people::decode(&to_raw(alone.as_object()?)).ok()?;
            let card = crate::project::contact(&card).0;
            pictures(&card, field, &mut Vec::new()).into_iter().next()
        };
        if field == "organizations" && repaired(raw, &items, &picture) {
            bad.push(member.to_owned());
            continue;
        }
        if SINGLES.contains(&field) {
            single(raw, field, items.first(), &picture);
        } else if !list(raw, field, items, &picture) {
            bad.push(member.to_owned());
        }
    }
    done(bad, "Google People")
}

/// An organization and a title are one People entry, and the canonical
/// form pairs them by their places in two lists: an edit of one list that
/// moves an organization away from the title of its entry (a new
/// organization put before it) would hand that title to another
/// organization. `true` for such an edit: the documents do not say the
/// titles should move.
fn repaired(raw: &Map, items: &[Value], picture: &dyn Fn(&Value) -> Option<Value>) -> bool {
    let org = |v: &Value| (v["name"].clone(), v["department"].clone());
    let named = |v: &Value| !v["name"].is_null() || !v["department"].is_null();
    let old = raw.get("organizations").and_then(Value::as_array);
    old.into_iter().flatten().filter_map(picture).any(|was| {
        let title = &was["title"];
        named(&was)
            && !title.is_null()
            && items
                .iter()
                .any(|now| org(now) == org(&was) && now["title"] != *title)
            && items.iter().any(|now| now["title"] == *title)
    })
}

/// The entries of People `field` for the contact `c`, each with the fields
/// this module writes (`null`: absent); what has no People form is named
/// in `bad`.
fn pictures(c: &ContactCard, field: &str, bad: &mut Vec<String>) -> Vec<Value> {
    let mut items = Vec::new();
    match field {
        "nicknames" => items.extend(c.nicknames.iter().map(|n| json!({ "value": n }))),
        "biographies" => items.extend(c.notes.iter().map(|n| json!({ "value": n }))),
        "urls" => {
            let links = c.links.iter();
            items.extend(links.map(|l| json!({ "value": l.uri, "type": l.label })));
        }
        "emailAddresses" => {
            for (i, e) in c.emails.iter().enumerate() {
                match google_type(&e.contexts, &[], e.label.as_deref()) {
                    Ok(t) => items.push(json!({ "value": e.address, "type": t })),
                    Err(()) => bad.push(format!("emails/{i}")),
                }
            }
        }
        "phoneNumbers" => {
            for (i, p) in c.phones.iter().enumerate() {
                match google_type(&p.contexts, &p.features, p.label.as_deref()) {
                    Ok(t) => items.push(json!({ "value": p.number, "type": t })),
                    Err(()) => bad.push(format!("phones/{i}")),
                }
            }
        }
        "addresses" => {
            for (i, a) in c.addresses.iter().enumerate() {
                match google_type(&a.contexts, &[], None) {
                    Ok(t) => items.push(json!({
                        "type": t,
                        "formattedValue": a.full,
                        "poBox": null,
                        "streetAddress": a.street,
                        "extendedAddress": null,
                        "city": a.locality,
                        "region": a.region,
                        "postalCode": a.postcode,
                        "country": a.country,
                    })),
                    Err(()) => bad.push(format!("addresses/{i}")),
                }
            }
        }
        "birthdays" => {
            for (i, a) in c.anniversaries.iter().enumerate() {
                if a.kind != AnniversaryKind::Birth {
                    bad.push(format!("anniversaries/{i}"));
                    continue;
                }
                let mut date = json!({});
                opt(&mut date, "year", a.date.year.map(Value::from));
                opt(&mut date, "month", a.date.month.map(Value::from));
                opt(&mut date, "day", a.date.day.map(Value::from));
                items.push(json!({ "date": date }));
            }
        }
        "organizations" => {
            for i in 0..c.organizations.len().max(c.titles.len()) {
                let org = c.organizations.get(i);
                if org.is_some_and(|o| o.units.len() > 1) {
                    bad.push(format!("organizations/{i}"));
                }
                items.push(json!({
                    "name": org.and_then(|o| o.name.clone()),
                    "department": org.and_then(|o| o.units.first().cloned()),
                    "title": c.titles.get(i),
                }));
            }
        }
        _ => bad.push(field.to_owned()),
    }
    items
}

/// The entry of a [`SINGLES`] field that an edit of the contact writes: its
/// own, and of more than one the one it is read from (`reads`: the entry
/// reads as a value).
fn own_entry(entries: &[Value], reads: impl Fn(&Value) -> bool) -> Option<usize> {
    let metas: Vec<FieldMetadata> = entries.iter().map(metadata).collect();
    let own = || metas.iter().enumerate().filter(|(_, m)| m.own());
    chosen(own().filter(|(i, _)| reads(&entries[*i]))).or_else(|| chosen(own()))
}

fn entries(raw: &Map, field: &str) -> Vec<Value> {
    let old = raw.get(field).and_then(Value::as_array);
    old.cloned().unwrap_or_default()
}

fn put_entries(raw: &mut Map, field: &str, entries: Vec<Value>) {
    if entries.is_empty() {
        raw.remove(field);
    } else {
        raw.insert(field.into(), entries.into());
    }
}

/// Writes the one value of `field` (`None`: no value) into the contact's
/// own entry, a new one when it has none. Entries of other sources stay:
/// People does not write them. Without a value of the contact's own such an
/// entry is what reads again, so removing it is refused by the check of the
/// written body.
fn single(
    raw: &mut Map,
    field: &str,
    item: Option<&Value>,
    picture: &dyn Fn(&Value) -> Option<Value>,
) {
    let mut all = entries(raw, field);
    match item {
        None => all.retain(|e| !metadata(e).own()),
        Some(item) => {
            let at = own_entry(&all, |e| picture(e).is_some()).unwrap_or_else(|| {
                all.push(json!({}));
                all.len() - 1
            });
            for (k, v) in item.as_object().into_iter().flatten() {
                opt(&mut all[at], k, (!v.is_null()).then(|| v.clone()));
            }
            if field == "birthdays" {
                // The same date as free text, which would still say the old one.
                opt(&mut all[at], "text", None);
            }
        }
    }
    put_entries(raw, field, all);
}

/// The contact's own name from `name`; names of other sources stay.
fn write_name(raw: &mut Map, c: &ContactCard) -> Vec<String> {
    let mut names = entries(raw, "names");
    let Some(name) = &c.name else {
        names.retain(|n| !metadata(n).own());
        put_entries(raw, "names", names);
        return Vec::new();
    };
    let at = own_entry(&names, |_| true).unwrap_or_else(|| {
        names.push(json!({}));
        names.len() - 1
    });
    let n = &mut names[at];
    let mut bad = Vec::new();
    for (i, part) in name.components.iter().enumerate() {
        if matches!(
            part.kind,
            NameComponentKind::Surname2 | NameComponentKind::Generation
        ) {
            bad.push(format!("name/components/{i}"));
        }
    }
    for (kind, field) in NAME_FIELDS {
        let mut parts = name.components.iter().filter(|p| p.kind == kind);
        let first = parts.next().map(|p| Value::from(p.value.clone()));
        if parts.next().is_some() {
            bad.push("name/components".to_owned());
        }
        opt(n, field, first);
    }
    // shortcut: People derives `displayName` itself (output only); it is set
    // here so the body decodes to the patched name, and `unstructuredName`
    // carries it to Google. The response is the stored base, so Google's own
    // form wins after the write; refine if the two differ in practice.
    let full = name.full.clone().map(Value::from);
    opt(n, "displayName", full.clone());
    opt(n, "unstructuredName", full);
    raw.insert("names".into(), names.into());
    bad
}

/// Fields of an entry that Google manages itself (which source it came
/// from, whether it is the primary one, its display forms): no data of the
/// user, so never a reason to keep an entry or to refuse an edit.
const MANAGED: [&str; 4] = [
    "metadata",
    "formattedType",
    "canonicalForm",
    "formattedValue",
];

/// Brings the entries of list `field` to `items`, on the entries Google
/// gave us. `picture` says what an old entry reads as, in the form of an
/// item. An entry that reads as an item is that item's entry and stays
/// value for value, wherever it stands; a changed one
/// ([`patch::align`]: alike by `value`, or the one item between the same
/// unchanged neighbours) starts from its own entry and gets only the fields
/// whose reading changed; only a new item is written from nothing. An
/// entry that reads as no item stays where it is. `false` when an entry
/// with more than its picture (Google's `metadata`, a field no member
/// reads) would have to go without the documents saying which new item, if
/// any, it became, or when an entry of another source (the person's Google
/// profile), which People does not write, would change or go: nothing is
/// written then.
fn list(
    raw: &mut Map,
    field: &str,
    items: Vec<Value>,
    picture: &dyn Fn(&Value) -> Option<Value>,
) -> bool {
    let old = entries(raw, field);
    let own = |x: usize| metadata(&old[x]).own();
    // The entries that read as items, with their reading.
    let read: Vec<(usize, Value)> = old
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some((i, picture(e)?)))
        .collect();
    let alike = |a: &(usize, Value), b: &Value| {
        a.1.get("value").is_some() && a.1.get("value") == b.get("value")
    };
    let near = |a: &(usize, Value), b: &Value| patch::one_member_apart(&a.1, b);
    let ops = patch::align(&read, &items, |a, b| a.1 == *b, alike, near);
    let plain = |(i, said): &(usize, Value)| {
        let entry = old[*i].as_object();
        entry.into_iter().flatten().all(|(k, v)| match said.get(k) {
            Some(s) => s == v,
            None => MANAGED.contains(&k.as_str()),
        })
    };
    let mut out: Vec<Value> = Vec::new();
    // An entry that reads as no item keeps its place after the one before it.
    let mut carried = 0;
    let unread = |out: &mut Vec<Value>, carried: &mut usize, upto: usize| {
        for (i, e) in old.iter().enumerate().take(upto).skip(*carried) {
            if !read.iter().any(|r| r.0 == i) {
                out.push(e.clone());
            }
        }
        *carried = (*carried).max(upto);
    };
    for op in ops {
        match op {
            patch::Aligned::Kept(x, _) => {
                unread(&mut out, &mut carried, read[x].0);
                out.push(old[read[x].0].clone());
            }
            patch::Aligned::Changed(x, _)
            | patch::Aligned::Removed(x)
            | patch::Aligned::Unsure(x)
                if !own(read[x].0) =>
            {
                return false;
            }
            patch::Aligned::Changed(x, j) => {
                unread(&mut out, &mut carried, read[x].0);
                let mut entry = old[read[x].0].clone();
                for (k, v) in items[j].as_object().into_iter().flatten() {
                    if read[x].1.get(k) != Some(v) {
                        opt(&mut entry, k, (!v.is_null()).then(|| v.clone()));
                    }
                }
                if field == "addresses"
                    && read[x].1.get("streetAddress") != items[j].get("streetAddress")
                {
                    street(
                        &mut entry,
                        &old[read[x].0],
                        items[j]["streetAddress"].as_str(),
                    );
                }
                out.push(entry);
            }
            // An entry that moved goes along as it is.
            patch::Aligned::Moved(x, _) => out.push(old[read[x].0].clone()),
            patch::Aligned::Added(j) => {
                let mut entry = json!({});
                for (k, v) in items[j].as_object().into_iter().flatten() {
                    opt(&mut entry, k, (!v.is_null()).then(|| v.clone()));
                }
                out.push(entry);
            }
            patch::Aligned::Removed(_) => {}
            patch::Aligned::Unsure(x) => {
                if !plain(&read[x]) {
                    return false;
                }
            }
        }
    }
    unread(&mut out, &mut carried, old.len());
    put_entries(raw, field, out);
    true
}

/// The street of an address entry that has a PO box or an extended address
/// too. All three read as the lines of one street, so the new street goes
/// back to the fields its lines came from where it has as many lines; a
/// street with another number of lines is the whole street, and the other
/// two fields go.
fn street(entry: &mut Value, was: &Value, new: Option<&str>) {
    const PARTS: [&str; 3] = ["poBox", "streetAddress", "extendedAddress"];
    let held: Vec<&str> = PARTS
        .into_iter()
        .filter(|k| was[*k].as_str().is_some_and(|v| !v.is_empty()))
        .collect();
    let lines: Vec<&str> = new.map(|n| n.split('\n').collect()).unwrap_or_default();
    if held.len() > 1 && lines.len() == held.len() {
        for (k, line) in held.into_iter().zip(lines) {
            opt(entry, k, Some(line.into()));
        }
    } else {
        opt(entry, "poBox", None);
        opt(entry, "extendedAddress", None);
        opt(entry, "streetAddress", new.map(Value::from));
    }
}

/// People `type` of an entry: the label, or `home`/`work` with `Mobile`,
/// `Fax` or `Pager` where Google has that type (the inverse of
/// `people::classify`).
pub(crate) fn google_type(
    contexts: &[String],
    features: &[String],
    label: Option<&str>,
) -> Result<Value, ()> {
    if let Some(l) = label {
        return if contexts.is_empty() && features.is_empty() {
            Ok(l.into())
        } else {
            Err(())
        };
    }
    let context = match contexts {
        [] => "",
        [c] if c == "private" => "home",
        [c] if c == "work" => "work",
        _ => return Err(()),
    };
    let feature = match features {
        [] => "",
        [f] if f == "cell" => "mobile",
        [f] if f == "fax" => "fax",
        [f] if f == "pager" => "pager",
        _ => return Err(()),
    };
    // Only Google's own types: `homeMobile` would be a custom label.
    Ok(match (context, feature) {
        ("", "") => Value::Null,
        (c, "") => c.into(),
        ("", f @ ("mobile" | "pager")) => f.into(),
        ("home", "fax") => "homeFax".into(),
        ("work", "fax") => "workFax".into(),
        ("work", "mobile") => "workMobile".into(),
        ("work", "pager") => "workPager".into(),
        _ => return Err(()),
    })
}
