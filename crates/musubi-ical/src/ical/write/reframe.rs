//! The times of an item and of its exceptions written for a move that an
//! edit of single members does not reach: another zone or date form, a
//! task's first time, a series that moves with its exceptions, a rule that
//! gives them other occurrences.
//!
//! An exception keeps its component with every line no member carries. Its
//! `RECURRENCE-ID`, and each `EXDATE` and `RDATE` value, names the
//! occurrence it is after the edit ([`SeriesMove`]), and its own times are
//! written only where the patched item has other ones.

use std::collections::{BTreeMap, BTreeSet};

use calcard::icalendar::{ICalendar, ICalendarEntry, ICalendarPeriod, ICalendarValue};
use musubi_model::series::{SeriesMove, anchor};
use musubi_model::write::Unsupported;

use super::value::{changed, flag, ical_duration, member, moment};
use super::{
    Cx, DateTime, Form, HashMap, Map, Named, Writable, Zone, cancelled, create, effective,
    excluded, key, occurrences, overrides, own, zone,
};
use crate::ical::{Duration, Moment, local_in, parts, shift};
use crate::patch::{
    Block, Doc, PLine, Res, head, head_parts, raw_value, refuse, refuse_fields, str_of,
};

/// The members that hold the times of one component.
const TIMES: &[&str] = &["start", "due", "duration", "estimatedDuration"];

/// How a time of the item is written: parameters, `Z`, date only.
struct Frame {
    params: String,
    utc: bool,
    date: bool,
}

impl Frame {
    /// The form of the times of `item`, and the zone whose VTIMEZONE it
    /// needs.
    fn of(item: &Map) -> Res<(Self, Option<&str>)> {
        let date = flag(item, "showWithoutTime");
        let (params, utc, tzid) =
            create::zone_form(str_of(item.get("timeZone")), date, "timeZone")?;
        Ok((Self { params, utc, date }, tzid))
    }

    fn line(&self, prop: &str, at: DateTime) -> String {
        format!("{prop}{}:{}", self.params, moment(at, self.date, self.utc))
    }
}

/// The occurrences of the exceptions of a series, before and after its move.
struct Moved<'a> {
    /// Zone of the series before the move, which keys its occurrences.
    zone: Option<Zone>,
    /// The time the series repeated from.
    from: DateTime,
    new: &'a Map,
    /// The form of every date line; `None` keeps each line's own.
    frame: Option<Frame>,
    /// Where each occurrence goes; `None`: its exception goes.
    to: BTreeMap<DateTime, Option<DateTime>>,
}

