//! What a vCard stores of a canonical contact: [`CodecWrite::project`] of
//! [`VCardCodec`](super::VCardCodec).
//!
//! The result is the form [`super::card`] reads back, so `encode` writes
//! any projection: texts trimmed and empty ones left out, name components
//! in the order of `N`, contexts as `TYPE` reads them, anniversaries by
//! their property. Next to it comes what was dropped or changed in value
//! ([`Lost`]): `encode` refuses a patch that sets one of them.
//!
//! [`CodecWrite::project`]: musubi_model::write::CodecWrite::project

use musubi_model::ContactCard;
use musubi_model::contact::{AnniversaryKind, NameComponentKind, Photo};
use musubi_model::patch::Lost;

use super::{FEATURES, N_ORDER};
use crate::patch::{parameter_text, stored_text};

fn trimmed(list: &mut Vec<String>) {
    *list = std::mem::take(list)
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
}

fn text(t: &mut Option<String>) {
    *t = t
        .take()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
}

/// `TYPE` values as contexts: lower case, `home` read as `private`; a name
/// `TYPE` reads as something else (a preference, a phone feature) is none.
fn contexts(list: &mut Vec<String>, phone: bool) -> bool {
    let before = list.clone();
    *list = std::mem::take(list)
        .into_iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .map(|c| if c == "home" { "private".to_owned() } else { c })
        .filter(|c| {
            let plain = !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            plain
                && !matches!(c.as_str(), "pref" | "internet" | "x400")
                && !(phone && FEATURES.contains(&c.as_str()))
        })
        .collect();
    *list == before
}

/// A preference is 1 to 100.
fn pref(p: &mut Option<u8>) -> bool {
    let held = p.map(|n| n.clamp(1, 100));
    std::mem::replace(p, held) == held
}

/// A label as an Apple `X-ABLabel` line holds it.
fn label(l: &mut Option<String>) {
    text(l);
}

/// The `N` components of RFC 9554 past the five of vCard 3.0.
const BEYOND_3: [NameComponentKind; 2] =
    [NameComponentKind::Surname2, NameComponentKind::Generation];

