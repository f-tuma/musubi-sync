//! The edit of a body in place: the lines of the changed members, and per
//! override its component or date line. The times stay where they are; a
//! series that moves is written by [`super::reframe`] first.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use calcard::icalendar::{ICalendar, ICalendarEntry};
use musubi_model::write::Unsupported;

use super::value::{changed, flag, is_utc, member, moment};
use super::{
    Cx, DateTime, Form, ICalendarValue, Named, Part, Value, Writable, Zone, alert_keys, cancelled,
    effective, excluded, key, local_in, overrides, own, parts, zone,
};
use crate::ical::Parts;
use crate::patch::{Block, Doc, Map, PLine, Res, naming, params, raw_value, refuse_fields};

/// The edited body, and the `SEQUENCE` of each restored exception by
/// override key.
pub(super) fn edit<T: Writable>(
    doc: &Doc<ICalendar>,
    old: &Map,
    new: &Map,
    named: Named,
) -> Res<(String, Vec<(String, Value)>)> {
    let mut cx = Cx {
        cal: &doc.ast,
        zones: HashMap::new(),
    };
    let (parts, base) = parts::<T>(&mut cx).map_err(Unsupported::new)?;
    let exceptions = exceptions(&parts, base)?;
    let (old_ov, new_ov) = (overrides(old)?, overrides(new)?);
    // An item of exceptions only keys them by their own RECURRENCE-IDs, which
    // no time of the base moves.
    let only = parts[base].1.rid.is_some();
    stays_in_place(
        old,
        new,
        only || (old_ov.is_empty() && exceptions.is_empty()),
    )?;
    // Its components are occurrences: a rule in one would make it a series.
    let rules: Vec<String> = musubi_model::series::RULES
        .iter()
        .filter(|k| only && changed(old, new, k))
        .map(|k| (*k).to_owned())
        .collect();
    if !rules.is_empty() {
        return refuse_fields(rules, "the item holds only some occurrences of a series");
    }
    let master_comp = comp(doc, parts[base].0)?;
    let base = &parts[base].1;
    let mut master = doc.block(master_comp);
    let form = Form {
        alerts: Some(named.alert_keys()),
        ..form(&base.zone, base)
    };
    edit_checked::<T>(&mut master, &form, old, new, "")?;
    let mut e = Edit {
        doc,
        old,
        new,
        named,
        base,
        was: cancelled::<T>(old)?,
        whole: cancelled::<T>(new)?,
        cx,
        master,
        changes: Vec::new(),
        kept: Vec::new(),
        added: Vec::new(),
    };
    let keys: BTreeSet<DateTime> = old_ov
        .keys()
        .chain(new_ov.keys())
        .chain(exceptions.keys())
        .copied()
        .collect();
    for at in keys {
        let o = Occurrence {
            at,
            old: old_ov.get(&at),
            new: new_ov.get(&at),
            field: format!("recurrenceOverrides/{}", key(at)?),
        };
        let write = match exceptions.get(&at) {
            Some(&j) => e.component(&o, comp(doc, parts[j].0)?, &parts[j].1)?,
            None => e.without_component(&o)?,
        };
        e.write(&o, write)?;
    }
    e.render(master_comp, &parts)
}

fn comp(doc: &Doc<ICalendar>, ast: usize) -> Res<usize> {
    doc.comp_of_ast(ast)
        .ok_or_else(|| Unsupported::new("component not aligned"))
}

/// The form of a component in `zone` of an item with the base `base`.
fn form<T>(zone: &Option<Zone>, base: &Part<T>) -> Form {
    let id = |z: &Option<Zone>| z.as_ref().map(|z| z.id.clone());
    Form {
        zone: zone.clone(),
        same_zone: id(zone) == id(&base.zone),
        alerts: None,
    }
}

/// The position in `parts` of each exception by its key in the base's zone.
fn exceptions<T: Writable>(parts: &Parts<T>, base: usize) -> Res<BTreeMap<DateTime, usize>> {
    let mut out = BTreeMap::new();
    for (j, (_, p)) in parts.iter().enumerate().filter(|(j, _)| *j != base) {
        let rid = p
            .rid
            .as_ref()
            .ok_or_else(|| Unsupported::new("exception without RECURRENCE-ID"))?;
        let at = local_in(rid, parts[base].1.zone.as_ref()).map_err(Unsupported::new)?;
        out.insert(at, j);
    }
    Ok(out)
}

