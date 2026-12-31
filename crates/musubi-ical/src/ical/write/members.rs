//! Members as properties: the `Writable` edits of VEVENT and VTODO.

use calcard::icalendar::ICalendarEntry;
use musubi_model::write::Unsupported;

use super::value::{changed, flag, ical_duration, is_utc, member, moment, plus, utc_stamp};
use super::{CalendarEvent, CalendarTask, Form, Writable, create};
use crate::ical::project::alert_order;
use crate::ical::{
    DateTime, Duration, EventStatus, TaskProgress, Timestamp, Value, conference, person, uri,
};
use crate::patch::{
    Block, Map, Res, escape, param_value, params, property_name, raw_value, refuse_fields, str_of,
};

/// The addresses in member `k`, a map of `{ <address>: … }`, in the order of
/// their ids.
fn addresses<'a>(m: &'a Map, k: &str, address: &str) -> Res<Vec<&'a str>> {
    let mut all: Vec<_> = m
        .get(k)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .collect();
    all.sort_by(|a, b| alert_order(a.0).cmp(&alert_order(b.0)));
    let all: Vec<&str> = all.iter().map(|(_, v)| str_of(v.get(address))).collect();
    if all.iter().all(|a| uri(a)) {
        Ok(all)
    } else {
        refuse_fields(vec![k.to_owned()], "not an address")
    }
}

/// The one `URL` of either kind.
fn url(b: &mut Block<ICalendarEntry>, new: &Map) -> Res<()> {
    match addresses(new, "links", "href")?.as_slice() {
        [] => b.put("URL", None),
        [l] => b.put("URL", Some(l)),
        _ => refuse_fields(vec!["links".into()], "iCalendar has one URL"),
    }
}

/// The conference lines: one whose address stays keeps its parameters, one
/// whose address is gone goes, a new address gets a `CONFERENCE` after them.
/// Another order of the addresses writes them all anew.
fn conferences(b: &mut Block<ICalendarEntry>, new: &Map) -> Res<()> {
    let want = addresses(new, "virtualLocations", "uri")?;
    let lines: Vec<(usize, String)> = (0..b.lines.len())
        .filter(|&i| b.lines[i].own && !b.text(i).is_empty())
        .filter_map(|i| Some((i, conference(b.lines[i].entry.as_ref()?)?.to_owned())))
        .collect();
    let mut kept: Vec<&str> = Vec::new();
    for (_, l) in &lines {
        if want.contains(&l.as_str()) && !kept.contains(&l.as_str()) {
            kept.push(l);
        }
    }
    if !want.starts_with(&kept) {
        kept.clear();
    }
    for (i, l) in &lines {
        if !kept.contains(&l.as_str()) {
            b.remove(*i);
        }
    }
    for l in &want[kept.len()..] {
        b.insert(format!("CONFERENCE;VALUE=URI:{l}"));
    }
    Ok(())
}

/// Text member `k` as property `prop`; empty removes it.
fn text_prop(b: &mut Block<ICalendarEntry>, new: &Map, k: &str, prop: &str) -> Res<()> {
    let v = str_of(new.get(k));
    b.put(prop, (!v.is_empty()).then(|| escape(v)).as_deref())
}

