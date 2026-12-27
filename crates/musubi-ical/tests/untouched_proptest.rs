//! After any accepted edit, everything the edit did not name is unchanged
//! at the provider, including what the canonical form cannot represent.
//!
//! A body this codec created gets lines and parameters of another client
//! (`X-KEEP`, `ATTACH`, an alarm with an action of its own, a birthday as
//! text, an embedded photo); then one edit is encoded over it. An accepted
//! edit must leave every line byte for byte but those of the member it
//! names, and within a list (participants, alarms, exceptions, e-mails, …)
//! every item it does not name: items are matched by identity, never by
//! position. A refusal is the other honest answer and names its fields.

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::patch::{Map, at};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::write::{CodecWrite, ContactPatch, EventPatch, TaskPatch};
use musubi_model::{Contact, Event, Raw, Task};
use musubi_testkit::canonical::{self, object};
use musubi_testkit::laws::Laws;
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

mod writable;

fn step(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// The logical (unfolded) lines of a body.
fn lines(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in body.split("\r\n").filter(|l| !l.is_empty()) {
        match (l.strip_prefix(' ').or(l.strip_prefix('\t')), out.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => out.push(l.to_owned()),
        }
    }
    out
}

fn name(line: &str) -> String {
    let head = line.split([':', ';']).next().unwrap_or("");
    head.rsplit('.').next().unwrap_or("").to_ascii_uppercase()
}

/// The lines from the one holding `marker` back to its `BEGIN` and on to
/// its `END`: the component a marker sits in.
fn block(all: &[String], marker: &str) -> Option<Vec<String>> {
    let at = all.iter().position(|l| l.contains(marker))?;
    let begin = (0..=at).rev().find(|&i| all[i].starts_with("BEGIN:"))?;
    let kind = all[begin].trim_start_matches("BEGIN:").to_owned();
    let end = (at..all.len()).find(|&i| all[i] == format!("END:{kind}"))?;
    Some(all[begin..=end].to_vec())
}

fn fail(what: impl Into<String>, out: &str) -> TestCaseError {
    TestCaseError::fail(format!("{}\n{out}", what.into()))
}

// ---------------------------------------------------------------- events

/// `body` with another client's lines: an `X-KEEP` and an `ATTACH` in
/// every event component, a parameter on every attendee and the organizer,
/// a line in every alarm of the master, and with `foreign` an alarm with an
/// action of its own before the master's alarms.
fn foreign_event(body: &str, foreign: bool, kind: &str) -> String {
    let (mut out, mut events, mut alarms, mut people) = (Vec::new(), 0, 0, 0);
    let mut stack: Vec<&str> = Vec::new();
    let mut master = false;
    let kind_of_item = kind;
    for l in body.split("\r\n").filter(|l| !l.is_empty()) {
        let inside = stack.last().copied();
        if let Some(kind) = l.strip_prefix("BEGIN:") {
            let item = kind_of_item;
            if kind == "VALARM" && master && alarms == 0 && foreign {
                out.extend(
                    [
                        "BEGIN:VALARM",
                        "ACTION:PROCEDURE",
                        "TRIGGER:-PT1M",
                        "X-KEEP:foreign",
                        "END:VALARM",
                    ]
                    .map(str::to_owned),
                );
            }
            stack.push(kind);
            out.push(l.to_owned());
            if kind == "VALARM" && master {
                alarms += 1;
                out.push(format!("X-KEEP:alarm{alarms}"));
            }
            if kind == item {
                master = events == 0;
                out.push(format!("X-KEEP:event{events}"));
                out.push(format!("ATTACH:https://example.org/event{events}.pdf"));
                events += 1;
            }
            continue;
        }
        if l.starts_with("END:") {
            stack.pop();
        }
        let person = ["ATTENDEE", "ORGANIZER"]
            .into_iter()
            .find(|p| inside == Some(kind_of_item) && master && name(l) == *p);
        match person {
            Some(p) => {
                people += 1;
                out.push(format!("{p};X-KEEP=person{people}{}", &l[p.len()..]));
            }
            None => out.push(l.to_owned()),
        }
    }
    out.iter().map(|l| format!("{l}\r\n")).collect()
}

/// One edit of the decoded event `d`, towards the projected event `to`.
#[derive(Debug, Clone)]
enum Edit {
    Member(&'static str),
    /// The whole series is called off.
    Cancel,
    Frame,
    Remove(&'static str, Index),
    Reply(Index),
    Trigger(Index),
    AddAlert,
    AddPerson,
}

fn edit() -> impl Strategy<Value = Edit> {
    let member = proptest::sample::select(vec![
        "title",
        "description",
        "status",
        "privacy",
        "freeBusyStatus",
        "locations",
        "duration",
        "sequence",
        "alerts",
        "participants",
        "recurrenceRules",
        "recurrenceOverrides",
    ]);
    let list = proptest::sample::select(vec!["participants", "alerts", "recurrenceOverrides"]);
    prop_oneof![
        3 => member.prop_map(Edit::Member),
        2 => Just(Edit::Cancel),
        1 => Just(Edit::Frame),
        4 => (list, any::<Index>()).prop_map(|(k, i)| Edit::Remove(k, i)),
        2 => any::<Index>().prop_map(Edit::Reply),
        2 => any::<Index>().prop_map(Edit::Trigger),
        1 => Just(Edit::AddAlert),
        1 => Just(Edit::AddPerson),
    ]
}

fn keys(d: &Map, member: &str) -> Vec<String> {
    d.get(member)
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// The patch of `edit`; `None` when `d` has nothing for it to edit.
fn event_patch(edit: &Edit, d: &Map, to: &Map) -> Option<Map> {
    let mut p = Map::new();
    let set = |p: &mut Map, k: &str| {
        p.insert(k.to_owned(), to.get(k).cloned().unwrap_or(Value::Null));
    };
    match edit {
        Edit::Member(k) => set(&mut p, k),
        Edit::Cancel => {
            p.insert("status".into(), json!("cancelled"));
        }
        Edit::Frame => {
            for k in [
                "start",
                "timeZone",
                "timeZones",
                "showWithoutTime",
                "duration",
                "recurrenceRules",
                "recurrenceOverrides",
            ] {
                set(&mut p, k);
            }
        }
        Edit::Remove(member, i) => {
            let all = keys(d, member);
            let key = all.get(i.index(all.len().max(1)))?;
            p.insert(format!("{member}/{}", step(key)), Value::Null);
        }
        Edit::Reply(i) => {
            let all = keys(d, "participants");
            let key = all.get(i.index(all.len().max(1)))?;
            let now = at(
                d,
                &format!("participants/{}/participationStatus", step(key)),
            );
            let next = if now == Some(&json!("declined")) {
                "accepted"
            } else {
                "declined"
            };
            p.insert(
                format!("participants/{}/participationStatus", step(key)),
                json!(next),
            );
        }
        Edit::Trigger(i) => {
            let all = keys(d, "alerts");
            let key = all.get(i.index(all.len().max(1)))?;
            p.insert(
                format!("alerts/{}/trigger", step(key)),
                json!({"@type": "OffsetTrigger", "offset": "-PT7M", "relativeTo": "start"}),
            );
        }
        Edit::AddAlert => {
            d.get("alerts")?;
            p.insert(
                "alerts/new".into(),
                json!({"trigger": {"@type": "OffsetTrigger", "offset": "-PT9M"}, "action": "display"}),
            );
        }
        Edit::AddPerson => {
            d.get("participants")?;
            p.insert(
                "participants/new@example.net".into(),
                json!({"email": "new@example.net", "roles": {"attendee": true}}),
            );
        }
    }
    Some(p)
}

/// The properties of the master an edit of `member` may change.
fn targets(member: &str) -> &'static [&'static str] {
    const TIMES: &[&str] = &["DTSTART", "DTEND", "DURATION", "EXDATE", "RDATE"];
    match member {
        "title" => &["SUMMARY"],
        "description" => &["DESCRIPTION", "X-ALT-DESC"],
        "status" => &["STATUS"],
        "privacy" => &["CLASS"],
        "freeBusyStatus" => &["TRANSP"],
        "locations" => &["LOCATION"],
        "sequence" => &["SEQUENCE"],
        "participants" => &["ATTENDEE", "ORGANIZER"],
        "recurrenceRules" => &["RRULE"],
        "recurrenceOverrides" => &["EXDATE", "RDATE"],
        "start" | "duration" | "timeZone" | "timeZones" | "showWithoutTime" => TIMES,
        "due" => &["DUE"],
        "progress" => &["STATUS"],
        "progressUpdated" => &["COMPLETED"],
        "percentComplete" => &["PERCENT-COMPLETE"],
        "priority" => &["PRIORITY"],
        "keywords" => &["CATEGORIES"],
        "relatedTo" => &["RELATED-TO"],
        "estimatedDuration" => &["DURATION"],
        _ => &[],
    }
}

/// The master's own lines outside its alarms and outside `named`.
fn master_rest(all: &[String], named: &[&str]) -> Vec<String> {
    let mut rest = block(all, "X-KEEP:event0").unwrap_or_default();
    let mut alarm = false;
    rest.retain(|l| {
        if l == "BEGIN:VALARM" {
            alarm = true;
        }
        let keep = !alarm && !named.contains(&name(l).as_str());
        if l == "END:VALARM" {
            alarm = false;
        }
        keep
    });
    rest.sort();
    rest
}

fn check_event(before: &str, after: &str, d: &Map, patch: &Map) -> Result<(), TestCaseError> {
    let (old, new) = (lines(before), lines(after));
    let mut patched = Value::Object(d.clone());
    musubi_model::patch::apply(&mut patched, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let patched = patched.as_object().cloned().unwrap_or_default();
    let named: Vec<&str> = patch
        .keys()
        .flat_map(|k| targets(k.split('/').next().unwrap_or("")).iter().copied())
        .collect();
    prop_assert_eq!(
        master_rest(&old, &named),
        master_rest(&new, &named),
        "a line of the master outside the edit changed\n{}",
        after
    );
    // Alarms by their key, the position the decoder gives them.
    let mut position = 0;
    for l in old
        .iter()
        .filter(|l| l.starts_with("X-KEEP:alarm") || *l == "X-KEEP:foreign")
    {
        position += 1;
        let was = block(&old, l).unwrap_or_default();
        let key = format!("alerts/{position}");
        let (stays, same) = match l.as_str() {
            "X-KEEP:foreign" => (true, true),
            _ => (
                at(&patched, &key).is_some(),
                at(d, &key) == at(&patched, &key),
            ),
        };
        let now = block(&new, l);
        if stays && same {
            prop_assert_eq!(
                now,
                Some(was),
                "an alarm the edit did not name changed\n{}",
                after
            );
        } else if stays {
            let now = now.ok_or_else(|| fail(format!("{l} is gone"), after))?;
            let rest = |b: &[String]| -> Vec<String> {
                b.iter().filter(|l| name(l) != "TRIGGER").cloned().collect()
            };
            prop_assert_eq!(
                rest(&now),
                rest(&was),
                "a changed alarm lost its lines\n{}",
                after
            );
        }
    }
    // Participants by their address.
    for l in old.iter().filter(|l| l.contains(";X-KEEP=person")) {
        let address = l.rsplit(':').next().unwrap_or("").to_ascii_lowercase();
        let key = format!("participants/{}", step(&address));
        let role = if name(l) == "ORGANIZER" {
            "owner"
        } else {
            "attendee"
        };
        let has = |m: &Map, role: &str| {
            let roles = at(m, &format!("{key}/roles")).and_then(Value::as_object);
            roles.is_some_and(|r| match role {
                "owner" => r.contains_key("owner"),
                _ => r.keys().any(|k| k != "owner"),
            })
        };
        if !has(&patched, role) {
            continue;
        }
        let marker = l
            .split([';', ':'])
            .find(|p| p.starts_with("X-KEEP="))
            .unwrap_or("");
        if at(d, &key) == at(&patched, &key) {
            prop_assert!(
                new.contains(l),
                "the line of an unnamed participant changed: {l}\n{after}"
            );
        } else {
            let kept = new
                .iter()
                .any(|n| n.contains(marker) && n.to_ascii_lowercase().ends_with(&address));
            prop_assert!(kept, "a changed participant lost a parameter: {l}\n{after}");
        }
    }
    // What the edit does not reach at all: an edit that names neither the
    // occurrences nor the times of the series leaves every exception and
    // every line outside the item (the calendar's own, a VTIMEZONE) as it is.
    let reaches = |k: &String| {
        let member = k.split('/').next().unwrap_or("");
        [
            "start",
            "timeZone",
            "timeZones",
            "showWithoutTime",
            "recurrenceRules",
            "recurrenceOverrides",
        ]
        .contains(&member)
    };
    let narrow = !patch.keys().any(reaches);
    if narrow {
        let outside = |all: &[String]| -> Vec<String> {
            let item = all
                .iter()
                .position(|l| l == "BEGIN:VEVENT" || l == "BEGIN:VTODO");
            all[..item.unwrap_or(0)].to_vec()
        };
        prop_assert_eq!(
            outside(&old),
            outside(&new),
            "a line outside the item changed\n{}",
            after
        );
    }
    // Exceptions by their RECURRENCE-ID.
    for l in old
        .iter()
        .filter(|l| l.starts_with("X-KEEP:event") && *l != "X-KEEP:event0")
    {
        let was = block(&old, l).unwrap_or_default();
        if narrow {
            // An occurrence takes the series' member where its override has
            // none: only the lines of the named member may follow it.
            let rest = |b: Vec<String>| -> Vec<String> {
                let alarms = patch.keys().any(|k| k.starts_with("alerts"));
                let mut alarm = false;
                b.into_iter()
                    .filter(|l| {
                        alarm |= l == "BEGIN:VALARM";
                        let keep = !(alarm && alarms) && !named.contains(&name(l).as_str());
                        alarm &= l != "END:VALARM";
                        keep
                    })
                    .collect()
            };
            let now = block(&new, l).ok_or_else(|| fail(format!("{l} is gone"), after))?;
            prop_assert_eq!(
                rest(now),
                rest(was),
                "an exception the edit did not name changed\n{}",
                after
            );
            continue;
        }
        let Some(id) = was.iter().find(|l| name(l) == "RECURRENCE-ID") else {
            continue;
        };
        let survives = new.iter().any(|n| n == id);
        if survives {
            let now = block(&new, l).ok_or_else(|| fail(format!("{l} is gone"), after))?;
            let attach = was
                .iter()
                .find(|l| name(l) == "ATTACH")
                .cloned()
                .unwrap_or_default();
            prop_assert!(
                now.contains(id) && now.contains(&attach),
                "an exception that stays lost its lines\n{}",
                after
            );
        }
    }
    Ok(())
}

// -------------------------------------------------------------- contacts

/// `body` with another client's data: a parameter on every item line, a
/// line of its own, a birthday no date reads, and an embedded photo.
fn foreign_card(body: &str, unread: bool) -> String {
    let mut out = Vec::new();
    let mut n = 0;
    for l in body.split("\r\n").filter(|l| !l.is_empty()) {
        if l == "END:VCARD" {
            out.push("X-KEEP:card".to_owned());
            if unread {
                out.push("BDAY;VALUE=text:circa 1800".to_owned());
            }
            out.push("PHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ".to_owned());
        }
        let prop = name(l);
        if ["EMAIL", "TEL", "ADR", "URL", "IMPP"].contains(&prop.as_str()) {
            n += 1;
            let head = l.split([':', ';']).next().unwrap_or("").len();
            out.push(format!("{};X-KEEP=item{n}{}", &l[..head], &l[head..]));
        } else {
            out.push(l.to_owned());
        }
    }
    out.iter().map(|l| format!("{l}\r\n")).collect()
}

const LISTS: [(&str, &str, &str); 5] = [
    ("emails", "EMAIL", "address"),
    ("phones", "TEL", "number"),
    ("addresses", "ADR", ""),
    ("links", "URL", "uri"),
    ("onlineServices", "IMPP", "uri"),
];

#[derive(Debug, Clone)]
enum CardEdit {
    Member(&'static str),
    Remove(usize, Index),
    Field(usize, Index, &'static str, Value),
    Add(usize),
}

fn card_edit() -> impl Strategy<Value = CardEdit> {
    let member = proptest::sample::select(vec![
        "name",
        "nicknames",
        "organizations",
        "titles",
        "notes",
        "anniversaries",
        "kind",
        "emails",
        "phones",
        "addresses",
        "links",
        "onlineServices",
        "photos",
    ]);
    let field = proptest::sample::select(vec![
        ("pref", json!(1)),
        ("pref", Value::Null),
        ("label", json!("Club")),
        ("label", Value::Null),
        ("contexts", json!(["work"])),
        ("contexts", Value::Null),
    ]);
    prop_oneof![
        3 => member.prop_map(CardEdit::Member),
        3 => (0..LISTS.len(), any::<Index>()).prop_map(|(l, i)| CardEdit::Remove(l, i)),
        3 => (0..LISTS.len(), any::<Index>(), field).prop_map(|(l, i, (k, v))| CardEdit::Field(l, i, k, v)),
        1 => (0..LISTS.len()).prop_map(CardEdit::Add),
    ]
}

fn list_of<'a>(d: &'a Map, member: &str) -> &'a [Value] {
    d.get(member)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn card_patch(edit: &CardEdit, d: &Map, to: &Map) -> Option<Map> {
    let mut p = Map::new();
    match edit {
        CardEdit::Member(k) => {
            p.insert((*k).to_owned(), to.get(*k).cloned().unwrap_or(Value::Null));
        }
        CardEdit::Remove(l, i) => {
            let n = list_of(d, LISTS[*l].0).len();
            (n > 0).then(|| p.insert(format!("{}/{}", LISTS[*l].0, i.index(n)), Value::Null))?;
        }
        CardEdit::Field(l, i, k, v) => {
            let n = list_of(d, LISTS[*l].0).len();
            let item = list_of(d, LISTS[*l].0).get(i.index(n.max(1)))?;
            // Only a member the item's kind has.
            let has = !matches!(
                (*k, LISTS[*l].0),
                ("label", "addresses" | "onlineServices")
                    | ("contexts", "links" | "onlineServices")
            );
            if !has || (v.is_null() && item.get(*k).is_none()) {
                return None;
            }
            p.insert(format!("{}/{}/{k}", LISTS[*l].0, i.index(n)), v.clone());
        }
        CardEdit::Add(l) => {
            let (member, _, primary) = LISTS[*l];
            let n = list_of(d, member).len();
            let item = match primary {
                "address" => json!({"address": "new@example.net"}),
                "number" => json!({"number": "+999"}),
                "uri" => json!({"uri": "https://new.example/"}),
                _ => json!({"street": "New Street 1"}),
            };
            p.insert(format!("{member}/{n}"), item);
        }
    }
    Some(p)
}

fn check_card(before: &str, after: &str, d: &Map, patch: &Map) -> Result<(), TestCaseError> {
    let (old, new) = (lines(before), lines(after));
    let mut patched = Value::Object(d.clone());
    musubi_model::patch::apply(&mut patched, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let patched = patched.as_object().cloned().unwrap_or_default();
    // What no member holds stays whatever the edit.
    for l in [
        "X-KEEP:card",
        "BDAY;VALUE=text:circa 1800",
        "PHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ",
    ] {
        let stays = new.iter().any(|n| n == l) || !old.iter().any(|o| o == l);
        prop_assert!(stays, "{l} is gone\n{after}");
    }
    for (member, prop, primary) in LISTS {
        let (was, now) = (list_of(d, member), list_of(&patched, member));
        let marked: Vec<&String> = old.iter().filter(|l| name(l) == prop).collect();
        prop_assert_eq!(
            marked.len(),
            was.len(),
            "{} lines and items\n{}",
            prop,
            before
        );
        for (item, line) in was.iter().zip(marked) {
            let marker = line
                .split([';', ':'])
                .find(|p| p.starts_with("X-KEEP="))
                .unwrap_or("");
            let id = |v: &Value| match primary {
                "" => v.clone(),
                k => v.get(k).cloned().unwrap_or(Value::Null),
            };
            // Of two items with one address a patch cannot say which it
            // means.
            let twice = |all: &[Value]| {
                let alike = |v: &&Value| *v == item || (!primary.is_empty() && id(v) == id(item));
                all.iter().filter(alike).count() > 1
            };
            if twice(was) || twice(now) {
                continue;
            }
            if now.contains(item) {
                // An item the edit did not name keeps its line, and its
                // group line with it.
                prop_assert!(
                    new.contains(line),
                    "the line of an unnamed item changed: {line}\n{after}"
                );
            } else if now.iter().any(|v| id(v) == id(item)) && !primary.is_empty() {
                prop_assert!(
                    new.iter().any(|n| n.contains(marker)),
                    "a changed item lost a parameter: {line}\n{after}"
                );
            }
        }
    }
    Ok(())
}

fn decoded<K: musubi_model::Kind, C: Codec<K>>(raw: &Raw) -> Option<Map>
where
    K::Canonical: serde::Serialize,
{
    match C::decode(raw) {
        Decoded::Canonical(c) => Some(object(&c)),
        _ => None,
    }
}

proptest! {
    #[test]
    fn an_event_edit_leaves_the_rest_of_the_object_alone(
        a in canonical::event(),
        b in canonical::event(),
        foreign in any::<bool>(),
        edit in edit(),
    ) {
        let laws: Laws<Event, IcalCodec> = Laws::new(|raw| raw);
        let created = laws.created(&a)?;
        let before = foreign_event(&String::from_utf8_lossy(&created.body), foreign, "VEVENT");
        let raw = Raw { media_type: created.media_type, body: before.clone().into_bytes() };
        let d = decoded::<Event, IcalCodec>(&raw);
        prop_assume!(d.is_some());
        let d = d.unwrap_or_default();
        let to = object(&<IcalCodec as CodecWrite<Event>>::project(&b));
        let patch = event_patch(&edit, &d, &to);
        // Nothing of that kind to edit in this document.
        let Some(patch) = patch else {
            return Ok(());
        };
        match <IcalCodec as CodecWrite<Event>>::encode(Some(&raw), &EventPatch(patch.clone())) {
            Err(e) => prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}"),
            Ok(out) => check_event(&before, &String::from_utf8_lossy(&out.body), &d, &patch)?,
        }
    }

    #[test]
    fn a_task_edit_leaves_the_rest_of_the_object_alone(
        a in canonical::task().prop_map(writable::task),
        b in canonical::task(),
        foreign in any::<bool>(),
        member in proptest::sample::select(vec![
            "title", "description", "progress", "progressUpdated", "percentComplete", "priority",
            "keywords", "relatedTo", "estimatedDuration", "locations", "alerts",
        ]),
        alert in proptest::option::of(any::<Index>()),
    ) {
        let laws: Laws<Task, IcalCodec> = Laws::new(|raw| raw);
        let created = laws.created(&a)?;
        let before = foreign_event(&String::from_utf8_lossy(&created.body), foreign, "VTODO");
        let raw = Raw { media_type: created.media_type, body: before.clone().into_bytes() };
        let Some(d) = decoded::<Task, IcalCodec>(&raw) else {
            return Ok(());
        };
        let to = object(&<IcalCodec as CodecWrite<Task>>::project(&b));
        // One alert goes, or one member takes another task's value.
        let patch = match alert {
            Some(i) => event_patch(&Edit::Remove("alerts", i), &d, &to),
            None => event_patch(&Edit::Member(member), &d, &to),
        };
        let Some(patch) = patch else {
            return Ok(());
        };
        match <IcalCodec as CodecWrite<Task>>::encode(Some(&raw), &TaskPatch(patch.clone())) {
            Err(e) => prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}"),
            Ok(out) => check_event(&before, &String::from_utf8_lossy(&out.body), &d, &patch)?,
        }
    }

    #[test]
    fn a_contact_edit_leaves_the_rest_of_the_card_alone(
        a in canonical::contact().prop_map(writable::contact),
        b in canonical::contact().prop_map(writable::contact),
        unread in any::<bool>(),
        edit in card_edit(),
    ) {
        let laws: Laws<Contact, VCardCodec> = Laws::new(|raw| raw);
        let created = laws.created(&a)?;
        let before = foreign_card(&String::from_utf8_lossy(&created.body), unread);
        let raw = Raw { media_type: created.media_type, body: before.clone().into_bytes() };
        let d = decoded::<Contact, VCardCodec>(&raw);
        prop_assume!(d.is_some());
        let d = d.unwrap_or_default();
        let to = object(&<VCardCodec as CodecWrite<Contact>>::project(&b));
        let patch = card_patch(&edit, &d, &to);
        // Nothing of that kind to edit in this document.
        let Some(patch) = patch else {
            return Ok(());
        };
        match VCardCodec::encode(Some(&raw), &ContactPatch(patch.clone())) {
            Err(e) => prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}"),
            Ok(out) => check_card(&before, &String::from_utf8_lossy(&out.body), &d, &patch)?,
        }
    }
}