/// Refuses new times for an item with exceptions: overrides and EXDATEs are
/// keyed by the old occurrence times.
fn stays_in_place(old: &Map, new: &Map, plain: bool) -> Res<()> {
    let mut fields: Vec<String> = ["start", "due", "timeZone"]
        .into_iter()
        .filter(|k| changed(old, new, k))
        .map(str::to_owned)
        .collect();
    if fields.is_empty() || plain {
        return Ok(());
    }
    fields.push("recurrenceOverrides".into());
    refuse_fields(
        fields,
        "the exceptions of a moved series are not at the times of the edit",
    )
}

/// One occurrence with an override or a component of its own.
struct Occurrence<'a> {
    at: DateTime,
    /// Its override before and after the patch.
    old: Option<&'a Map>,
    new: Option<&'a Map>,
    /// The pointer of its override.
    field: String,
}

/// What is written anew for an occurrence.
#[derive(Clone, Copy, PartialEq)]
enum Write {
    Nothing,
    /// An `EXDATE` value.
    Excluded,
    /// An `RDATE` value.
    Added,
    /// A component of its own.
    Component,
}

/// An edit in place under way.
struct Edit<'a, T> {
    doc: &'a Doc<ICalendar>,
    old: &'a Map,
    new: &'a Map,
    named: Named<'a>,
    base: &'a Part<T>,
    /// The whole item is cancelled before the patch, and after it.
    was: bool,
    whole: bool,
    cx: Cx<'a>,
    master: Block<ICalendarEntry>,
    changes: Vec<(usize, usize, Vec<PLine<ICalendarEntry>>)>,
    /// The `SEQUENCE` of each restored exception by override key.
    kept: Vec<(String, Value)>,
    /// The lines of the new components.
    added: Vec<PLine<ICalendarEntry>>,
}

