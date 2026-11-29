//! New content: the body of a create and the components and lines a patch
//! adds (VALARM, ORGANIZER).

use jiff::Timestamp;
use jiff::civil::DateTime;
use musubi_model::event::{Alert, AlertAction, AlertTrigger, PatchObject, RelativeTo};
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::Writable;
use super::value::{flag, member, moment, signed_duration, utc_stamp};
use super::zone::zone_lines;
use crate::patch::{Map, Res, escape, param_value, refuse_fields, str_of};

/// Parameters and `Z` of a new time in zone `zone` (`""`: floating), and
/// the IANA zone whose VTIMEZONE the body must carry.
pub(super) fn zone_form<'z>(
    zone: &'z str,
    date: bool,
    field: &str,
) -> Res<(String, bool, Option<&'z str>)> {
    match zone {
        _ if date => Ok((";VALUE=DATE".into(), false, None)),
        "" => Ok((String::new(), false, None)),
        "Etc/UTC" => Ok((String::new(), true, None)),
        z if !z.starts_with('/') => Ok((format!(";TZID={z}"), false, Some(z))),
        _ => refuse_fields(
            vec![field.into(), "timeZone".into()],
            "custom time zones are not written",
        ),
    }
}

/// The body of a create: a calendar with the VTIMEZONE of the item's zone
/// and one component holding `UID`, `DTSTAMP` and the times of
/// `T::TEMPLATE`, composed line by line. The patch then fills in the rest.
pub(super) fn template<T: Writable>(patch: &PatchObject) -> Res<String> {
    let uid = str_of(patch.get("uid"));
    if uid.is_empty() {
        return refuse_fields(vec!["uid".into()], "a new item needs a uid");
    }
    // `encode` has no clock: DTSTAMP is the item's own modification or
    // creation time, which the engine puts into every create (plan K7).
    let stamp: Option<Timestamp> = member(patch, "updated")?.or(member(patch, "created")?);
    let Some(stamp) = stamp else {
        return refuse_fields(
            vec!["updated".into()],
            "a new item needs updated or created for DTSTAMP",
        );
    };
    let (name, times) = T::TEMPLATE;
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//musubi-sync//musubi-ical//EN".to_owned(),
    ];
    let mut item = vec![
        format!("BEGIN:{name}"),
        format!("UID:{}", escape(uid)),
        format!("DTSTAMP:{}", utc_stamp(stamp)),
    ];
    let date = flag(patch, "showWithoutTime");
    let mut zone = None;
    for (k, prop) in times {
        if let Some(at) = member::<DateTime>(patch, k)? {
            let (form, utc, tzid) = zone_form(str_of(patch.get("timeZone")), date, k)?;
            zone = zone.or(tzid);
            item.push(format!("{prop}{form}:{}", moment(at, date, utc)));
        }
    }
    if let Some(zone) = zone {
        lines.extend(zone_lines(zone, patch, times, None)?.unwrap_or_default());
    }
    lines.extend(item);
    lines.push(format!("END:{name}"));
    lines.push("END:VCALENDAR".to_owned());
    Ok(lines.iter().map(|l| format!("{l}\r\n")).collect())
}

/// VALARM components for alerts on an item without any: alert `k` is the
/// `k`th VALARM, as the decoder keys them.
pub(super) fn alarms(new: &Map) -> Res<Vec<Vec<String>>> {
    let alerts = new.get("alerts").and_then(Value::as_object);
    let alerts = alerts.cloned().unwrap_or_default();
    let mut out = Vec::new();
    for k in 1..=alerts.len() {
        let key = format!("{k}");
        let field = || vec![format!("alerts/{key}")];
        let Some(a) = alerts.get(&key) else {
            return refuse_fields(
                vec!["alerts".into()],
                "alert ids are written as their VALARM positions 1..n",
            );
        };
        let a: Alert = serde_json::from_value(a.clone())
            .map_err(|e| Unsupported::new(format!("alerts/{key}: {e}")))?;
        let trigger = match a.trigger {
            AlertTrigger::Offset {
                offset,
                relative_to,
            } => {
                let related = if relative_to == RelativeTo::End {
                    ";RELATED=END"
                } else {
                    ""
                };
                format!("TRIGGER{related}:{}", signed_duration(offset)?)
            }
            AlertTrigger::Absolute { when } => {
                format!("TRIGGER;VALUE=DATE-TIME:{}", utc_stamp(when))
            }
            _ => return refuse_fields(field(), "unknown alert trigger"),
        };
        if a.action != AlertAction::Display {
            // shortcut: an EMAIL alarm needs an ATTENDEE recipient the alert does not carry;
            // upgrade if e-mail alerts are created.
            return refuse_fields(field(), "only display alerts are written");
        }
        out.push(vec![
            "BEGIN:VALARM".to_owned(),
            "ACTION:DISPLAY".to_owned(),
            "DESCRIPTION:Reminder".to_owned(),
            trigger,
            "END:VALARM".to_owned(),
        ]);
    }
    Ok(out)
}

/// The `ORGANIZER` line of participant `p` (an e-mail and a name).
pub(super) fn organizer(id: &str, p: &Value) -> Res<String> {
    let email = str_of(p.get("email"));
    if email.is_empty() {
        return refuse_fields(
            vec![format!("participants/{id}")],
            "an organizer is written with an e-mail",
        );
    }
    let cn = str_of(p.get("name"));
    let cn = if cn.is_empty() {
        String::new()
    } else {
        format!(";CN={}", param_value(cn))
    };
    Ok(format!("ORGANIZER{cn}:mailto:{email}"))
}