/// The body of `doc` with the times of `new`: the master's, and those of
/// its exceptions, which move along. What else the patch changes is a
/// further edit of this body.
///
/// With `anew` (another zone or date form, a first time), or where an edit
/// in place of the master's times does not write them, all time lines are
/// written in the zone and form of `new`, with the VTIMEZONE of that zone;
/// a VTIMEZONE nothing refers to any more goes. An exception that has no
/// place in `new` goes when the patch names it, and refuses the edit when
/// not.
pub(super) fn reframed<T: Writable>(
    doc: &Doc<ICalendar>,
    old: &Map,
    new: &Map,
    named: Named,
    anew: bool,
) -> Res<String> {
    let mut cx = Cx {
        cal: &doc.ast,
        zones: HashMap::new(),
    };
    let (parts, base) = parts::<T>(&mut cx).map_err(Unsupported::new)?;
    if parts[base].1.rid.is_some() {
        return refuse("the item has no master component");
    }
    let comp = |ast: usize| {
        doc.comp_of_ast(ast)
            .ok_or_else(|| Unsupported::new("component not aligned"))
    };
    let base_zone = parts[base].1.zone.clone();
    let master_comp = comp(parts[base].0)?;
    let mut master = doc.block(master_comp);
    let form = |zone: &Option<Zone>| Form {
        zone: zone.clone(),
        same_zone: zone.as_ref().map(|z| &z.id) == base_zone.as_ref().map(|z| &z.id),
        alerts: None,
    };
    let in_place = (!anew)
        .then(|| timed::<T>(&master, &form(&base_zone), old, new))
        .and_then(Result::ok);
    let (frame, tzid) = Frame::of(new)?;
    let anew = in_place.is_none();
    if let Some(b) = in_place {
        master = b;
    }
    let mut at = Vec::new();
    for (_, p) in parts.iter().filter(|(_, p)| p.rid.is_some()) {
        let rid = p.rid.as_ref().map(|r| local_in(r, base_zone.as_ref()));
        at.push(
            rid.transpose()
                .map_err(Unsupported::new)?
                .unwrap_or_default(),
        );
    }
    let mut moved = Moved {
        from: anchor(old).unwrap_or_default(),
        zone: base_zone.clone(),
        new,
        frame: anew.then_some(frame),
        to: BTreeMap::new(),
    };
    let mut keys: BTreeSet<DateTime> = at.iter().copied().collect();
    let dates: Vec<usize> = ["EXDATE", "RDATE"]
        .iter()
        .flat_map(|p| master.all(p))
        .collect();
    for &i in &dates {
        keys.extend(moved.read(&mut cx, &master, i)?.into_iter().map(|d| d.at));
    }
    moved.to = targets(&keys, old, new, named)?;
    for i in dates {
        moved.rewrite(&mut cx, &mut master, i)?;
    }
    if anew {
        let (frame, _) = Frame::of(new)?;
        rewrite_times::<T>(&mut master, &frame, new, false)?;
    }

    let old_ov = overrides(old)?;
    let new_ov = overrides(new)?;
    let there = overrides(named.patched)?;
    let whole = cancelled::<T>(new)?;
    let mut blocks = vec![(master_comp, master)];
    let mut changes = Vec::new();
    let exceptions = parts.iter().filter(|(_, p)| p.rid.is_some());
    for ((ast, p), k) in exceptions.zip(at) {
        let c = comp(*ast)?;
        let Some(Some(to)) = moved.to.get(&k).copied() else {
            changes.push((doc.comps[c].begin, doc.comps[c].end + 1, Vec::new()));
            continue;
        };
        let mut b = doc.block(c);
        if let Some(i) = b.first("RECURRENCE-ID") {
            moved.rewrite(&mut cx, &mut b, i)?;
        }
        // A cancelled occurrence has the times of the series, one that is
        // cancelled only with its series those of its own, also where the
        // patch says it is excluded.
        let own_now = [new_ov.get(&to), there.get(&to)];
        let own_was = old_ov.get(&k).filter(|_| whole);
        let n = own_now.into_iter().chain([own_was]).flatten();
        let n = n.into_iter().find(|o| !excluded(Some(o)));
        let now = effective(new, n, to)?;
        let was = match p.item.cancelled() {
            true => own(p, &parts[base].1)?,
            false => effective(old, old_ov.get(&k), k)?,
        };
        if anew || TIMES.iter().any(|m| changed(&was, &now, m)) {
            b = match timed::<T>(&b, &form(&p.zone), &was, &now) {
                Ok(b) if !anew => b,
                _ => {
                    rewrite_times::<T>(&mut b, &Frame::of(&now)?.0, &now, true)?;
                    b
                }
            };
        }
        blocks.push((c, b));
    }

    let mut fresh = Vec::new();
    if anew {
        let edited: BTreeSet<usize> = parts.iter().filter_map(|p| comp(p.0).ok()).collect();
        let zones = unused_zones(doc, &edited, &blocks);
        if let Some(z) = tzid.filter(|z| !zones.kept.contains(z.strip_prefix('/').unwrap_or(z))) {
            fresh = zone::zone_lines(z, new, T::TEMPLATE.1, None)?.unwrap_or_default();
        }
        changes.extend(zones.drops);
    } else {
        let edited: Vec<_> = (blocks.iter())
            .map(|(c, b)| (doc.comps[*c].begin, doc.comps[*c].end + 1, b.lines.clone()))
            .collect();
        let written = zone::written(doc, &edited);
        if let Some((begin, end, lines)) =
            zone::regenerated(doc, master_comp, T::TEMPLATE.1, old, new, &written)?
        {
            changes.push((begin, end + 1, new_lines(lines)));
        }
    }
    for (c, b) in blocks {
        let mut lines = b.lines;
        if c == master_comp {
            lines.splice(0..0, new_lines(std::mem::take(&mut fresh)));
        }
        changes.push((doc.comps[c].begin, doc.comps[c].end + 1, lines));
    }
    doc.render(changes)
}

