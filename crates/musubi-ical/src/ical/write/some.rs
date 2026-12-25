//! The edit of an item of some occurrences only (an invitation to some
//! occurrences of a series): components with a `RECURRENCE-ID` and no
//! master. Each component is one occurrence and changes only where that
//! occurrence does, whichever of them is the base before and after the
//! patch. An occurrence the item does not hold is refused.
//!
//! The body decodes with the earliest live occurrence as the base, or the
//! earliest of all when none is live; a cancelled occurrence beside it
//! decodes as excluded, members dropped. So that occurrence is written whole,
//! cancelled or not, and a patch that sets members of another cancelled one
//! is refused by name.

use std::collections::BTreeMap;

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::write::Unsupported;

use super::in_place::{comp, edit_checked, exceptions, form};
use super::value::member;
use super::{Cx, HashMap, parts};
use super::{
    DateTime, Form, Named, Value, Writable, alert_keys, cancelled, effective, excluded, key,
    local_in, overrides, own, zone,
};
use crate::ical::{NOT_PATCHED, Parts};
use crate::patch::{self, Doc, Map, PLine, Res, refuse_fields};

/// One occurrence of an item of some occurrences.
#[derive(Debug, Clone, PartialEq)]
struct Occurrence {
    /// Its members as an override patches them; `None` when the item holds
    /// it as excluded, which says nothing of them.
    members: Option<Map>,
    /// Not cancelled.
    live: bool,
}

/// The occurrences of an item of some occurrences by key.
type Occurrences = BTreeMap<DateTime, Occurrence>;

/// The key of the occurrence a body of `all` decodes as the base: the
/// earliest live one, else the earliest.
fn decoded_base(all: &Occurrences) -> Option<DateTime> {
    let live = all.iter().find(|(_, o)| o.live);
    live.or(all.iter().next()).map(|(at, _)| *at)
}