impl<T: Writable> Edit<'_, T> {
    /// The form of the exception at `at`, whose alerts are its override's,
    /// else the base's.
    fn exception_form(&self, zone: &Option<Zone>, at: DateTime) -> Res<Form> {
        let pointer = format!("recurrenceOverrides/{}/alerts", key(at)?);
        let keys = |m: &Map| match musubi_model::patch::at(m, &pointer) {
            Some(own) => alert_keys(&Map::from_iter([("alerts".to_owned(), own.clone())])),
            None => alert_keys(m),
        };
        Ok(Form {
            alerts: Some((keys(self.named.read), keys(self.named.patched))),
            ..form(zone, self.base)
        })
    }

    /// Removes the values `which` for `at` from the master's date lines;
    /// `false` when there is none.
    fn undate(&mut self, which: Dates, at: DateTime) -> Res<bool> {
        let zone = self.base.zone.as_ref();
        remove_date(&mut self.master, &mut self.cx, which, at, zone, self.new)
    }

    /// The occurrence `o` with the component `c`, read as `p`.
    fn component(&mut self, o: &Occurrence, c: usize, p: &Part<T>) -> Res<Write> {
        let (at, n) = (o.at, o.new);
        let (begin, end) = (self.doc.comps[c].begin, self.doc.comps[c].end + 1);
        // A component may hold lines no member carries: it goes only when
        // the patch says so of its own override, and in a cancelled series
        // only with its override.
        let named = self.named.names(&o.field);
        let goes = n.is_none() || (excluded(n) && !p.item.cancelled() && named && !self.whole);
        if goes && !named {
            return refuse_fields(
                vec![o.field.clone()],
                "the patch does not name the occurrence whose component would go",
            );
        }
        match (n, p.item.cancelled()) {
            // A date line of the same occurrence says what became of it once
            // the component does not.
            (None, _) => {
                self.undate(Dates::Excluded, at)?;
                self.undate(Dates::Added, at)?;
                self.changes.push((begin, end, Vec::new()));
            }
            // The whole series is cancelled, and with it each exception
            // without a status of its own.
            // An item of exceptions only has no rule to exclude the
            // occurrence from: its component stays, cancelled.
            (Some(_), false) if excluded(n) && (!goes || self.base.rid.is_some()) => {
                let mut b = self.doc.block(c);
                b.put("STATUS", Some("CANCELLED"))?;
                self.changes.push((begin, end, b.lines));
            }
            (Some(_), false) if excluded(n) => {
                self.changes.push((begin, end, Vec::new()));
                return Ok(Write::Excluded);
            }
            (Some(_), true) if excluded(n) => {}
            (Some(patch), true) => {
                self.undate(Dates::Excluded, at)?;
                let b = self.restored(o, patch, c, p)?;
                self.changes.push((begin, end, b.lines));
            }
            (Some(_), false) => {
                let was = effective(self.old, o.old, at)?;
                let now = effective(self.new, n, at)?;
                if was != now {
                    let mut b = self.doc.block(c);
                    let form = self.exception_form(&p.zone, at)?;
                    edit_checked::<T>(&mut b, &form, &was, &now, &o.field)?;
                    self.changes.push((begin, end, b.lines));
                }
            }
        }
        Ok(Write::Nothing)
    }

    /// The cancelled component `c` of `o`, live again with the override
    /// `patch`: its other lines stay, and its `SEQUENCE` unless the
    /// override has one.
    fn restored(
        &mut self,
        o: &Occurrence,
        patch: &Map,
        c: usize,
        p: &Part<T>,
    ) -> Res<Block<ICalendarEntry>> {
        let mut b = self.doc.block(c);
        b.put("STATUS", None)?;
        let mut was = own(p, self.base)?;
        T::without_status(&mut was)?;
        let mut now = effective(self.new, Some(patch), o.at)?;
        if !patch.contains_key("sequence") && was.get("sequence") != now.get("sequence") {
            let sequence = was.get("sequence").cloned().unwrap_or(Value::Null);
            now.insert("sequence".into(), sequence.clone());
            self.kept.push((key(o.at)?, sequence));
        }
        // Its override said nothing of its alerts.
        let mut form = self.exception_form(&p.zone, o.at)?;
        form.alerts = form.alerts.map(|(_, now)| (alert_keys(&was), now));
        edit_checked::<T>(&mut b, &form, &was, &now, &o.field)?;
        Ok(b)
    }

    /// The occurrence `o` without a component: its old date line goes.
    fn without_component(&mut self, o: &Occurrence) -> Res<Write> {
        let (at, n) = (o.at, o.new);
        if o.old == n {
            // The series has another length, and with it an added date that
            // is written with its own (`VALUE=PERIOD`).
            let longer = added_date(n) && changed(self.old, self.new, "duration");
            return Ok(match longer && self.undate(Dates::AddedPeriods, at)? {
                true => Write::Added,
                false => Write::Nothing,
            });
        }
        // The whole series is cancelled, and with it an added date.
        if excluded(n) && !self.named.names(&o.field) {
            return Ok(Write::Nothing);
        }
        let mut write = match n {
            None => Write::Nothing,
            _ if excluded(n) => Write::Excluded,
            _ if added_date(n) => Write::Added,
            _ => Write::Component,
        };
        let Some(old) = o.old else {
            return Ok(write);
        };
        let which = match excluded(o.old) {
            true => Dates::Excluded,
            false => Dates::Added,
        };
        // An added date with changes of its own is a period; its line stays
        // next to the component that says more.
        let stays = write == Write::Component && which == Dates::Added && !old.is_empty();
        let mut dated = stays || self.undate(which, at)?;
        // An added date of a cancelled series: only the status excluded it,
        // and its own line is there for it.
        if !dated && self.was && which == Dates::Excluded {
            dated = n.is_some() || self.undate(Dates::Added, at)?;
            if write == Write::Added {
                write = Write::Nothing;
            }
        }
        match dated {
            true => Ok(write),
            false => refuse_fields(vec![o.field.clone()], "no date line for the override"),
        }
    }

    /// Writes the date line or the component `write` of `o`.
    fn write(&mut self, o: &Occurrence, write: Write) -> Res<()> {
        // An item of exceptions only (an invitation to some occurrences)
        // holds every occurrence it has as a component: no rule makes
        // another one to add, exclude or copy.
        if write != Write::Nothing && self.base.rid.is_some() {
            return refuse_fields(
                vec![o.field.clone()],
                "the item holds only some occurrences; this one is not among them",
            );
        }
        match write {
            Write::Nothing => Ok(()),
            Write::Excluded => self.date(o, "EXDATE"),
            Write::Added => self.date(o, "RDATE"),
            Write::Component => self.new_component(o),
        }
    }

    /// A date line `name` for `o`, in the form of the time the series
    /// repeats from.
    fn date(&mut self, o: &Occurrence, name: &str) -> Res<()> {
        let master = &mut self.master;
        let Some(ds) = master.first("DTSTART").or_else(|| master.first("DUE")) else {
            return refuse_fields(
                vec![o.field.clone()],
                "the master has no time to repeat from",
            );
        };
        let line = master.text(ds);
        let value = moment(o.at, flag(self.new, "showWithoutTime"), is_utc(line));
        let line = format!("{name}{}:{value}", params(line));
        match master.all(name).last() {
            Some(&i) => master.insert_after(i, line),
            None => master.insert(line),
        }
        Ok(())
    }

    /// A component for `o`: a copy of the master as written, whose alarms
    /// are the item's new ones, in order.
    fn new_component(&mut self, o: &Occurrence) -> Res<()> {
        let mut b = exception_from(&self.master, o.at, self.new)?;
        let mut copied = effective(self.new, None, o.at)?;
        match self.new.get("start") {
            Some(start) => copied.insert("start".into(), start.clone()),
            None => copied.remove("start"),
        };
        let now = effective(self.new, o.new, o.at)?;
        let numbered = |m: &Map| -> Vec<String> {
            let alerts = m.get("alerts").and_then(Value::as_object);
            let n = alerts.map_or(0, Map::len);
            (1..=n).map(|k| format!("{k}")).collect()
        };
        let form = Form {
            alerts: Some((numbered(&copied), numbered(&now))),
            ..form(&self.base.zone, self.base)
        };
        edit_checked::<T>(&mut b, &form, &copied, &now, &o.field)?;
        self.added.extend(b.lines);
        Ok(())
    }

    /// The body with every change, its new components after the last
    /// of `parts`, and the kept `SEQUENCE`s.
    fn render(self, master: usize, parts: &Parts<T>) -> Res<(String, Vec<(String, Value)>)> {
        let mut changes = self.changes;
        let m = &self.doc.comps[master];
        changes.push((m.begin, m.end + 1, self.master.lines));
        if !self.added.is_empty() {
            let mut last = 0;
            for (ast, _) in parts {
                last = last.max(self.doc.comps[comp(self.doc, *ast)?].end);
            }
            changes.push((last + 1, last + 1, self.added));
        }
        if let Some((begin, end, lines)) =
            zone::regenerated(self.doc, master, T::TEMPLATE.1, self.old, self.new)?
        {
            let lines = lines.into_iter().map(|text| PLine {
                text,
                orig: None,
                own: true,
                entry: None,
            });
            changes.push((begin, end + 1, lines.collect()));
        }
        Ok((self.doc.render(changes)?, self.kept))
    }
}

