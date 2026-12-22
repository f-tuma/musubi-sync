//! The time lines of an item written anew: what an edit in place does not
//! reach (another zone or date form, a task's first time, a moved series
//! whose patch replaces its overrides).

use calcard::icalendar::ICalendar;

use super::value::{flag, member, moment};
use super::{Cx, DateTime, HashMap, Writable, create, key, zone};
use crate::ical::{local_in, parts};
use crate::patch::{Doc, Map, PLine, Res, raw_value, refuse, refuse_fields};
use musubi_model::write::Unsupported;

/// The properties of an exception component a member carries whole.
const MODELLED: &[&str] = &[
    "UID",
    "DTSTAMP",
    "RECURRENCE-ID",
    "DTSTART",
    "DTEND",
    "DURATION",
    "DUE",
    "SUMMARY",
    "DESCRIPTION",
    "LOCATION",
    "STATUS",
    "TRANSP",
    "CLASS",
    "SEQUENCE",
    "CREATED",
    "LAST-MODIFIED",
    "COMPLETED",
    "PERCENT-COMPLETE",
    "PRIORITY",
    "CATEGORIES",
    "RELATED-TO",
];

/// Every one of `lines` (a component without its `BEGIN` and `END`) is
/// carried by a member: a property of [`MODELLED`], a participant's line
/// with the parameters `participants` writes, or an alarm as `alerts`
/// writes it. Anything else is the component's own: an attachment, another
/// client's property or parameter, an alarm with a recipient or a sound.
fn carried<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut alarm = false;
    lines.into_iter().all(|l| {
        let name = crate::patch::property_name(l);
        let params = || {
            crate::patch::head_parts(crate::patch::head(l))
                .into_iter()
                .skip(1)
                .map(|p| {
                    p.split('=')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_uppercase()
                })
                .collect::<Vec<_>>()
        };
        match (alarm, name.as_str()) {
            (false, "BEGIN") => {
                alarm = raw_value(l).trim().eq_ignore_ascii_case("VALARM");
                alarm
            }
            (true, "END") => {
                alarm = false;
                true
            }
            (true, "ACTION") => raw_value(l).trim().eq_ignore_ascii_case("DISPLAY"),
            (true, "TRIGGER" | "DESCRIPTION") => true,
            (true, _) => false,
            (false, "ATTENDEE" | "ORGANIZER") => params()
                .iter()
                .all(|p| ["CN", "ROLE", "PARTSTAT", "RSVP"].contains(&p.as_str())),
            (false, name) => MODELLED.contains(&name),
        }
    })
}

/// The body of `doc` with the master's times as `new` has them and nothing
/// that hangs on the old ones: its time lines are replaced by new ones in
/// the zone and form of `new`, its `EXDATE` and `RDATE` lines and its
/// exception components go (an edit from this body adds those of `new`
/// again, as copies of the master), and so does every VTIMEZONE but the one
/// of the new zone, which is added when missing. The master's other lines
/// stay as they are.
pub(super) fn reframed<T: Writable>(doc: &Doc<ICalendar>, new: &Map) -> Res<String> {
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
    let mut changes = Vec::new();
    let base_zone = parts[base].1.zone.clone();
    for (j, (ast, p)) in parts.iter().enumerate() {
        if j == base {
            continue;
        }
        let c = &doc.comps[comp(*ast)?];
        // An exception that stays would come back as a copy of the master:
        // lines of its own that no member carries (an attachment, another
        // client's property) would be gone.
        let at = p.rid.as_ref().map(|r| local_in(r, base_zone.as_ref()));
        let stays = match at {
            Some(Ok(at)) => new
                .get("recurrenceOverrides")
                .and_then(|o| o.get(key(at).ok()?))
                .is_some(),
            _ => true,
        };
        let own = !carried(
            doc.lines[c.begin + 1..c.end]
                .iter()
                .map(|l| l.text.as_str()),
        );
        if stays && own {
            let field = at.and_then(Result::ok).and_then(|at| key(at).ok());
            return refuse_fields(
                vec![format!("recurrenceOverrides/{}", field.unwrap_or_default())],
                "the occurrence has lines of its own that a rewrite would lose",
            );
        }
        changes.push((c.begin, c.end + 1, Vec::new()));
    }
    let master_comp = comp(parts[base].0)?;
    let mut master = doc.block(master_comp);
    let times = T::TEMPLATE.1;
    for name in times.iter().map(|t| t.1).chain(T::TIMED.iter().copied()) {
        for i in master.all(name) {
            master.remove(i);
        }
    }
    let (date, zone) = (
        flag(new, "showWithoutTime"),
        crate::patch::str_of(new.get("timeZone")),
    );
    let mut tzid = None;
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(new, k)? {
            let (form, utc, id) = create::zone_form(zone, date, k)?;
            tzid = tzid.or(id);
            master.insert(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    let wanted = tzid.map(|z| z.strip_prefix('/').unwrap_or(z));
    let mut found = false;
    for c in doc.comps.iter().filter(|c| c.name == "VTIMEZONE") {
        let named = doc.lines[c.begin..=c.end].iter().any(|l| {
            crate::patch::head(&l.text).eq_ignore_ascii_case("TZID")
                && Some(raw_value(&l.text)) == wanted
        });
        if named && !found {
            found = true;
        } else {
            changes.push((c.begin, c.end + 1, Vec::new()));
        }
    }
    let mut lines = Vec::new();
    if let (Some(zone), false) = (tzid, found) {
        let fresh = zone::zone_lines(zone, new, times, None)?.unwrap_or_default();
        lines.extend(fresh.into_iter().map(|text| PLine {
            text,
            orig: None,
            own: true,
            entry: None,
        }));
    }
    lines.extend(master.lines);
    let m = &doc.comps[master_comp];
    changes.push((m.begin, m.end + 1, lines));
    doc.render(changes)
}
