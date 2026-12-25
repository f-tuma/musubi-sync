//! The edit of an item of some occurrences only (an invitation to some
//! occurrences of a series): components with a `RECURRENCE-ID` and no
//! master. Each component is one occurrence and changes only where that
//! occurrence does, whichever of them is the base before and after the
//! patch. An occurrence the item does not hold is refused.

use std::collections::BTreeMap;

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::write::Unsupported;

use super::in_place::{comp, edit_checked, exceptions, form};
use super::value::member;
use super::{
    DateTime, Form, Named, Value, Writable, alert_keys, cancelled, effective, excluded, key,
    local_in, overrides, own, zone,
};
use crate::ical::{NOT_PATCHED, Parts};
use crate::patch::{self, Doc, Map, PLine, Res, refuse_fields};

/// The occurrences of an item of some occurrences by key: `None` excluded,
/// else its members as an override patches them.
type Occurrences = BTreeMap<DateTime, Option<Map>>;

/// The edited body, and the `SEQUENCE` of each restored component by key.
pub(super) fn edit<T: Writable>(
    doc: &Doc<ICalendar>,
    parts: &Parts<T>,
    base: usize,
    old: &Map,
    new: &Map,
    named: Named,
) -> Res<(String, Vec<(String, Value)>)> {
    let base_part = &parts[base].1;
    let rid = base_part
        .rid
        .as_ref()
        .ok_or_else(|| Unsupported::new("no RECURRENCE-ID"))?;
    let first = local_in(rid, base_part.zone.as_ref()).map_err(Unsupported::new)?;
    let mut comps = exceptions(parts, base)?;
    comps.insert(first, base);
    let key_of = |m: &Map| base_key(m, old, first);
    let (was, now) = (
        occurrences::<T>(old, key_of(old)?)?,
        occurrences::<T>(new, key_of(new)?)?,
    );
    let (read, patched) = (
        occurrences::<T>(named.read, key_of(named.read)?)?,
        occurrences::<T>(named.patched, key_of(named.patched)?)?,
    );
    if let Some(k) = now.keys().find(|k| !comps.contains_key(k)) {
        return refuse_fields(
            vec![format!("recurrenceOverrides/{}", key(*k)?)],
            "the item holds only some occurrences, and this one is not among them",
        );
    }
    let mut changes = Vec::new();
    let mut kept = Vec::new();
    for (&at, &j) in &comps {
        let field = format!("recurrenceOverrides/{}", key(at)?);
        let c = comp(doc, parts[j].0)?;
        let (begin, end) = (doc.comps[c].begin, doc.comps[c].end + 1);
        let p = &parts[j].1;
        let alerts = |m: &Occurrences| {
            m.get(&at)
                .and_then(Option::as_ref)
                .map(alert_keys)
                .unwrap_or_default()
        };
        let form = Form {
            alerts: Some((alerts(&read), alerts(&patched))),
            ..form(&p.zone, base_part)
        };
        let lines = match (was.get(&at), now.get(&at)) {
            (_, None) if !named.names(&field) => {
                return refuse_fields(
                    vec![field],
                    "the patch does not name the occurrence whose component would go",
                );
            }
            (_, None) => Vec::new(),
            (a, Some(b)) if a == Some(b) => continue,
            (_, Some(None)) => {
                let mut b = doc.block(c);
                b.put("STATUS", Some("CANCELLED"))?;
                b.lines
            }
            (Some(Some(was)), Some(Some(now))) => {
                let mut b = doc.block(c);
                edit_checked::<T>(&mut b, &form, was, now, &field)?;
                b.lines
            }
            // Cancelled before: its status goes, its other lines and its
            // `SEQUENCE` stay unless the patch sets one.
            (_, Some(Some(now))) => {
                let mut b = doc.block(c);
                b.put("STATUS", None)?;
                let mut was = own(p, base_part)?;
                T::without_status(&mut was)?;
                let mut now = now.clone();
                let set = musubi_model::patch::at(named.patched, &format!("{field}/sequence"));
                if set.is_none() && was.get("sequence") != now.get("sequence") {
                    let sequence = was.get("sequence").cloned().unwrap_or(Value::Null);
                    now.insert("sequence".into(), sequence.clone());
                    kept.push((key(at)?, sequence));
                }
                let form = Form {
                    alerts: form.alerts.map(|(_, now)| (alert_keys(&was), now)),
                    ..form
                };
                edit_checked::<T>(&mut b, &form, &was, &now, &field)?;
                b.lines
            }
        };
        changes.push((begin, end, lines));
    }
    let master = comp(doc, parts[base].0)?;
    let written = zone::written(doc, &changes);
    if let Some((begin, end, lines)) =
        zone::regenerated(doc, master, T::TEMPLATE.1, old, new, &written)?
    {
        let lines = lines.into_iter().map(|text| PLine::<ICalendarEntry> {
            text,
            orig: None,
            own: true,
            entry: None,
        });
        changes.push((begin, end + 1, lines.collect()));
    }
    Ok((doc.render(changes)?, kept))
}

/// The key of the base occurrence of `item`: that of `old` while its
/// recurrence id stays, else its recurrence id, read in its zone.
fn base_key(item: &Map, old: &Map, first: DateTime) -> Res<DateTime> {
    let same = |k: &str| item.get(k) == old.get(k);
    if same("recurrenceId") && same("recurrenceIdTimeZone") {
        return Ok(first);
    }
    if !same("recurrenceIdTimeZone") && item.get("recurrenceIdTimeZone") != item.get("timeZone") {
        return refuse_fields(
            vec!["recurrenceIdTimeZone".into()],
            "the recurrence id is in another zone than the item",
        );
    }
    member::<DateTime>(item, "recurrenceId")?.ok_or_else(|| Unsupported::new("no recurrence id"))
}

/// The occurrences of `item`, whose base occurrence is at `first`. The base
/// has its own start; an override at its key patches it alone.
fn occurrences<T: Writable>(item: &Map, first: DateTime) -> Res<Occurrences> {
    let all = overrides(item)?;
    let mut out = Occurrences::new();
    let mut base = Value::Object(
        item.iter()
            .filter(|(k, _)| !NOT_PATCHED.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );
    let own = all.get(&first);
    if let Some(o) = own.filter(|_| !excluded(own)) {
        patch::apply(&mut base, o)?;
    }
    let Value::Object(base) = base else {
        return Err(Unsupported::new("override is not an object"));
    };
    let live = !excluded(own) && !gone::<T>(item, &base)?;
    out.insert(first, live.then_some(base));
    for (at, o) in all.iter().filter(|(at, _)| **at != first) {
        let m = match excluded(Some(o)) {
            true => None,
            false => Some(effective(item, Some(o), *at)?),
        };
        let live = match m {
            Some(m) if !gone::<T>(item, &m)? => Some(m),
            _ => None,
        };
        out.insert(*at, live);
    }
    Ok(out)
}

/// The occurrence `m` of `item` is cancelled: its component would decode
/// as excluded.
fn gone<T: Writable>(item: &Map, m: &Map) -> Res<bool> {
    let mut full = m.clone();
    for k in NOT_PATCHED.iter().filter(|k| **k != "recurrenceOverrides") {
        if let Some(v) = item.get(*k) {
            full.insert((*k).to_owned(), v.clone());
        }
    }
    cancelled::<T>(&full)
}