/// `edit` after checking that only writable members differ; a refusal
/// names its members under `prefix` (an override's pointer).
fn edit_checked<T: Writable>(
    b: &mut Block<ICalendarEntry>,
    f: &Form,
    old: &Map,
    new: &Map,
    prefix: &str,
) -> Res<()> {
    let under = |k: &str| {
        if prefix.is_empty() {
            k.to_owned()
        } else {
            format!("{prefix}/{k}")
        }
    };
    let differ: BTreeSet<&String> = old
        .keys()
        .chain(new.keys())
        .filter(|k| old.get(*k) != new.get(*k) && *k != "recurrenceOverrides")
        .collect();
    let unwritable: Vec<String> = differ
        .iter()
        .filter(|k| !T::FIELDS.contains(&k.as_str()))
        .map(|k| under(k))
        .collect();
    if !unwritable.is_empty() {
        return refuse_fields(unwritable, "not written to iCalendar");
    }
    T::edit(b, f, old, new).map_err(|mut e| {
        e.fields = e.fields.iter().map(|k| under(k)).collect();
        naming(e, || differ.iter().map(|k| under(k)).collect())
    })
}

/// The override of an added date without changes.
fn added_date(o: Option<&Map>) -> bool {
    o.is_some_and(Map::is_empty)
}