/// `o` without its status: what a cancelled occurrence beside the base
/// keeps of its own, nothing, compared.
fn without_status(o: Option<&Occurrence>) -> Option<Map> {
    let mut m = o?.members.clone()?;
    m.remove("status");
    Some(m)
}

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
    let decoded = decoded_base(&now);
    let raw = (overrides(named.read)?, overrides(named.patched)?);
    let mut changes = Vec::new();
    let mut kept = Vec::new();
    for (&at, &j) in &comps {
        let field = format!("recurrenceOverrides/{}", key(at)?);
        let c = comp(doc, parts[j].0)?;
        let (begin, end) = (doc.comps[c].begin, doc.comps[c].end + 1);
        let p = &parts[j].1;
        let alerts = |m: &Occurrences| {
            m.get(&at)
                .and_then(|o| o.members.as_ref())
                .map(alert_keys)
                .unwrap_or_default()
        };
        // What the body cannot keep: an exclusion with members of its own,
        // or new members for an occurrence the body keeps as a bare
        // cancelled component.
        let (read_o, patched_o) = (raw.0.get(&at), raw.1.get(&at));
        let extra = |o: Option<&Map>| o.is_some_and(|o| excluded(Some(o)) && o.len() > 1);
        let beside = now.get(&at).is_some_and(|o| !o.live) && Some(at) != decoded;
        // Written as a cancelled component only.
        let bare = beside || now.get(&at).is_some_and(|o| o.members.is_none());
        if extra(patched_o) && patched_o != read_o
            || bare && {
                let set = without_status(patched.get(&at));
                set.is_some() && set != without_status(read.get(&at))
            }
        {
            return refuse_fields(
                vec![field],
                "a cancelled occurrence that is not the first live one keeps no members of its own",
            );
        }
        let form = Form {
            alerts: Some((alerts(&read), alerts(&patched))),
            ..form(&p.zone, base_part)
        };
        let (was_o, now_o) = (was.get(&at), now.get(&at));
        if now_o.is_some() && was_o == now_o {
            continue;
        }
        // `Some(None)`: cancelled, members aside.
        let target = now_o.map(|o| match &o.members {
            Some(m) if !beside => Some((m, o.live)),
            _ => None,
        });
        let lines = match (was_o, target) {
            (_, None) if !named.names(&field) => {
                return refuse_fields(
                    vec![field],
                    "the patch does not name the occurrence whose component would go",
                );
            }
            (_, None) => Vec::new(),
            (_, Some(None)) => {
                if was_o.is_some_and(|w| !w.live) {
                    continue;
                }
                let mut b = doc.block(c);
                b.put("STATUS", Some("CANCELLED"))?;
                b.lines
            }
            (
                Some(Occurrence {
                    members: Some(was), ..
                }),
                Some(Some((now, _))),
            ) => {
                let mut b = doc.block(c);
                edit_checked::<T>(&mut b, &form, was, now, &field)?;
                b.lines
            }
            // Excluded before: its members are those of its component; a
            // restored one loses its status. Its other lines and its
            // `SEQUENCE` stay unless the patch sets one.
            (_, Some(Some((now, live)))) => {
                let mut b = doc.block(c);
                let mut was = own(p, base_part)?;
                if live {
                    b.put("STATUS", None)?;
                    T::without_status(&mut was)?;
                }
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

/// `body`, decoded as `got`, holds `new`, an item of some occurrences:
/// the members shared by all as `new` has them, one component per
/// occurrence of `new`, each with the members `new` gives it, cancelled
/// ones too. Only which occurrence is the base may differ: the body
/// decodes with [`decoded_base`]. An occurrence `new` holds as excluded, or
/// cancelled beside that base, is a cancelled component, whose members the
/// decoded item does not keep.
pub(super) fn same<T: Writable>(body: &str, got: &Map, new: &Map) -> Res<bool> {
    let shape = |m: &Map| {
        let rules = m.get("recurrenceRules").and_then(Value::as_array);
        m.get("recurrenceId").is_some()
            && rules.is_none_or(|r| r.is_empty())
            && m.get("recurrenceIdTimeZone") == m.get("timeZone")
    };
    // What every occurrence shares, besides which one is the base.
    let shared = NOT_PATCHED
        .iter()
        .filter(|k| !["recurrenceId", "recurrenceOverrides"].contains(k))
        .all(|k| got.get(*k) == new.get(*k));
    if !shape(got) || !shape(new) || !shared {
        return Ok(false);
    }
    let first = member::<DateTime>(new, "recurrenceId")?
        .ok_or_else(|| Unsupported::new("no recurrence id"))?;
    let want = occurrences::<T>(new, first)?;
    let decoded = decoded_base(&want);
    let doc = Doc::<ICalendar>::parse(body.as_bytes())?;
    let mut cx = Cx {
        cal: &doc.ast,
        zones: HashMap::new(),
    };
    let (parts, base) = parts::<T>(&mut cx).map_err(Unsupported::new)?;
    let base_part = &parts[base].1;
    if parts.len() != want.len() {
        return Ok(false);
    }
    for (_, p) in &parts {
        let rid = p
            .rid
            .as_ref()
            .ok_or_else(|| Unsupported::new("no RECURRENCE-ID"))?;
        let at = local_in(rid, p.zone.as_ref()).map_err(Unsupported::new)?;
        let Some(w) = want.get(&at) else {
            return Ok(false);
        };
        let has = own(p, base_part)?;
        let live = !gone::<T>(new, &has)?;
        let ok = match &w.members {
            Some(m) if w.live || Some(at) == decoded => has == *m && live == w.live,
            _ => !live,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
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
    let occurrence = |m: Option<Map>| -> Res<Occurrence> {
        let live = match &m {
            Some(m) => !gone::<T>(item, m)?,
            None => false,
        };
        Ok(Occurrence { members: m, live })
    };
    out.insert(first, occurrence((!excluded(own)).then_some(base))?);
    for (at, o) in all.iter().filter(|(at, _)| **at != first) {
        let m = match excluded(Some(o)) {
            true => None,
            false => Some(effective(item, Some(o), *at)?),
        };
        out.insert(*at, occurrence(m)?);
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

#[cfg(test)]
mod tests;