/// The VTIMEZONE components of a document whose items get other times.
struct Zones {
    /// The ids of those a line still refers to.
    kept: BTreeSet<String>,
    /// The others, dropped.
    drops: Vec<(usize, usize, Vec<PLine<ICalendarEntry>>)>,
}

/// Which VTIMEZONE of `doc` a line refers to once `blocks` are all that is
/// left of the components `edited`; the second of the same id goes too.
fn unused_zones(
    doc: &Doc<ICalendar>,
    edited: &BTreeSet<usize>,
    blocks: &[(usize, Block<ICalendarEntry>)],
) -> Zones {
    let others = doc.comps.iter().enumerate();
    let others = others
        .filter(|(i, c)| !edited.contains(i) && c.name.starts_with('V'))
        .filter(|(_, c)| !["VTIMEZONE", "VCALENDAR", "VALARM"].contains(&c.name.as_str()))
        .flat_map(|(_, c)| &doc.lines[c.begin..=c.end])
        .map(|l| l.text.as_str());
    let ours = blocks.iter().flat_map(|(_, b)| &b.lines);
    let used: BTreeSet<String> = others
        .chain(ours.map(|l| l.text.as_str()))
        .filter_map(tzid_of)
        .collect();
    let (mut kept, mut drops) = (BTreeSet::new(), Vec::new());
    for c in doc.comps.iter().filter(|c| c.name == "VTIMEZONE") {
        let id = doc.lines[c.begin..=c.end]
            .iter()
            .find(|l| head(&l.text).eq_ignore_ascii_case("TZID"))
            .map(|l| raw_value(&l.text).to_owned());
        if !id.is_some_and(|id| used.contains(&id) && kept.insert(id)) {
            drops.push((c.begin, c.end + 1, Vec::new()));
        }
    }
    Zones { kept, drops }
}

/// Where each occurrence of `keys` with an exception goes: the key of the
/// patched item it is by the rules of both ([`occurrences::partners`]) and
/// its content ([`SeriesMove::of_exceptions`]). Without a place in
/// the patched item it goes when the patch names it; else the edit would
/// lose it, or leave it at a time the series no longer has, and is refused.
fn targets(
    keys: &BTreeSet<DateTime>,
    old: &Map,
    new: &Map,
    named: Named,
) -> Res<BTreeMap<DateTime, Option<DateTime>>> {
    let there = overrides(named.patched)?;
    let places: BTreeSet<DateTime> = there.keys().copied().collect();
    let was = overrides(old)?;
    let but_when = |o: Option<&Map>| {
        let mut o = o.cloned().unwrap_or_default();
        o.retain(|m, _| !["start", "due"].contains(&m.as_str()));
        o
    };
    let content = |k| but_when(was.get(&k));
    let content_now = |at| but_when(there.get(&at));
    let by = SeriesMove::between(old, new);
    let daily = !several_a_day(new);
    let left = |k| daily && by.is_some_and(|by| by.same_day(k) != Some(k));
    let partners = occurrences::partners(keys, old, new);
    let partner = |k| partners.get(&k).copied().flatten();
    let mut to = match by {
        Some(by) => by.of_exceptions(keys, &places, partner, |k, at| {
            content(k) == content_now(at)
        }),
        None => keys.intersection(&places).map(|k| (*k, *k)).collect(),
    };
    // An exception the patch also changes is known by its order among those
    // left with content of their own. One the rules place goes where they
    // say: without an exception there it is not one the patch has elsewhere.
    let own = |o: Option<&Map>| !excluded(o) && o.is_some_and(|o| !o.is_empty());
    let left_over = keys.iter().copied();
    let left_over =
        left_over.filter(|k| !to.contains_key(k) && partner(*k).is_none() && own(was.get(k)));
    let left_over: Vec<DateTime> = left_over.collect();
    let taken: BTreeSet<DateTime> = to.values().copied().collect();
    let free = places.difference(&taken).copied();
    let free: Vec<DateTime> = free.filter(|at| own(there.get(at))).collect();
    if left_over.len() == free.len() {
        to.extend(left_over.into_iter().zip(free));
    }
    let mut out = BTreeMap::new();
    for &k in keys {
        let to = to.get(&k).copied();
        if (to.is_none() || to == Some(k) && left(k))
            && !named.names(&format!("recurrenceOverrides/{}", key(k)?))
        {
            let mut fields: Vec<String> = ["start", "due", "timeZone", "showWithoutTime"]
                .into_iter()
                .filter(|m| changed(old, new, m))
                .map(str::to_owned)
                .collect();
            fields.push("recurrenceOverrides".into());
            return refuse_fields(
                fields,
                "the patch does not say what becomes of an exception",
            );
        }
        out.insert(k, to);
    }
    Ok(out)
}

