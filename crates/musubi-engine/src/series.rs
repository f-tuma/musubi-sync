//! An edit that moves a series as a whole: its exceptions follow it.
//!
//! Each exception keeps its own content, time and length; only the
//! occurrence it belongs to (its key in `recurrenceOverrides`) moves with
//! the series. Of a Monday standup at 9:00 with one occurrence moved to
//! 14:00, one cancelled and one renamed, a move to 10:00 leaves the first at
//! 14:00, the second cancelled and the renamed one at 10:00. The end of its
//! rule follows too ([`until`]).

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use musubi_model::event::PatchObject;
use musubi_model::patch::{self, Map};
use musubi_model::series::anchor;
use musubi_model::store::CanonicalJson;
use musubi_model::{EntityKind, MutationError};
use serde_json::Value;

use crate::{ingest, merge};

mod places;
mod until;

use places::{Place, Places};

pub(crate) use musubi_model::series::{Occurrences, RULES, occurrences};
pub(crate) use until::bounded;

/// The member the exceptions of a series are in.
pub(crate) const OVERRIDES: &str = "recurrenceOverrides";

/// The members that say when the occurrences of a series are.
pub(crate) const TIMES: &[&str] = &[
    "start",
    "due",
    "timeZone",
    "showWithoutTime",
    "recurrenceRules",
    "excludedRecurrenceRules",
];

/// `patch` on the series `doc` with what it makes of the end of its rules and
/// of the exceptions the client did not mention: the patch that is accepted,
/// stored and shown. Unchanged unless it changes a member of [`TIMES`] of a
/// [`Occurrences::Series`].
///
/// The end of a rule the patch leaves as it is follows the dates: its
/// `UNTIL` stays or moves as they do ([`until::moved`]).
///
/// An exception stays with its occurrence, as [`musubi_model::series::SeriesMove::pairs`] tells
/// them. Of the exceptions, a patch that replaces `recurrenceOverrides` whole has said
/// what becomes of them. An override the patch names whole is the client's,
/// under the key of the edited series. The others go where the patch ends the
/// series before them. Of those that are no occurrence of the edited series
/// for another reason a cancelled one goes and a changed one is refused with
/// its pointer, as is one whose own time the edited series cannot hold (a
/// time of day in an all-day series).
pub(crate) fn follow(
    kind: EntityKind,
    doc: &CanonicalJson,
    patch: &PatchObject,
) -> Result<PatchObject, MutationError> {
    if !patch.keys().any(|k| TIMES.contains(&k.as_str()))
        || !matches!(kind, EntityKind::Event | EntityKind::Task)
    {
        return Ok(patch.clone());
    }
    let old = object(doc)?;
    // Only the occurrences of a series follow its start and its rules.
    if occurrences(&old) != Occurrences::Series {
        return Ok(patch.clone());
    }
    let mut new = object(&merge::apply_patch(kind, Some(doc), patch)?)?;
    if TIMES.iter().all(|k| old.get(*k) == new.get(*k)) {
        return Ok(patch.clone());
    }
    let another_rule = RULES.iter().any(|k| old.get(*k) != new.get(*k));
    let ends = until::moved(&old, &new)?;
    new.extend(ends.clone());
    let mut patch = patch.clone();
    patch.extend(ends);
    let was = overrides(&old)?;
    if patch.contains_key(OVERRIDES) || was.is_empty() {
        return Ok(patch);
    }
    let edited = overrides(&new)?;
    let named: BTreeSet<DateTime> = patch
        .keys()
        .filter_map(|k| k.strip_prefix(OVERRIDES)?.strip_prefix('/')?.parse().ok())
        .collect();
    let mut now: BTreeMap<DateTime, Value> = edited
        .iter()
        .filter(|(k, _)| named.contains(k))
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    let left: BTreeMap<DateTime, &Value> = edited
        .iter()
        .filter(|(k, _)| !named.contains(k))
        .map(|(k, v)| (*k, v))
        .collect();
    let places = Places::between(&old, &new, another_rule, left.keys().copied())?;
    for (k, v) in left {
        let refused = || unsupported(vec![pointer(k)]);
        let excluded = v.get("excluded") == Some(&Value::Bool(true));
        let content = !excluded && v.as_object().is_none_or(|o| !o.is_empty());
        let at = match places.of(k, excluded) {
            Place::At(at) => at,
            Place::Ended => continue,
            Place::Nowhere if content => return Err(refused()),
            Place::Nowhere => continue,
        };
        let v = match v {
            Value::Object(o) if content => Value::Object(content_of(k, at, o, &old, &new)?),
            v => v.clone(),
        };
        if now.insert(at, v).is_some() {
            return Err(refused());
        }
    }
    let mut out: PatchObject = patch
        .iter()
        .filter(|(k, _)| !k.starts_with(OVERRIDES))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for k in was.keys().chain(now.keys()).collect::<BTreeSet<_>>() {
        if was.get(k) != now.get(k) {
            out.insert(pointer(*k), now.get(k).cloned().unwrap_or(Value::Null));
        }
    }
    Ok(out)
}