/// The members both kinds share.
fn edit_common(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
    if changed(old, new, "title") {
        text_prop(b, new, "title", "SUMMARY")?;
    }
    if changed(old, new, "description") {
        text_prop(b, new, "description", "DESCRIPTION")?;
        // The HTML twin (Outlook) would keep showing the old text.
        b.put("X-ALT-DESC", None)?;
    }
    if changed(old, new, "links") {
        url(b, new)?;
    }
    if changed(old, new, "locations") {
        let names: Vec<&str> = new
            .get("locations")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
            .map(|l| l.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        match names.as_slice() {
            [] => b.put("LOCATION", None)?,
            [name] => b.put("LOCATION", Some(&escape(name)))?,
            _ => return refuse_fields(vec!["locations".into()], "iCalendar has one LOCATION"),
        }
    }
    for (member, prop) in [
        ("recurrenceRules", "RRULE"),
        ("excludedRecurrenceRules", "EXRULE"),
    ] {
        if !changed(old, new, member) {
            continue;
        }
        let rules = |m: &Map| -> Vec<String> {
            m.get(member)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect()
        };
        let (o, n) = (rules(old), rules(new));
        let recur = |r: &String| {
            !r.is_empty()
                && r.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"=;,:+-".contains(&c))
        };
        if !n.iter().all(recur) {
            return refuse_fields(vec![member.into()], "not a recurrence rule");
        }
        let lines = b.all(prop);
        if lines.len() != o.len() {
            return refuse_fields(vec![member.into()], "the lines do not match the rules");
        }
        for k in 0..lines.len().max(n.len()) {
            match (lines.get(k), n.get(k)) {
                (Some(&i), Some(r)) if o.get(k) != Some(r) => b.set_value(i, r)?,
                (Some(&i), None) => b.remove(i),
                (None, Some(r)) => b.insert(format!("{prop}:{r}")),
                _ => {}
            }
        }
    }
    for (k, prop) in [("created", "CREATED"), ("updated", "LAST-MODIFIED")] {
        if changed(old, new, k) {
            let t: Option<Timestamp> = member(new, k)?;
            b.put(prop, t.map(utc_stamp).as_deref())?;
        }
    }
    if changed(old, new, "sequence") {
        let n = new.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        b.put("SEQUENCE", Some(&format!("{n}")))?;
    }
    if changed(old, new, "alerts") {
        alerts(b, old, new, f.alerts.as_ref())?;
    }
    Ok(())
}

/// `VALARM`s by key. The decoder keys an alert by the position of its
/// component, and `project` numbers the alerts anew, so `keys` holds the
/// keys of the item as read and as patched, each in the order of `old` and
/// `new`: an alert the patch keeps is its own component, wherever the
/// others go. A changed alert gets a new `TRIGGER` there (its other lines
/// stay), a removed one loses its component, a new one is appended.
fn alerts(
    b: &mut Block<ICalendarEntry>,
    old: &Map,
    new: &Map,
    keys: Option<&(Vec<String>, Vec<String>)>,
) -> Res<()> {
    let of = |m: &Map| -> Vec<Value> {
        let mut all: Vec<(&String, &Value)> = m
            .get("alerts")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .collect();
        all.sort_by(|a, b| {
            crate::ical::project::alert_order(a.0).cmp(&crate::ical::project::alert_order(b.0))
        });
        all.into_iter().map(|(_, v)| v.clone()).collect()
    };
    let (was, now) = (of(old), of(new));
    let all = || refuse_fields(vec!["alerts".into()], "the alarms do not match the alerts");
    let Some((old_keys, new_keys)) =
        keys.filter(|k| k.0.len() == was.len() && k.1.len() == now.len())
    else {
        return all();
    };
    let is = |l: &str, what: &str| l.trim().eq_ignore_ascii_case(what);
    // Every alarm component, read or not: a key is its position.
    let mut alarms = Vec::new();
    let mut begin = None;
    for (i, l) in b.lines.iter().enumerate().filter(|(_, l)| !l.own) {
        if is(&l.text, "BEGIN:VALARM") {
            begin = Some(i);
        } else if let (true, Some(from)) = (is(&l.text, "END:VALARM"), begin) {
            begin = None;
            alarms.push((from, i));
        }
    }
    for (i, key) in old_keys.iter().enumerate() {
        let field = format!("alerts/{key}");
        let place = key
            .parse::<usize>()
            .ok()
            .and_then(|p| alarms.get(p.checked_sub(1)?));
        let Some(&(from, to)) = place else {
            return refuse_fields(vec![field], "the alert has no alarm component");
        };
        match new_keys.iter().position(|k| k == key) {
            None => (from..=to).for_each(|k| b.remove(k)),
            Some(j) if was[i] == now[j] => {}
            Some(j) => {
                // An alert is shown or mailed; another action is the alarm's own.
                if was[i].get("action") != now[j].get("action") {
                    return refuse_fields(vec![field], "an alarm keeps its action");
                }
                let lines = create::alarm(&now[j], &field)?;
                let trigger = lines.iter().find(|l| l.starts_with("TRIGGER"));
                let at = (from..to).find(|&k| property_name(&b.lines[k].text) == "TRIGGER");
                let (Some(trigger), Some(at)) = (trigger, at) else {
                    return refuse_fields(vec![field], "an alarm without a trigger");
                };
                b.lines[at].text.clone_from(trigger);
            }
        }
    }
    for (j, key) in new_keys.iter().enumerate() {
        if !old_keys.contains(key) {
            b.nest(create::alarm(&now[j], &format!("alerts/{key}"))?);
        }
    }
    Ok(())
}