/// What a vCard stores of a contact, and what it does not.
pub(crate) fn contact(c: &ContactCard) -> (ContactCard, Lost) {
    let mut lost = Lost::default();
    let mut c = c.clone();
    if let Some(n) = &mut c.name {
        // Kept as read, never set: `N` of vCard 3.0 (RFC 2426), which a
        // write composes, has five components, and servers keep no more.
        for (i, p) in n.components.iter().enumerate() {
            if BEYOND_3.contains(&p.kind) && !p.value.trim().is_empty() {
                lost.change(format!("name/components/{i}"));
            }
        }
        // `N` keeps components by kind, not in order: they are put in the
        // order they decode in (stable, so repeated kinds keep theirs).
        n.components
            .iter_mut()
            .for_each(|p| p.value = p.value.trim().to_owned());
        n.components.retain(|p| !p.value.is_empty());
        n.components.sort_by_key(|p| {
            N_ORDER
                .iter()
                .position(|k| *k == p.kind)
                .unwrap_or(N_ORDER.len())
        });
        text(&mut n.full);
    }
    c.name = c
        .name
        .take()
        .filter(|n| n.full.is_some() || !n.components.is_empty());
    trimmed(&mut c.nicknames);
    // The one comma-separated line.
    c.nicknames = c.nicknames.iter().map(|n| stored_text(n)).collect();
    trimmed(&mut c.titles);
    trimmed(&mut c.notes);
    for o in &mut c.organizations {
        text(&mut o.name);
        trimmed(&mut o.units);
    }
    c.organizations
        .retain(|o| o.name.is_some() || !o.units.is_empty());
    for (i, e) in c.emails.iter_mut().enumerate() {
        e.address = e.address.trim().to_owned();
        label(&mut e.label);
        if !(contexts(&mut e.contexts, false) & pref(&mut e.pref)) {
            lost.change(format!("emails/{i}"));
        }
    }
    c.emails.retain(|e| !e.address.is_empty());
    for (i, p) in c.phones.iter_mut().enumerate() {
        p.number = p.number.trim().to_owned();
        label(&mut p.label);
        let before = p.features.clone();
        p.features = std::mem::take(&mut p.features)
            .into_iter()
            .map(|f| f.trim().to_ascii_lowercase())
            .filter(|f| FEATURES.contains(&f.as_str()))
            .collect();
        if !(contexts(&mut p.contexts, true) & pref(&mut p.pref) & (p.features == before)) {
            lost.change(format!("phones/{i}"));
        }
    }
    c.phones.retain(|p| !p.number.is_empty());
    for (i, a) in c.addresses.iter_mut().enumerate() {
        for part in [
            &mut a.street,
            &mut a.locality,
            &mut a.region,
            &mut a.postcode,
            &mut a.country,
        ] {
            text(part);
        }
        // The label is a parameter of the line.
        let full = a.full.take().map(|f| (parameter_text(&f, true), f));
        let relabelled = full
            .as_ref()
            .is_some_and(|(held, given)| held != given.trim());
        a.full = full.map(|(held, _)| held).filter(|f| !f.is_empty());
        if !(contexts(&mut a.contexts, false) & pref(&mut a.pref)) || relabelled {
            lost.change(format!("addresses/{i}"));
        }
    }
    c.addresses.retain(|a| {
        [
            &a.full,
            &a.street,
            &a.locality,
            &a.region,
            &a.postcode,
            &a.country,
        ]
        .iter()
        .any(|p| p.is_some())
    });
    for (i, s) in c.online_services.iter_mut().enumerate() {
        s.uri = s.uri.trim().to_owned();
        let service = s.service.take().map(|v| (parameter_text(&v, false), v));
        let renamed = service
            .as_ref()
            .is_some_and(|(held, given)| held != given.trim());
        // A service named like a `TYPE` of its own is read as that.
        s.service = service.map(|(held, _)| held).filter(|v| !v.is_empty());
        if !pref(&mut s.pref) || renamed {
            lost.change(format!("onlineServices/{i}"));
        }
    }
    c.online_services.retain(|s| !s.uri.is_empty());
    for (i, l) in c.links.iter_mut().enumerate() {
        l.uri = l.uri.trim().to_owned();
        label(&mut l.label);
        if !pref(&mut l.pref) {
            lost.change(format!("links/{i}"));
        }
    }
    c.links.retain(|l| !l.uri.is_empty());
    // One property per kind, read in this order; a date needs its month
    // and day.
    let mut kept = Vec::new();
    for kind in [
        AnniversaryKind::Birth,
        AnniversaryKind::Wedding,
        AnniversaryKind::Death,
    ] {
        kept.extend(c.anniversaries.iter().filter(|a| a.kind == kind).cloned());
    }
    for (i, a) in c.anniversaries.iter().enumerate() {
        let whole = matches!((a.date.month, a.date.day), (Some(1..=12), Some(1..=31)))
            && a.date.year.is_none_or(|y| (1..=9999).contains(&y));
        if !whole || !kept.contains(a) {
            lost.drop(format!("anniversaries/{i}"));
        }
    }
    kept.retain(|a| {
        matches!((a.date.month, a.date.day), (Some(1..=12), Some(1..=31)))
            && a.date.year.is_none_or(|y| (1..=9999).contains(&y))
    });
    c.anniversaries = kept;
    // A photo is written as its address; the bytes of an embedded one are
    // not in the document.
    let mut photos = Vec::new();
    for (i, p) in std::mem::take(&mut c.photos).into_iter().enumerate() {
        match p {
            Photo::Uri { uri, mut pref } if !uri.trim().is_empty() => {
                if !self::pref(&mut pref) {
                    lost.change(format!("photos/{i}"));
                }
                photos.push(Photo::Uri {
                    uri: uri.trim().to_owned(),
                    pref,
                });
            }
            _ => lost.drop(format!("photos/{i}")),
        }
    }
    c.photos = photos;
    (c, lost)
}
