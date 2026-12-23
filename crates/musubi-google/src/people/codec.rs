//! [`PeopleCodec`]: a `Person` resource read as a contact card.

use jiff::Timestamp;
use musubi_model::contact::{
    Address, Anniversary, AnniversaryKind, EmailAddress, Link, Name, NameComponent,
    NameComponentKind, Organization, PartialDate, Phone, Photo,
};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::{Contact, ContactCard, Raw};
use serde::Deserialize;
use serde_json::Value;

/// `Codec<Contact>` for Google People `Person` resources.
///
/// `resourceName` → `uid`; `names` → `name`;
/// `nicknames`; `organizations` → `organizations` (`department` as the unit)
/// and their `title` → `titles`; `emailAddresses`, `phoneNumbers` and
/// `addresses` with `type` as contexts (`home` → `private`, `work` → `work`)
/// and features (`mobile` → `cell`, `…Fax` → `fax`, `…Pager` → `pager`), a
/// custom `type` as the label, `metadata.primary` as `pref: 1`; `urls` →
/// `links`; `biographies` → `notes`; `birthdays` → the birth anniversary;
/// non-default `photos` → photo URIs; the update time of the contact source →
/// `updated`. `memberships` and `clientData` stay in the raw layer only.
///
/// Of `names`, `biographies` and `birthdays` a contact holds one each, and
/// the person may carry more from other sources (the Google profile): the
/// contact's own is read ([`SINGLES`], [`chosen`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct PeopleCodec;

impl Codec<Contact> for PeopleCodec {
    const MAPPING_VERSION: u32 = 2;