/// Why an edit in place of a time is refused: the line it would change
/// is in another zone or form than the item's.
pub(super) const TWO_FORMS: &str = "the time lines are in another zone or form";

/// A refusal of the time members marked `true`.
fn time_fields(fields: &[(&str, bool)]) -> Res<()> {
    refuse_fields(
        fields
            .iter()
            .filter(|f| f.1)
            .map(|f| f.0.to_owned())
            .collect(),
        TWO_FORMS,
    )
}

impl Writable for CalendarEvent {
    const FIELDS: &'static [&'static str] = &[
        "title",
        "description",
        "locations",
        "virtualLocations",
        "links",
        "start",
        "duration",
        "status",
        "freeBusyStatus",
        "privacy",
        "participants",
        "alerts",
        "recurrenceRules",
        "excludedRecurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VEVENT", &[("start", "DTSTART")]);
    const TIMED: &'static [&'static str] = &["DTEND", "DURATION", "EXDATE", "RDATE"];

    fn without_status(m: &mut Map) -> Res<()> {
        let v = serde_json::to_value(EventStatus::default())
            .map_err(|e| Unsupported::new(format!("{e}")))?;
        m.insert("status".into(), v);
        Ok(())
    }

    fn project(&self) -> (Self, musubi_model::patch::Lost) {
        crate::ical::project::event(self)
    }

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, f, old, new)?;
        if changed(old, new, "virtualLocations") {
            conferences(b, new)?;
        }
        if changed(old, new, "timeZone") || changed(old, new, "showWithoutTime") {
            return time_fields(&[("timeZone", true), ("showWithoutTime", true)]);
        }
        if changed(old, new, "start") || changed(old, new, "duration") {
            if !f.same_zone {
                let both = ["start", "duration"];
                return time_fields(&both.map(|k| (k, changed(old, new, k))));
            }
            let start: DateTime = member(new, "start")?.unwrap_or_default();
            let length = member::<Duration>(new, "duration")?.unwrap_or_default().0;
            let date = flag(new, "showWithoutTime");
            let ds = b
                .first("DTSTART")
                .ok_or_else(|| Unsupported::new("VEVENT without DTSTART"))?;
            if changed(old, new, "start") {
                b.set_value(ds, &moment(start, date, is_utc(b.text(ds))))?;
            }
            if let Some(de) = b.first("DTEND") {
                // An end in another zone than the start is not moved in
                // place: both lines are written anew in the item's zone.
                if params(b.text(de)) != params(b.text(ds))
                    || is_utc(b.text(de)) != is_utc(b.text(ds))
                {
                    return time_fields(&[("duration", true)]);
                }
                match plus(start, length, f.zone.as_ref(), date)? {
                    Some(end) => b.set_value(de, &moment(end, date, is_utc(b.text(de))))?,
                    // An exact DURATION names the end a local DTEND cannot.
                    None => {
                        b.remove(de);
                        b.insert_after(ds, format!("DURATION:{}", ical_duration(length)?));
                    }
                }
            } else if let Some(du) = b.first("DURATION") {
                b.set_value(du, &ical_duration(length)?)?;
            } else if changed(old, new, "duration") {
                b.insert_after(ds, format!("DURATION:{}", ical_duration(length)?));
            }
        }
        for (k, prop, map) in [
            ("status", "STATUS", &[][..]),
            (
                "freeBusyStatus",
                "TRANSP",
                &[("busy", "OPAQUE"), ("free", "TRANSPARENT")][..],
            ),
            ("privacy", "CLASS", &[("secret", "CONFIDENTIAL")][..]),
        ] {
            if changed(old, new, k) {
                let v = str_of(new.get(k));
                let v = map
                    .iter()
                    .find(|(c, _)| *c == v)
                    .map_or_else(|| v.to_ascii_uppercase(), |(_, i)| (*i).to_owned());
                b.put(prop, Some(&v))?;
            }
        }
        if changed(old, new, "participants") {
            participants(b, old, new)?;
        }
        Ok(())
    }
}