/// The override `o` of the occurrence `k`, which is now `at`: a time of its
/// own stays the moment it was, a time that is the series' follows it.
fn content_of(
    k: DateTime,
    at: DateTime,
    o: &Map,
    old: &Map,
    new: &Map,
) -> Result<Map, MutationError> {
    let refused = |member: &str| unsupported(vec![format!("{}/{member}", pointer(k))]);
    let mut out = o.clone();
    let (old_due, new_due) = (time(old, "due"), time(new, "due"));
    let own_start = o.get("start").is_some_and(|v| !v.is_null());
    // The due of the occurrence, and the one it has from the series alone.
    let due = match o.contains_key("due") {
        true => time(o, "due"),
        false => old_due,
    };
    let from_series = old_due.zip(anchor(old)).and_then(|(d, a)| along(k, a, d));
    let own_due = own_start || due != from_series;
    if old.get("showWithoutTime") != new.get("showWithoutTime") {
        let own = [
            ("start", own_start),
            ("due", own_due && due.is_some()),
            ("duration", o.contains_key("duration")),
        ];
        if let Some((member, _)) = own.iter().find(|m| m.1) {
            return Err(refused(member));
        }
    }
    let convert = |t: DateTime, member: &str| -> Result<DateTime, MutationError> {
        match o.contains_key("timeZone") {
            true => Ok(t),
            false => in_zone_of(t, old, new).ok_or_else(|| refused(member)),
        }
    };
    if let (true, Some(start)) = (own_start, time(o, "start")) {
        let start = convert(start, "start")?;
        match start == at {
            true => out.remove("start"),
            false => out.insert("start".into(), text(start)),
        };
    }
    if old_due.is_some() || new_due.is_some() || o.contains_key("due") {
        let due = match (own_due, due) {
            (true, Some(d)) => Some(convert(d, "due")?),
            (true, None) => None,
            (false, _) => new_due.zip(anchor(new)).and_then(|(d, a)| along(at, a, d)),
        };
        let start = new.contains_key("start").then_some(at);
        let start = time(&out, "start").or(start);
        if own_due && due.zip(start).is_some_and(|(d, s)| d < s) {
            return Err(refused("due"));
        }
        match due {
            d if d == new_due => out.remove("due"),
            Some(d) => out.insert("due".into(), text(d)),
            None => out.insert("due".into(), Value::Null),
        };
    }
    Ok(out)
}

/// `at` as far on as `to` is from `from`.
fn along(at: DateTime, from: DateTime, to: DateTime) -> Option<DateTime> {
    at.checked_add(from.until(to).ok()?).ok()
}

/// The moment `t` of the item `old` on the clock of the item `new`; the wall
/// time itself where either floats. `None` for a zone that is not known.
fn in_zone_of(t: DateTime, old: &Map, new: &Map) -> Option<DateTime> {
    if old.get("timeZone") == new.get("timeZone") {
        return Some(t);
    }
    match (zone(old)?, zone(new)?) {
        (Some(a), Some(b)) => Some(t.to_zoned(a).ok()?.with_time_zone(b).datetime()),
        _ => Some(t),
    }
}

/// The zone of `item`: `Some(None)` floating, `None` not known.
fn zone(item: &Map) -> Option<Option<TimeZone>> {
    let zones = item
        .get("timeZones")
        .and_then(|z| serde_json::from_value(z.clone()).ok())
        .unwrap_or_default();
    ingest::zone(item.get("timeZone").and_then(Value::as_str), &zones).ok()
}

pub(crate) fn object(doc: &CanonicalJson) -> Result<Map, MutationError> {
    serde_json::from_str(doc.get()).map_err(|e| MutationError::InvalidDocument {
        reason: e.to_string(),
    })
}