    fn decode(raw: &Raw) -> Decoded<ContactCard> {
        match decode(raw) {
            Ok(card) => Decoded::Canonical(card),
            Err(reason) => Decoded::Unsupported { reason },
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Person {
    resource_name: Option<String>,
    metadata: Option<PersonMetadata>,
    names: Vec<GName>,
    nicknames: Vec<Valued>,
    organizations: Vec<GOrganization>,
    email_addresses: Vec<Typed>,
    phone_numbers: Vec<Typed>,
    addresses: Vec<GAddress>,
    urls: Vec<Typed>,
    biographies: Vec<Valued>,
    birthdays: Vec<Birthday>,
    photos: Vec<GPhoto>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PersonMetadata {
    sources: Vec<Source>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Source {
    #[serde(rename = "type")]
    kind: Option<String>,
    update_time: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct FieldMetadata {
    primary: Option<bool>,
    source: Option<Source>,
}

impl FieldMetadata {
    /// The entry is the contact's own, the only kind `updateContact`
    /// writes: of source `CONTACT`, or one that names no source, as a body
    /// this crate wrote has it.
    pub(crate) fn own(&self) -> bool {
        let kind = self.source.as_ref().and_then(|s| s.kind.as_deref());
        kind.is_none_or(|k| k == "CONTACT")
    }
}

/// The fields that hold one entry per contact ("a singleton for contact
/// sources" in the People reference).
pub(crate) const SINGLES: [&str; 3] = ["names", "biographies", "birthdays"];

/// The entry a field of [`SINGLES`] is read from: the contact's own before
/// one of another source, then the primary one, then the first.
pub(crate) fn chosen<'a>(
    entries: impl Iterator<Item = (usize, &'a FieldMetadata)>,
) -> Option<usize> {
    entries
        .min_by_key(|(_, m)| (!m.own(), m.primary != Some(true)))
        .map(|(i, _)| i)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GName {
    metadata: FieldMetadata,
    display_name: Option<String>,
    /// The other fields, among them those of [`NAME_FIELDS`].
    #[serde(flatten)]
    parts: std::collections::BTreeMap<String, serde_json::Value>,
}

/// The name components People stores, each in its own field: it keeps no
/// order of them, so a name decodes in this one.
pub(crate) const NAME_FIELDS: [(NameComponentKind, &str); 5] = [
    (NameComponentKind::Title, "honorificPrefix"),
    (NameComponentKind::Given, "givenName"),
    (NameComponentKind::Given2, "middleName"),
    (NameComponentKind::Surname, "familyName"),
    (NameComponentKind::Credential, "honorificSuffix"),
];

#[derive(Deserialize, Default)]
#[serde(default)]
struct Valued {
    metadata: FieldMetadata,
    value: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Typed {
    metadata: FieldMetadata,
    value: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GOrganization {
    name: Option<String>,
    department: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GAddress {
    metadata: FieldMetadata,
    #[serde(rename = "type")]
    kind: Option<String>,
    formatted_value: Option<String>,
    po_box: Option<String>,
    street_address: Option<String>,
    extended_address: Option<String>,
    city: Option<String>,
    region: Option<String>,
    postal_code: Option<String>,
    country: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Birthday {
    metadata: FieldMetadata,
    date: Option<GDate>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GDate {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GPhoto {
    metadata: FieldMetadata,
    url: Option<String>,
    default: Option<bool>,
}

/// What `updateContact` takes as the new value of `field`: of a field of
/// [`SINGLES`] the contact's own entries alone, because People answers 400
/// to more than one and never writes one of another source. A field that is
/// gone (`None`) is sent empty: the field mask clears it.
pub(crate) fn written(field: &str, value: Option<&Value>) -> Value {
    let mut entries = value.cloned().unwrap_or_else(|| Value::Array(Vec::new()));
    if let (true, Some(all)) = (SINGLES.contains(&field), entries.as_array_mut()) {
        all.retain(|e| metadata(e).own());
    }
    entries
}

/// The `metadata` of an entry of a person.
pub(crate) fn metadata(entry: &Value) -> FieldMetadata {
    serde_json::from_value(entry["metadata"].clone()).unwrap_or_default()
}

fn pref(m: &FieldMetadata) -> Option<u8> {
    m.primary.unwrap_or(false).then_some(1)
}

/// A non-empty string.
fn text(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

/// Google `type` → (contexts, features, label). Known types map to JSContact;
/// anything else is the user's own label.
fn classify(kind: Option<String>) -> (Vec<String>, Vec<String>, Option<String>) {
    let Some(kind) = text(kind) else {
        return (vec![], vec![], None);
    };
    let (context, rest) = if let Some(rest) = kind.strip_prefix("home") {
        (Some("private"), rest)
    } else if let Some(rest) = kind.strip_prefix("work") {
        (Some("work"), rest)
    } else {
        (None, kind.as_str())
    };
    let feature = match rest {
        "" => None,
        "Mobile" | "mobile" => Some("cell"),
        "Fax" | "fax" => Some("fax"),
        "Pager" | "pager" => Some("pager"),
        // Known types without a JSContact counterpart.
        "main" | "other" | "googleVoice" if context.is_none() => None,
        _ => return (vec![], vec![], Some(kind)),
    };
    let own = |v: Option<&str>| v.map(str::to_owned).into_iter().collect();
    (own(context), own(feature), None)
}

/// The known parts of a date, `None` when there is none: Google writes an
/// unknown part as 0 or leaves it out.
fn partial(d: &GDate) -> Option<PartialDate> {
    let mut date = PartialDate::default();
    date.year = d
        .year
        .and_then(|y| i16::try_from(y).ok())
        .filter(|y| *y != 0);
    date.month = d
        .month
        .and_then(|m| u8::try_from(m).ok())
        .filter(|m| (1..=12).contains(m));
    date.day = d
        .day
        .and_then(|v| u8::try_from(v).ok())
        .filter(|v| (1..=31).contains(v));
    (date != PartialDate::default()).then_some(date)
}

pub(crate) fn decode(raw: &Raw) -> Result<ContactCard, String> {
    if raw.media_type != MediaType::Json {
        return Err(format!("unexpected media type {:?}", raw.media_type));
    }
    let p: Person =
        serde_json::from_slice(&raw.body).map_err(|e| format!("not a Google person: {e}"))?;
    let uid = text(p.resource_name).ok_or("person without resourceName")?;
    let mut c = ContactCard::new(uid);

    let mut names = p.names;
    if let Some(at) = chosen(names.iter().map(|n| &n.metadata).enumerate()) {
        let n = names.swap_remove(at);
        let mut name = Name::default();
        for (kind, field) in NAME_FIELDS {
            let v = n.parts.get(field).and_then(serde_json::Value::as_str);
            if let Some(v) = text(v.map(str::to_owned)) {
                name.components.push(NameComponent::new(kind, v));
            }
        }
        name.full = text(n.display_name);
        c.name = Some(name);
    }

    c.nicknames = p
        .nicknames
        .into_iter()
        .filter_map(|n| text(n.value))
        .collect();
    for o in p.organizations {
        c.titles.extend(text(o.title));
        let (name, unit) = (text(o.name), text(o.department));
        if name.is_some() || unit.is_some() {
            let mut org = Organization::default();
            org.name = name;
            org.units = unit.into_iter().collect();
            c.organizations.push(org);
        }
    }
    for e in p.email_addresses {
        let Some(address) = text(e.value) else {
            continue;
        };
        let mut email = EmailAddress::new(address);
        (email.contexts, _, email.label) = classify(e.kind);
        email.pref = pref(&e.metadata);
        c.emails.push(email);
    }
    for t in p.phone_numbers {
        let Some(number) = text(t.value) else {
            continue;
        };
        let mut phone = Phone::new(number);
        (phone.contexts, phone.features, phone.label) = classify(t.kind);
        phone.pref = pref(&t.metadata);
        c.phones.push(phone);
    }
    for a in p.addresses {
        let mut adr = Address::default();
        let street: Vec<String> = [a.po_box, a.street_address, a.extended_address]
            .into_iter()
            .filter_map(text)
            .collect();
        adr.street = (!street.is_empty()).then(|| street.join("\n"));
        adr.full = text(a.formatted_value);
        adr.locality = text(a.city);
        adr.region = text(a.region);
        adr.postcode = text(a.postal_code);
        adr.country = text(a.country);
        (adr.contexts, _, _) = classify(a.kind);
        adr.pref = pref(&a.metadata);
        if adr != Address::default() {
            c.addresses.push(adr);
        }
    }
    for u in p.urls {
        let Some(uri) = text(u.value) else { continue };
        let mut link = Link::new(uri);
        link.label = text(u.kind);
        link.pref = pref(&u.metadata);
        c.links.push(link);
    }
    let notes = p.biographies.into_iter();
    let mut notes: Vec<_> = notes
        .filter_map(|b| Some((b.metadata, text(b.value)?)))
        .collect();
    if let Some(at) = chosen(notes.iter().map(|n| &n.0).enumerate()) {
        c.notes.push(notes.swap_remove(at).1);
    }
    let days: Vec<_> = p
        .birthdays
        .iter()
        .filter_map(|b| Some((&b.metadata, partial(b.date.as_ref()?)?)))
        .collect();
    if let Some(at) = chosen(days.iter().map(|d| d.0).enumerate()) {
        let birth = Anniversary::new(AnniversaryKind::Birth, days[at].1);
        c.anniversaries.push(birth);
    }
    for ph in p.photos {
        if ph.default == Some(true) {
            continue;
        }
        if let Some(uri) = text(ph.url) {
            c.photos.push(Photo::Uri {
                uri,
                pref: pref(&ph.metadata),
            });
        }
    }
    let sources = p.metadata.map(|m| m.sources).unwrap_or_default();
    let time = |s: &Source| {
        s.update_time
            .as_deref()
            .and_then(|t| t.parse::<Timestamp>().ok())
    };
    c.updated = sources
        .iter()
        .find(|s| s.kind.as_deref() == Some("CONTACT"))
        .and_then(time)
        .or_else(|| sources.iter().filter_map(time).max());
    Ok(c)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_map_to_contexts_features_or_label() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            classify(Some("workMobile".into())),
            (s(&["work"]), s(&["cell"]), None)
        );
        assert_eq!(
            classify(Some("homeFax".into())),
            (s(&["private"]), s(&["fax"]), None)
        );
        assert_eq!(
            classify(Some("pager".into())),
            (s(&[]), s(&["pager"]), None)
        );
        assert_eq!(classify(Some("other".into())), (s(&[]), s(&[]), None));
        assert_eq!(
            classify(Some("Chata".into())),
            (s(&[]), s(&[]), Some("Chata".into()))
        );
        assert_eq!(
            classify(Some("homework".into())),
            (s(&[]), s(&[]), Some("homework".into()))
        );
    }
}