/// One `ATTENDEE` line per participant with a role of its own and the
/// `ORGANIZER` line of the owner: a changed participant gets its `CN`,
/// `ROLE`, `PARTSTAT` and `RSVP` set on its line (other parameters stay), a
/// removed one loses its lines, a new one gets new lines.
///
/// The codec has no notion of the account's own address or of who sends
/// invitations: the API layer allows a reply only for the account's own
/// attendee and a new attendee only where the server schedules.
fn participants(b: &mut Block<ICalendarEntry>, old: &Map, new: &Map) -> Res<()> {
    let of = |m: &Map| {
        m.get("participants")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let (o, n) = (of(old), of(new));
    let line_of = |b: &Block<ICalendarEntry>, prop: &str, id: &str| {
        b.all(prop).into_iter().enumerate().find_map(|(k, i)| {
            let key = match b.lines[i].entry.as_ref() {
                Some(e) => person(e, || format!("attendee-{k}")).0,
                // A line of this edit: its address as written.
                None => {
                    let uri = raw_value(b.text(i));
                    match uri.split_once(':') {
                        Some((scheme, a)) if scheme.eq_ignore_ascii_case("mailto") => {
                            a.to_ascii_lowercase()
                        }
                        _ => uri.to_owned(),
                    }
                }
            };
            (key == *id).then_some(i)
        })
    };
    let has =
        |p: &Value, role: &str| p.get("roles").and_then(|r| r.get(role)) == Some(&true.into());
    let attends = |p: &Value| {
        ["chair", "optional", "informational", "attendee"]
            .iter()
            .any(|r| has(p, r))
    };
    // The one ORGANIZER line is freed before another participant takes it.
    for id in o.keys() {
        if !n.get(id).is_some_and(|p| has(p, "owner"))
            && let Some(i) = line_of(b, "ORGANIZER", id)
        {
            b.remove(i);
        }
    }
    let keys: std::collections::BTreeSet<&String> = o.keys().chain(n.keys()).collect();
    for id in keys {
        let (ov, nv) = (o.get(id), n.get(id));
        if ov == nv {
            continue;
        }
        let field = || vec![format!("participants/{id}")];
        let address = |p: &Value| match p.get("email").and_then(Value::as_str) {
            Some(e) => format!("mailto:{e}"),
            None => id.clone(),
        };
        let name = |p: &Value| {
            let cn = str_of(p.get("name"));
            (!cn.is_empty()).then(|| cn.to_owned())
        };
        // ATTENDEE.
        match (line_of(b, "ATTENDEE", id), nv.filter(|p| attends(p))) {
            (Some(i), None) => b.remove(i),
            (line, Some(p)) => {
                let i = match line {
                    Some(i) => i,
                    None => {
                        let text = format!("ATTENDEE:{}", address(p));
                        match b.all("ATTENDEE").last() {
                            Some(&l) => b.insert_after(l, text),
                            None => b.insert(text),
                        }
                        let all = b.all("ATTENDEE");
                        *all.last()
                            .ok_or_else(|| Unsupported::new("no ATTENDEE line"))?
                    }
                };
                let was = ov.filter(|_| line.is_some());
                let differs = |k: &str| was.and_then(|w| w.get(k)) != p.get(k);
                if was.is_some() && differs("email") {
                    b.set_value(i, &address(p))?;
                }
                if differs("name") {
                    b.set_param(i, "CN", name(p).as_deref())?;
                }
                if differs("roles") || was.is_none() {
                    let role = [
                        ("chair", "CHAIR"),
                        ("optional", "OPT-PARTICIPANT"),
                        ("informational", "NON-PARTICIPANT"),
                    ]
                    .into_iter()
                    .find(|(r, _)| has(p, r))
                    .map(|(_, v)| v);
                    b.set_param(i, "ROLE", role)?;
                }
                if differs("participationStatus") {
                    let status = str_of(p.get("participationStatus")).to_ascii_uppercase();
                    let status = (!status.is_empty() && status != "NEEDS-ACTION" || was.is_some())
                        .then_some(status);
                    b.set_param(i, "PARTSTAT", status.as_deref())?;
                }
                if differs("expectReply") {
                    let rsvp = (p.get("expectReply") == Some(&true.into())).then_some("TRUE");
                    b.set_param(i, "RSVP", rsvp)?;
                }
            }
            (None, None) => {}
        }
        // ORGANIZER.
        match (line_of(b, "ORGANIZER", id), nv.filter(|p| has(p, "owner"))) {
            (Some(i), None) => b.remove(i),
            (Some(i), Some(p)) => {
                let was = ov.unwrap_or(&Value::Null);
                if was.get("email") != p.get("email") {
                    b.set_value(i, &address(p))?;
                }
                if was.get("name") != p.get("name") {
                    b.set_param(i, "CN", name(p).as_deref())?;
                }
            }
            (None, Some(p)) => {
                if !b.all("ORGANIZER").is_empty() {
                    return refuse_fields(field(), "the item has another organizer");
                }
                let cn = name(p)
                    .map(|n| format!(";CN={}", param_value(&n)))
                    .unwrap_or_default();
                b.insert(format!("ORGANIZER{cn}:{}", address(p)));
            }
            (None, None) => {}
        }
    }
    Ok(())
}

impl Writable for CalendarTask {
    const FIELDS: &'static [&'static str] = &[
        "title",
        "description",
        "locations",
        "start",
        "due",
        "timeZone",
        "timeZones",
        "showWithoutTime",
        "estimatedDuration",
        "progress",
        "progressUpdated",
        "percentComplete",
        "priority",
        "relatedTo",
        "links",
        "keywords",
        "alerts",
        "recurrenceRules",
        "created",
        "updated",
        "sequence",
    ];
    const TEMPLATE: (&'static str, &'static [(&'static str, &'static str)]) =
        ("VTODO", &[("start", "DTSTART"), ("due", "DUE")]);
    const TIMED: &'static [&'static str] = &["EXDATE", "RDATE"];

    fn without_status(m: &mut Map) -> Res<()> {
        let v = serde_json::to_value(TaskProgress::default())
            .map_err(|e| Unsupported::new(format!("{e}")))?;
        m.insert("progress".into(), v);
        Ok(())
    }

    fn project(&self) -> (Self, musubi_model::patch::Lost) {
        crate::ical::project::task(self)
    }

    fn edit(b: &mut Block<ICalendarEntry>, f: &Form, old: &Map, new: &Map) -> Res<()> {
        edit_common(b, f, old, new)?;
        // The first time brings its form, the last one takes it along.
        let timed = |m: &Map| m.contains_key("start") || m.contains_key("due");
        let form = ["timeZone", "showWithoutTime"];
        if timed(old) && timed(new) && form.iter().any(|k| changed(old, new, k)) {
            return time_fields(&[("timeZone", true), ("showWithoutTime", true)]);
        }
        let date = flag(new, "showWithoutTime");
        // The form of the task's times before the edit, for a time that replaces another.
        let before = b
            .first("DTSTART")
            .or(b.first("DUE"))
            .map(|i| b.text(i).to_owned());
        for (k, prop, sibling) in [("start", "DTSTART", "DUE"), ("due", "DUE", "DTSTART")] {
            if !changed(old, new, k) {
                continue;
            }
            if !f.same_zone {
                return time_fields(&[(k, true)]);
            }
            let at: Option<DateTime> = member(new, k)?;
            let other = b.first(sibling).map(|i| b.text(i).to_owned());
            match (at, b.first(prop)) {
                (None, _) => b.put(prop, None)?,
                (Some(at), Some(i)) => {
                    if other
                        .as_deref()
                        .is_some_and(|o| params(o) != params(b.text(i)))
                    {
                        // DTSTART and DUE in different zones are not edited in
                        // place: both are written anew in the task's zone.
                        return time_fields(&[(k, true)]);
                    }
                    b.set_value(i, &moment(at, date, is_utc(b.text(i))))?;
                }
                (Some(at), None) => {
                    let (form, utc) = match other.as_ref().or(before.as_ref()) {
                        Some(o) => (params(o).to_owned(), is_utc(o)),
                        None => {
                            let zone = str_of(new.get("timeZone"));
                            match create::zone_form(zone, date, k)? {
                                // A zone the body has no VTIMEZONE of: the time lines
                                // are written anew with it.
                                (_, _, Some(_)) => {
                                    return refuse_fields(
                                        vec![k.into(), "timeZone".into()],
                                        "the body has no VTIMEZONE of the zone",
                                    );
                                }
                                (form, utc, None) => (form, utc),
                            }
                        }
                    };
                    b.insert(format!("{prop}{form}:{}", moment(at, date, utc)));
                }
            }
        }
        if changed(old, new, "estimatedDuration") {
            let d: Option<Duration> = member(new, "estimatedDuration")?;
            b.put(
                "DURATION",
                d.map(|d| ical_duration(d.0)).transpose()?.as_deref(),
            )?;
        }
        if changed(old, new, "progress") {
            b.put(
                "STATUS",
                Some(&str_of(new.get("progress")).to_ascii_uppercase()),
            )?;
        }
        if changed(old, new, "progressUpdated") {
            let t: Option<Timestamp> = member(new, "progressUpdated")?;
            b.put("COMPLETED", t.map(utc_stamp).as_deref())?;
        }
        if changed(old, new, "percentComplete") {
            let p = new.get("percentComplete").and_then(Value::as_u64);
            b.put("PERCENT-COMPLETE", p.map(|p| format!("{p}")).as_deref())?;
        }
        if changed(old, new, "priority") {
            let p = new.get("priority").and_then(Value::as_u64).unwrap_or(0);
            b.put("PRIORITY", (p > 0).then(|| format!("{p}")).as_deref())?;
        }
        if changed(old, new, "relatedTo") {
            // The parent's line: a RELATED-TO without RELTYPE, or with PARENT.
            let line = b.all("RELATED-TO").into_iter().find(|&i| {
                let head = params(b.text(i)).to_ascii_uppercase();
                !head.contains("RELTYPE=") || head.contains("RELTYPE=PARENT")
            });
            let parent = str_of(new.get("relatedTo"));
            match (line, parent.is_empty()) {
                (Some(i), true) => b.remove(i),
                (Some(i), false) => b.set_value(i, &escape(parent))?,
                (None, true) => {}
                (None, false) => b.insert(format!("RELATED-TO:{}", escape(parent))),
            }
        }
        if changed(old, new, "keywords") {
            let words: Vec<String> = new
                .get("keywords")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(escape)
                .collect();
            let lines = b.all("CATEGORIES");
            for &i in lines.iter().skip(1) {
                b.remove(i);
            }
            b.put(
                "CATEGORIES",
                (!words.is_empty()).then(|| words.join(",")).as_deref(),
            )?;
        }
        Ok(())
    }
}