/// The rules of `item` can give a day occurrences at several times.
fn several_a_day(item: &Map) -> bool {
    let rules = item.get("recurrenceRules").and_then(|r| r.as_array());
    let mut rules = rules.into_iter().flatten().filter_map(|r| r.as_str());
    let parts = [
        "HOURLY", "MINUTELY", "SECONDLY", "BYHOUR", "BYMINUTE", "BYSECOND",
    ];
    rules.any(|r| parts.iter().any(|p| r.contains(p)))
}

/// `b` with its times edited in place from those of `old` to those of `new`.
fn timed<T: Writable>(
    b: &Block<ICalendarEntry>,
    f: &Form,
    old: &Map,
    new: &Map,
) -> Res<Block<ICalendarEntry>> {
    let mut to = old.clone();
    for k in TIMES {
        match new.get(*k) {
            Some(v) => to.insert((*k).to_owned(), v.clone()),
            None => to.remove(*k),
        };
    }
    let mut b = b.clone();
    T::edit(&mut b, f, old, &to)?;
    Ok(b)
}

/// Replaces the lines of the component's times by those of `item`; its
/// length too when `length` (the master's is a further edit).
fn rewrite_times<T: Writable>(
    b: &mut Block<ICalendarEntry>,
    frame: &Frame,
    item: &Map,
    length: bool,
) -> Res<()> {
    let times = T::TEMPLATE.1;
    let ends = T::TIMED.iter().filter(|p| !["EXDATE", "RDATE"].contains(p));
    let mut had_length = false;
    for name in times.iter().map(|t| t.1).chain(ends.copied()) {
        for i in b.all(name) {
            had_length |= ["DTEND", "DURATION"].contains(&name);
            b.remove(i);
        }
    }
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(item, k)? {
            b.insert(frame.line(prop, at));
        }
    }
    if let (true, Some(d)) = (length && had_length, member::<Duration>(item, "duration")?) {
        b.insert(format!("DURATION:{}", ical_duration(d.0)?));
    }
    Ok(())
}

/// One value of a date line.
struct Date {
    /// The occurrence it names.
    at: DateTime,
    read: Moment,
    period: bool,
}