/// A new exception at `at`: the base's lines without its rules, with a
/// `RECURRENCE-ID` in the form of its `DTSTART`.
fn exception_from(
    master: &Block<ICalendarEntry>,
    at: DateTime,
    new: &Map,
) -> Res<Block<ICalendarEntry>> {
    let mut b = master.fresh();
    for name in ["RRULE", "RDATE", "EXDATE", "EXRULE", "RECURRENCE-ID"] {
        for i in b.all(name) {
            b.remove(i);
        }
    }
    let anchor = b
        .first("DTSTART")
        .or_else(|| b.first("DUE"))
        .ok_or_else(|| Unsupported::new("no DTSTART or DUE to place the exception"))?;
    let line = b.text(anchor);
    let rid = format!(
        "RECURRENCE-ID{}:{}",
        params(line),
        moment(at, flag(new, "showWithoutTime"), is_utc(line))
    );
    let uid = b.first("UID").unwrap_or(0);
    b.insert_after(uid, rid);
    Ok(b.fresh())
}

/// Which values of the date lines [`remove_date`] removes.
#[derive(Clone, Copy, PartialEq)]
enum Dates {
    Excluded,
    Added,
    /// Added with a length of their own (`VALUE=PERIOD`).
    AddedPeriods,
}

/// Removes the values `which` for `at`; `false` when there is none.
fn remove_date(
    b: &mut Block<ICalendarEntry>,
    cx: &mut Cx<'_>,
    which: Dates,
    at: DateTime,
    zone: Option<&Zone>,
    item: &Map,
) -> Res<bool> {
    let prop = match which {
        Dates::Excluded => "EXDATE",
        Dates::Added | Dates::AddedPeriods => "RDATE",
    };
    let mut removed = false;
    let start: Option<DateTime> = member(item, "start")?;
    let start = start.or(member(item, "due")?).unwrap_or_default();
    for i in b.all(prop) {
        let Some(e) = b.lines[i].entry.clone() else {
            continue;
        };
        let raw: Vec<&str> = raw_value(b.text(i)).split(',').collect();
        if raw.len() != e.values.len() {
            return refuse_fields(
                vec![format!("recurrenceOverrides/{}", key(at)?)],
                "the dates do not match calcard",
            );
        }
        let mut names = Vec::new();
        for v in &e.values {
            let d = match v {
                ICalendarValue::PartialDateTime(d) if which != Dates::AddedPeriods => d.as_ref(),
                ICalendarValue::Period(
                    calcard::icalendar::ICalendarPeriod::Range { start, .. }
                    | calcard::icalendar::ICalendarPeriod::Duration { start, .. },
                ) => start,
                _ => {
                    names.push(false);
                    continue;
                }
            };
            let m = cx.read_moment(&e, d).map_err(Unsupported::new)?;
            let key = if m.date {
                m.local.date().to_datetime(start.time())
            } else {
                local_in(&m, zone).map_err(Unsupported::new)?
            };
            names.push(key == at);
        }
        if !names.contains(&true) {
            continue;
        }
        removed = true;
        let stays = |k: &usize| !names[*k];
        let rest: Vec<&str> = (0..raw.len()).filter(stays).map(|k| raw[k]).collect();
        if rest.is_empty() {
            b.remove(i);
            continue;
        }
        let rest = rest.join(",");
        b.set_value(i, &rest)?;
        // The line may lose another of its values.
        if let Some(e) = &mut b.lines[i].entry {
            let mut names = names.iter();
            e.values.retain(|_| names.next() == Some(&false));
        }
    }
    Ok(removed)
}