fn overrides(item: &Map) -> Result<BTreeMap<DateTime, Value>, MutationError> {
    let Some(Value::Object(m)) = item.get(OVERRIDES) else {
        return Ok(BTreeMap::new());
    };
    m.iter()
        .map(|(k, v)| {
            let at = k.parse().map_err(|_| MutationError::InvalidDocument {
                reason: format!("{OVERRIDES}: bad occurrence time {k}"),
            })?;
            Ok((at, v.clone()))
        })
        .collect()
}

fn time(item: &Map, k: &str) -> Option<DateTime> {
    item.get(k)?.as_str()?.parse().ok()
}

fn text(at: DateTime) -> Value {
    Value::String(at.to_string())
}

fn pointer(at: DateTime) -> String {
    format!("{OVERRIDES}/{at}")
}

fn unsupported(fields: Vec<String>) -> MutationError {
    MutationError::UnsupportedField { fields }
}

/// What a move of the series in `edits` (a patch between two states of one
/// item) changes of [`TIMES`].
pub(crate) fn times_of(edits: &PatchObject) -> PatchObject {
    let times = edits.iter().filter(|(k, _)| TIMES.contains(&k.as_str()));
    times.map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// `times`, which made the series `made` of `base`, without a rule whose end
/// only followed the move: that is no change of the rule.
pub(crate) fn asked(
    kind: EntityKind,
    base: &CanonicalJson,
    made: &Map,
    times: &PatchObject,
) -> PatchObject {
    let mut asked = without_rules(times);
    let followed = moved(kind, base, &asked).and_then(|d| object(&d));
    for k in RULES {
        let only_followed = followed.as_ref().is_ok_and(|f| f.get(k) == made.get(k));
        if let Some(v) = times.get(k).filter(|_| !only_followed) {
            asked.insert(k.to_owned(), v.clone());
        }
    }
    asked
}

/// The rules in `times`, an edit that made `ours`, as they are once the
/// series also moves by `theirs`.
pub(crate) fn along_with(
    kind: EntityKind,
    ours: &CanonicalJson,
    times: &PatchObject,
    theirs: &PatchObject,
) -> Result<PatchObject, MutationError> {
    let mut out = times.clone();
    if RULES.iter().any(|k| times.contains_key(*k)) {
        let there = object(&moved(kind, ours, &without_rules(theirs))?)?;
        for k in RULES.iter().filter(|k| times.contains_key(**k)) {
            let rules = there.get(*k).cloned().unwrap_or(Value::Null);
            out.insert((*k).to_owned(), rules);
        }
    }
    Ok(out)
}

fn without_rules(times: &PatchObject) -> PatchObject {
    let times = times.iter().filter(|(k, _)| !RULES.contains(&k.as_str()));
    times.map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// `doc` is a series with exceptions, which follow it when it moves.
pub(crate) fn excepted(doc: &Map) -> bool {
    occurrences(doc) == Occurrences::Series
        && matches!(doc.get(OVERRIDES), Some(Value::Object(m)) if !m.is_empty())
}

/// `doc` has an exception that is more than a cancelled or an extra date.
pub(crate) fn changed(doc: &Map) -> bool {
    let Some(Value::Object(m)) = doc.get(OVERRIDES) else {
        return false;
    };
    m.values().any(|v| {
        v.get("excluded") != Some(&Value::Bool(true)) && v.as_object().is_none_or(|o| !o.is_empty())
    })
}

/// `doc` with the edit `times` (members of [`TIMES`]), its exceptions along.
pub(crate) fn moved(
    kind: EntityKind,
    doc: &CanonicalJson,
    times: &PatchObject,
) -> Result<CanonicalJson, MutationError> {
    merge::apply_patch(kind, Some(doc), &follow(kind, doc, times)?)
}

/// The edits of [`OVERRIDES`] between two states of one item.
pub(crate) fn override_edits(from: &Map, to: &Map) -> PatchObject {
    let only = |m: &Map| -> Map {
        let o = m.get(OVERRIDES).cloned();
        Map::from_iter([(OVERRIDES.to_owned(), o.unwrap_or_else(|| Map::new().into()))])
    };
    patch::diff(&only(from), &only(to))
}

#[cfg(test)]
mod laws;
#[cfg(test)]
mod tests;