impl Moved<'_> {
    /// The values of the date line `i` of `b`.
    fn read(&self, cx: &mut Cx<'_>, b: &Block<ICalendarEntry>, i: usize) -> Res<Vec<Date>> {
        let bad = || {
            refuse_fields(
                vec!["recurrenceOverrides".into()],
                "a date line is not read",
            )
        };
        let Some(e) = b.lines[i].entry.as_ref() else {
            return bad();
        };
        if raw_value(b.text(i)).split(',').count() != e.values.len() {
            return bad();
        }
        let mut out = Vec::new();
        for v in &e.values {
            let (d, period) = match v {
                ICalendarValue::PartialDateTime(d) => (d.as_ref(), false),
                ICalendarValue::Period(
                    ICalendarPeriod::Range { start, .. } | ICalendarPeriod::Duration { start, .. },
                ) => (start, true),
                _ => return bad(),
            };
            let read = cx.read_moment(e, d).map_err(Unsupported::new)?;
            // As the item is read: a date stands for the series' time of day,
            // in a RECURRENCE-ID for its midnight.
            let at = match read.date && b.lines[i].name() != "RECURRENCE-ID" {
                true => read.local.date().to_datetime(self.from.time()),
                false => local_in(&read, self.zone.as_ref()).map_err(Unsupported::new)?,
            };
            out.push(Date { at, read, period });
        }
        Ok(out)
    }

    /// Writes the values of the date line `i` where their occurrences go;
    /// one that goes nowhere leaves the line.
    fn rewrite(&self, cx: &mut Cx<'_>, b: &mut Block<ICalendarEntry>, i: usize) -> Res<()> {
        let dates = self.read(cx, b, i)?;
        let to = |d: &Date| self.to.get(&d.at).copied().flatten();
        if self.frame.is_none() && dates.iter().all(|d| to(d) == Some(d.at)) {
            return Ok(());
        }
        let raw: Vec<String> = raw_value(b.text(i)).split(',').map(str::to_owned).collect();
        let time = anchor(self.new).unwrap_or_default().time();
        let mut values = Vec::new();
        // A date cannot name an occurrence at another time of day.
        let own = Frame::of(self.new)?.0;
        let frame = self.frame.as_ref().or_else(|| {
            let off = |d: &Date| d.read.date && to(d).is_some_and(|t| t.time() != time);
            dates.iter().any(off).then_some(&own)
        });
        let period = dates.iter().any(|d| d.period) && !frame.is_some_and(|f| f.date);
        for (d, raw) in dates.iter().zip(raw) {
            let Some(to) = to(d) else {
                continue;
            };
            if frame.is_none() && to == d.at {
                values.push(raw);
                continue;
            }
            let start = match frame {
                Some(f) => moment(to, f.date, f.utc),
                None if d.read.date => moment(to, true, false),
                None => {
                    let zone = d.read.zone.as_ref();
                    let there = match (zone, &self.zone) {
                        (Some(z), Some(_)) => {
                            shift(to, self.zone.as_ref(), Some(z)).map_err(Unsupported::new)?
                        }
                        _ => to,
                    };
                    moment(there, false, raw.split('/').next().is_some_and(utc))
                }
            };
            values.push(match period {
                true => format!("{start}/{}", self.length(to)?),
                false => start,
            });
        }
        if values.is_empty() {
            b.remove(i);
            return Ok(());
        }
        let values = values.join(",");
        let Some(f) = frame else {
            return b.set_value(i, &values);
        };
        b.set_param(i, "TZID", None)?;
        b.set_param(i, "VALUE", None)?;
        let value = if period { ";VALUE=PERIOD" } else { "" };
        b.lines[i].text = format!("{}{value}{}:{values}", head(b.text(i)), f.params);
        Ok(())
    }

    /// The length of the added occurrence at `to`, as a DURATION.
    fn length(&self, to: DateTime) -> Res<String> {
        let own = overrides(self.new)?;
        let item = effective(self.new, own.get(&to), to)?;
        let length = member::<Duration>(&item, "duration")?;
        ical_duration(length.unwrap_or_default().0)
    }
}

/// A date-time value that is UTC (`Z`).
fn utc(value: &str) -> bool {
    value.trim().to_ascii_uppercase().ends_with('Z')
}

/// The `TZID` parameter of `line`.
fn tzid_of(line: &str) -> Option<String> {
    head_parts(head(line)).into_iter().skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        let named = k.trim().eq_ignore_ascii_case("TZID");
        named.then(|| v.trim_matches('"').to_owned())
    })
}

fn new_lines(lines: Vec<String>) -> Vec<PLine<ICalendarEntry>> {
    let line = |text| PLine {
        text,
        orig: None,
        own: true,
        entry: None,
    };
    lines.into_iter().map(line).collect()
}
