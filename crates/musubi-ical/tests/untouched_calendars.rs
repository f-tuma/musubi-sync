//! The untouched law on calendar objects as real clients write them: the
//! fixtures of this repo, the Musubi and client-style corpus of
//! `spikes/calcard-fidelity` (Google export, iCloud, Outlook/Exchange,
//! Nextcloud, Thunderbird, RFC 5545 examples) and two bodies written here
//! after the documented output of clients the corpus lacks (see [`SHAPES`]).
//!
//! One patch makes up to four edits (a member, another day, zone or rule, a
//! reply, an attendee added, renamed or removed, an alarm added, retimed or removed, an occurrence
//! changed, excluded or dropped). An accepted edit must leave, byte for
//! byte with its folding: every line outside the item (the calendar's own,
//! a VTIMEZONE) unless the times change; every line of the item outside
//! the properties of the named members; the line of every participant, the
//! component of every alarm and of every exception the patch does not
//! name. A named one keeps what the edit does not change: an attendee's
//! other parameters, an alarm's other lines, an exception's own lines. A
//! refusal names its fields. In a series the patch cancels every exception
//! keeps its component, and the cancel can be undone.

use musubi_ical::IcalCodec;
use musubi_model::patch::{Map, at};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use musubi_model::{Event, Raw, Task};
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

/// Bodies after the documented output of clients no fixture covers, written
/// for these laws (`fixtures/shapes`, not captured from a device):
///
/// - DAVx5 with a Google-style meeting: a series in a foreign VTIMEZONE
///   (`X-LIC-LOCATION`, as ical4j writes it), folded and quoted `ATTENDEE`
///   lines with `X-NUM-GUESTS` and `CUTYPE`, an `EMAIL` alarm with its own
///   `ATTENDEE` and an `X-` property, Apple's `ACTION:NONE` alarm before the
///   others, an exception with an attachment and its own alarm, an
///   `EXDATE`, an `RDATE`, and `X-` properties in every component;
/// - Tasks.org / OpenTasks: a VTODO with `X-APPLE-SORT-ORDER`,
///   `RELATED-TO;RELTYPE=PARENT`, a relative and an absolute alarm with
///   `X-WR-ALARMUID`.
const SHAPES: usize = 2;

/// Every calendar object of the fixtures and the corpus, with CRLF ends;
/// the [`SHAPES`] first.
fn bodies() -> Vec<String> {
    let root = env!("CARGO_MANIFEST_DIR");
    let mut out = Vec::new();
    for dir in [
        "tests/fixtures/shapes",
        "tests/fixtures/events",
        "tests/fixtures/tasks",
        "../../spikes/calcard-fidelity/corpus/synth",
        "../../spikes/calcard-fidelity/corpus/musubi",
    ] {
        let dir = format!("{root}/{dir}");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{dir}: {e}"))
            .filter_map(|f| Some(f.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "ics"))
            .collect();
        files.sort();
        for f in files {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()).into_owned();
            out.push(text.replace("\r\n", "\n").replace('\n', "\r\n"));
        }
        assert!(out.len() >= SHAPES, "the written shapes come first");
    }
    out
}

/// The content lines of a body, each with its folds as written.
fn lines(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in body.split("\r\n").filter(|l| !l.is_empty()) {
        match (l.starts_with([' ', '\t']), out.last_mut()) {
            (true, Some(last)) => {
                last.push_str("\r\n");
                last.push_str(l);
            }
            _ => out.push(l.to_owned()),
        }
    }
    out
}

fn unfolded(line: &str) -> String {
    line.replace("\r\n ", "").replace("\r\n\t", "")
}

fn name(line: &str) -> String {
    unfolded(line)
        .split([':', ';'])
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

/// A component of the body: its lines without its nested components, and
/// those apart.
#[derive(Debug, Clone, Default, PartialEq)]
struct Comp {
    kind: String,
    own: Vec<String>,
    nested: Vec<Vec<String>>,
}

/// The lines outside every component of `kind`, and those components.
fn split(all: &[String], kind: &str) -> (Vec<String>, Vec<Comp>) {
    let (mut outside, mut comps) = (Vec::new(), Vec::new());
    let mut cur: Option<Comp> = None;
    let mut inner: Option<Vec<String>> = None;
    for l in all {
        let begin = l.strip_prefix("BEGIN:").map(str::to_ascii_uppercase);
        let end = l.strip_prefix("END:").map(str::to_ascii_uppercase);
        match (&mut cur, &mut inner) {
            (None, _) if begin.as_deref() == Some(kind) => {
                cur = Some(Comp {
                    kind: kind.to_owned(),
                    ..Comp::default()
                });
            }
            (None, _) => outside.push(l.clone()),
            (Some(c), Some(n)) => {
                n.push(l.clone());
                if end.is_some() && n[0].strip_prefix("BEGIN:").map(str::to_ascii_uppercase) == end
                {
                    c.nested.push(inner.take().unwrap_or_default());
                }
            }
            (Some(_), None) if end.as_deref() == Some(kind) => comps.extend(cur.take()),
            (Some(_), None) if begin.is_some() => inner = Some(vec![l.clone()]),
            (Some(c), None) => c.own.push(l.clone()),
        }
    }
    (outside, comps)
}

fn decode(body: &str, task: bool) -> Option<Map> {
    let raw = Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    };
    let value = match task {
        true => match <IcalCodec as Codec<Task>>::decode(&raw) {
            Decoded::Canonical(c) => serde_json::to_value(&c).ok(),
            _ => None,
        },
        false => match <IcalCodec as Codec<Event>>::decode(&raw) {
            Decoded::Canonical(c) => serde_json::to_value(&c).ok(),
            _ => None,
        },
    };
    value.and_then(|v| v.as_object().cloned())
}

fn step(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

#[derive(Debug, Clone)]
enum Edit {
    Text(&'static str),
    Enum(&'static str, &'static str),
    /// The item a day later.
    Move,
    /// The same clock in another zone.
    Zone,
    /// A rule that has every occurrence of the old one.
    Rule,
    /// The whole item, with every occurrence.
    Cancel,
    Reply(Index),
    Rename(Index),
    RemovePerson(Index),
    AddPerson,
    RemoveAlert(Index),
    Trigger(Index),
    AddAlert,
    DropOverride(Index),
    Exclude(Index),
    Retitle(Index),
}

fn edit() -> impl Strategy<Value = Edit> {
    let text = proptest::sample::select(vec!["title", "description"]);
    let value = proptest::sample::select(vec![
        ("status", "tentative"),
        ("status", "cancelled"),
        ("privacy", "private"),
        ("freeBusyStatus", "free"),
        ("progress", "completed"),
        ("progress", "in-process"),
    ]);
    prop_oneof![
        2 => text.prop_map(Edit::Text),
        2 => value.prop_map(|(k, v)| Edit::Enum(k, v)),
        2 => Just(Edit::Move),
        1 => Just(Edit::Zone),
        1 => Just(Edit::Rule),
        1 => Just(Edit::Cancel),
        2 => any::<Index>().prop_map(Edit::Reply),
        1 => any::<Index>().prop_map(Edit::Rename),
        1 => any::<Index>().prop_map(Edit::RemovePerson),
        1 => Just(Edit::AddPerson),
        2 => any::<Index>().prop_map(Edit::RemoveAlert),
        1 => any::<Index>().prop_map(Edit::Trigger),
        1 => Just(Edit::AddAlert),
        1 => any::<Index>().prop_map(Edit::DropOverride),
        1 => any::<Index>().prop_map(Edit::Exclude),
        2 => any::<Index>().prop_map(Edit::Retitle),
    ]
}

/// The edits of one patch. Every other one cancels the item together with
/// what writes its times anew, so that each default run meets every such
/// pair on a series with exceptions many times.
fn edits() -> impl Strategy<Value = Vec<Edit>> {
    let times = proptest::sample::select(vec![Edit::Move, Edit::Zone, Edit::Rule]);
    let cancelled = (times, prop::collection::vec(edit(), 0..3)).prop_map(|(t, more)| {
        let both = [Edit::Cancel, t];
        both.into_iter().chain(more).collect()
    });
    prop_oneof![1 => prop::collection::vec(edit(), 1..4), 1 => cancelled]
}

fn keys(d: &Map, member: &str) -> Vec<String> {
    d.get(member)
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// The pointer and value of `edit` on `d`; `None` when `d` has nothing for it.
fn pointer(edit: &Edit, d: &Map, task: bool) -> Option<(String, Value)> {
    let pick = |member: &str, i: &Index| {
        let all = keys(d, member);
        (!all.is_empty()).then(|| all[i.index(all.len())].clone())
    };
    Some(match edit {
        Edit::Text(k) => ((*k).to_owned(), json!(format!("edited {k}"))),
        Edit::Enum(k, v) => {
            let ours = matches!(*k, "progress") == task;
            (ours && d.get(*k) != Some(&json!(v))).then(|| ((*k).to_owned(), json!(v)))?
        }
        Edit::Move => {
            let member = if d.contains_key("start") {
                "start"
            } else {
                "due"
            };
            let at: jiff::civil::DateTime = d.get(member)?.as_str()?.parse().ok()?;
            let next = at.checked_add(jiff::Span::new().days(1)).ok()?;
            (member.to_owned(), json!(next))
        }
        Edit::Zone => {
            d.get("timeZone")?.as_str()?;
            ("timeZone".to_owned(), json!("America/New_York"))
        }
        Edit::Rule => {
            d.get("recurrenceRules")?;
            ("recurrenceRules".to_owned(), json!(["FREQ=DAILY"]))
        }
        Edit::Cancel => {
            let member = if task { "progress" } else { "status" };
            (d.get(member) != Some(&json!("cancelled")))
                .then(|| (member.to_owned(), json!("cancelled")))?
        }
        Edit::Reply(i) => {
            let key = pick("participants", i)?;
            let p = format!("participants/{}/participationStatus", step(&key));
            let next = if at(d, &p) == Some(&json!("declined")) {
                "accepted"
            } else {
                "declined"
            };
            (p, json!(next))
        }
        Edit::Rename(i) => {
            let key = pick("participants", i)?;
            (
                format!("participants/{}/name", step(&key)),
                json!("Renamed Person"),
            )
        }
        Edit::RemovePerson(i) => (
            format!("participants/{}", step(&pick("participants", i)?)),
            Value::Null,
        ),
        Edit::AddPerson => {
            d.get("participants")?;
            let new = json!({"email": "new@example.net", "roles": {"attendee": true}});
            ("participants/new@example.net".to_owned(), new)
        }
        Edit::RemoveAlert(i) => (format!("alerts/{}", step(&pick("alerts", i)?)), Value::Null),
        Edit::Trigger(i) => {
            let key = pick("alerts", i)?;
            let trigger =
                json!({"@type": "OffsetTrigger", "offset": "-PT7M", "relativeTo": "start"});
            (format!("alerts/{}/trigger", step(&key)), trigger)
        }
        Edit::AddAlert => {
            d.get("alerts")?;
            let new = json!({"trigger": {"@type": "OffsetTrigger", "offset": "-PT9M"}, "action": "display"});
            ("alerts/99".to_owned(), new)
        }
        Edit::DropOverride(i) => (
            format!("recurrenceOverrides/{}", pick("recurrenceOverrides", i)?),
            Value::Null,
        ),
        Edit::Exclude(i) => {
            let key = pick("recurrenceOverrides", i)?;
            (
                format!("recurrenceOverrides/{key}"),
                json!({"excluded": true}),
            )
        }
        Edit::Retitle(i) => {
            let key = pick("recurrenceOverrides", i)?;
            let o = at(d, &format!("recurrenceOverrides/{key}"))?.as_object()?;
            (!o.is_empty() && !o.contains_key("excluded")).then(|| {
                (
                    format!("recurrenceOverrides/{key}/title"),
                    json!("edited occurrence"),
                )
            })?
        }
    })
}

/// The properties of a component an edit of `member` may change.
fn targets(member: &str) -> &'static [&'static str] {
    match member {
        "title" => &["SUMMARY"],
        "description" => &["DESCRIPTION", "X-ALT-DESC"],
        "status" | "progress" => &["STATUS"],
        "privacy" => &["CLASS"],
        "freeBusyStatus" => &["TRANSP"],
        "participants" => &["ATTENDEE", "ORGANIZER"],
        "recurrenceOverrides" => &["EXDATE", "RDATE"],
        "recurrenceRules" => &["RRULE"],
        "timeZone" => &[
            "DTSTART",
            "DTEND",
            "DURATION",
            "DUE",
            "EXDATE",
            "RDATE",
            "RECURRENCE-ID",
        ],
        "start" | "due" => &["DTSTART", "DTEND", "DURATION", "DUE"],
        _ => &[],
    }
}

/// The address a participant's line is keyed by.
fn address(line: &str) -> String {
    let l = unfolded(line);
    let value = l
        .rsplit_once("mailto:")
        .or(l.rsplit_once("MAILTO:"))
        .map_or("", |v| v.1);
    value.to_ascii_lowercase()
}

/// `line` without the parameters an edit of a participant may set.
fn person_rest(line: &str) -> Vec<String> {
    let l = unfolded(line);
    let head = l.split(":mailto:").next().unwrap_or("").to_owned();
    let mut parts: Vec<String> = Vec::new();
    let mut quoted = false;
    let mut cur = String::new();
    for c in head.chars() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    parts.retain(|p| {
        let n = p.split('=').next().unwrap_or("").to_ascii_uppercase();
        !["PARTSTAT", "CN", "ROLE", "RSVP"].contains(&n.as_str())
    });
    parts.sort();
    parts
}

fn check(before: &str, after: &str, d: &Map, patch: &Map, task: bool) -> Result<(), TestCaseError> {
    let kind = if task { "VTODO" } else { "VEVENT" };
    let (old_out, old) = split(&lines(before), kind);
    let (new_out, new) = split(&lines(after), kind);
    let members: Vec<&str> = patch
        .keys()
        .map(|k| k.split('/').next().unwrap_or(""))
        .collect();
    let named: Vec<&str> = members
        .iter()
        .flat_map(|m| targets(m).iter().copied())
        .collect();
    let mut patched = Value::Object(d.clone());
    musubi_model::patch::apply(&mut patched, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let patched = patched.as_object().cloned().unwrap_or_default();
    // The calendar's own lines stay, and every VTIMEZONE unless the item
    // gets other occurrences (it is then checked against the zone data, and
    // kept or replaced).
    let moved = ["start", "due", "timeZone", "recurrenceRules"]
        .iter()
        .any(|m| members.contains(m));
    let outside = |all: Vec<String>| -> Vec<String> {
        let mut zone = false;
        all.into_iter()
            .filter(|l| {
                zone |= l.eq_ignore_ascii_case("BEGIN:VTIMEZONE");
                let keep = !(zone && moved);
                zone &= !l.eq_ignore_ascii_case("END:VTIMEZONE");
                keep
            })
            .collect()
    };
    prop_assert_eq!(
        outside(old_out),
        outside(new_out),
        "a line outside the item changed\n{}",
        after
    );
    let rid = |c: &Comp| c.own.iter().find(|l| name(l) == "RECURRENCE-ID").cloned();
    let rest = |c: &Comp| -> Vec<String> {
        let mut v: Vec<String> = c
            .own
            .iter()
            .filter(|l| !named.contains(&name(l).as_str()))
            .cloned()
            .collect();
        v.sort();
        v
    };
    let Some(master) = old.iter().find(|c| rid(c).is_none()) else {
        return Ok(());
    };
    let now = new.iter().find(|c| rid(c).is_none());
    let now = now.ok_or_else(|| TestCaseError::fail(format!("the master is gone\n{after}")))?;
    prop_assert_eq!(
        rest(master),
        rest(now),
        "a line of the item outside the edit changed\n{}",
        after
    );
    // Participants by their address.
    for l in master
        .own
        .iter()
        .filter(|l| ["ATTENDEE", "ORGANIZER"].contains(&name(l).as_str()))
    {
        let key = format!("participants/{}", step(&address(l)));
        if address(l).is_empty()
            || master
                .own
                .iter()
                .filter(|o| address(o) == address(l))
                .count()
                > 2
        {
            continue;
        }
        let owner = name(l) == "ORGANIZER";
        let stays = at(&patched, &key)
            .and_then(|p| p.get("roles"))
            .and_then(Value::as_object)
            .is_some_and(|r| {
                if owner {
                    r.contains_key("owner")
                } else {
                    r.keys().any(|k| k != "owner")
                }
            });
        if !stays {
            continue;
        }
        if at(d, &key) == at(&patched, &key) {
            prop_assert!(
                now.own.contains(l),
                "the line of an unnamed participant changed: {l}\n{after}"
            );
        } else {
            let kept = now.own.iter().any(|n| {
                name(n) == name(l) && address(n) == address(l) && person_rest(n) == person_rest(l)
            });
            prop_assert!(kept, "a changed participant lost a parameter: {l}\n{after}");
        }
    }
    // Alarms by their key, the position of the component.
    for (i, alarm) in master.nested.iter().enumerate() {
        let key = format!("alerts/{}", i + 1);
        let foreign = at(d, &key).is_none();
        if foreign || at(d, &key) == at(&patched, &key) {
            prop_assert!(
                now.nested.contains(alarm),
                "an alarm the edit did not name changed: {alarm:?}\n{after}"
            );
        } else if at(&patched, &key).is_some() {
            let rest = |a: &Vec<String>| -> Vec<String> {
                a.iter().filter(|l| name(l) != "TRIGGER").cloned().collect()
            };
            prop_assert!(
                now.nested.iter().any(|n| rest(n) == rest(alarm)),
                "a changed alarm lost its lines: {alarm:?}\n{after}"
            );
        }
    }
    // Exceptions by their RECURRENCE-ID: one the patch does not name keeps
    // every line (an occurrence takes the series' member where its override
    // has none, so the lines of a named member may follow); a named one that
    // stays keeps the lines of its own.
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).take(8).collect() };
    let on = |c: &Comp| {
        let id = unfolded(&rid(c).unwrap_or_default());
        digits(id.rsplit(':').next().unwrap_or(""))
    };
    let edits_of = |c: &Comp| {
        let day = on(c);
        let all = patch.iter();
        all.filter(move |(k, _)| {
            let key = k.strip_prefix("recurrenceOverrides/");
            key.is_some_and(|k| digits(k) == day)
        })
    };
    let touched = |c: &Comp| edits_of(c).next().is_some();
    // Its component goes with its override, or when an occurrence is
    // excluded; in a cancelled series that one is cancelled like the others.
    let cancelled = ["status", "progress"]
        .iter()
        .any(|m| patched.get(*m) == Some(&json!("cancelled")));
    let goes = |c: &Comp| {
        edits_of(c).any(|(_, v)| v.is_null() || !cancelled && v.get("excluded").is_some())
    };
    let stay = old.iter().filter(|c| rid(c).is_some() && !goes(c));
    let stay: Vec<&Comp> = stay.collect();
    let now: Vec<&Comp> = new.iter().filter(|c| rid(c).is_some()).collect();
    // In another zone the RECURRENCE-ID is another: the order tells.
    let zone = members.contains(&"timeZone");
    let same = |c: &Comp| match zone {
        true => {
            let i = stay.iter().position(|s| *s == c)?;
            now.get(i).copied()
        }
        false => now.iter().find(|n| rid(n) == rid(c)).copied(),
    };
    for c in old.iter().filter(|c| rid(c).is_some()) {
        let same = same(c);
        prop_assert!(
            same.is_some() || !cancelled || goes(c),
            "a cancelled series lost a component: {:?}\n{after}",
            rid(c)
        );
        if !touched(c) {
            let n = same.ok_or_else(|| {
                TestCaseError::fail(format!(
                    "an exception no edit names is gone: {:?}\n{after}",
                    rid(c)
                ))
            })?;
            prop_assert_eq!(
                rest(c),
                rest(n),
                "an exception the edit did not name changed\n{}",
                after
            );
            let alarms = members.contains(&"alerts");
            prop_assert!(
                alarms || c.nested == n.nested,
                "an alarm of an unnamed exception changed\n{}",
                after
            );
        } else if let Some(n) = same {
            // Besides what the edit of the occurrence sets, the lines of a
            // member the patch names for the series may follow it.
            let own = |c: &Comp| -> Vec<String> {
                let known = ["SUMMARY", "STATUS", "SEQUENCE", "LAST-MODIFIED", "DTSTAMP"];
                let set = |l: &&String| {
                    known.contains(&name(l).as_str()) || named.contains(&name(l).as_str())
                };
                c.own.iter().filter(|l| !set(l)).cloned().collect()
            };
            prop_assert_eq!(
                own(c),
                own(n),
                "a changed exception lost its lines\n{}",
                after
            );
            prop_assert!(
                members.contains(&"alerts") || c.nested == n.nested,
                "a changed exception lost its alarms\n{}",
                after
            );
        }
    }
    Ok(())
}

fn encode(body: &str, patch: &Map, task: bool) -> Result<Raw, Unsupported> {
    let raw = Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    };
    match task {
        true => <IcalCodec as CodecWrite<Task>>::encode(Some(&raw), &TaskPatch(patch.clone())),
        false => <IcalCodec as CodecWrite<Event>>::encode(Some(&raw), &EventPatch(patch.clone())),
    }
}

/// A patch that cancels the item can be undone: with the status it had and
/// the occurrences the entity still has, it reads with its old status again.
fn undone(out: &str, d: &Map, patch: &Map, task: bool) -> Result<(), TestCaseError> {
    let member = if task { "progress" } else { "status" };
    if patch.get(member) != Some(&json!("cancelled")) {
        return Ok(());
    }
    let mut entity = Value::Object(d.clone());
    musubi_model::patch::apply(&mut entity, patch)
        .map_err(|e| TestCaseError::fail(format!("{e}")))?;
    let mut back = Map::new();
    for (k, v) in [
        (member, d.get(member)),
        ("recurrenceOverrides", entity.get("recurrenceOverrides")),
    ] {
        back.insert(k.to_owned(), v.cloned().unwrap_or(Value::Null));
    }
    let again = encode(out, &back, task)
        .map_err(|e| TestCaseError::fail(format!("cannot be undone: {e} {:?}\n{out}", e.fields)))?;
    let again = String::from_utf8_lossy(&again.body).into_owned();
    let now = decode(&again, task).unwrap_or_default();
    prop_assert_eq!(
        now.get(member),
        d.get(member),
        "the status is another\n{}",
        again
    );
    Ok(())
}

fn run(body: &str, edits: &[Edit], task: bool) -> Result<bool, TestCaseError> {
    let Some(d) = decode(body, task) else {
        return Ok(false);
    };
    let mut patch = Map::new();
    for e in edits {
        if let Some((k, v)) = pointer(e, &d, task) {
            // No pointer under or over another.
            let clash = patch.keys().any(|p| {
                p == &k || p.starts_with(&format!("{k}/")) || k.starts_with(&format!("{p}/"))
            });
            if !clash {
                patch.insert(k, v);
            }
        }
    }
    if patch.is_empty() {
        return Ok(false);
    }
    match encode(body, &patch, task) {
        Err(e) => {
            prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}");
            Ok(false)
        }
        Ok(out) => {
            let out = String::from_utf8_lossy(&out.body).into_owned();
            check(body, &out, &d, &patch, task)?;
            undone(&out, &d, &patch, task)?;
            Ok(true)
        }
    }
}

proptest! {
    #[test]
    fn an_edit_on_a_real_calendar_object_leaves_the_rest_alone(
        // The written shapes as often as the whole corpus.
        which in prop_oneof![1 => 0..SHAPES, 1 => any::<Index>().prop_map(|i| SHAPES + i.index(1000))],
        edits in edits(),
    ) {
        let all = bodies();
        let body = &all[which.min(SHAPES + (which - SHAPES.min(which)) % (all.len() - SHAPES))];
        let task = !body.contains("BEGIN:VEVENT");
        run(body, &edits, task)?;
    }
}

/// The law is not empty-handed: over the corpus, edits of every kind are
/// accepted, not only refused.
#[test]
fn edits_of_every_kind_are_accepted_somewhere() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let all = bodies();
    let mut accepted = std::collections::BTreeSet::new();
    for n in 0..4000 {
        let e = edit().new_tree(&mut runner).expect("an edit").current();
        let body = &all[n % all.len()];
        let task = !body.contains("BEGIN:VEVENT");
        if run(body, std::slice::from_ref(&e), task).expect("the law holds") {
            let kind = format!("{e:?}");
            accepted.insert(kind.split('(').next().unwrap_or("").to_owned());
        }
    }
    let all_kinds = [
        "AddAlert",
        "AddPerson",
        "Cancel",
        "DropOverride",
        "Enum",
        "Exclude",
        "Move",
        "RemoveAlert",
        "RemovePerson",
        "Rename",
        "Reply",
        "Retitle",
        "Rule",
        "Text",
        "Trigger",
        "Zone",
    ];
    assert_eq!(accepted.into_iter().collect::<Vec<_>>(), all_kinds);
}

/// Cancelled and confirmed again, a series has every line it had, also those
/// of an exception that differs from the series in its zone, has no time of
/// its own or other alarms.
#[test]
fn a_cancelled_series_that_is_confirmed_again_is_as_it_was() {
    let alarm = |n: u8| {
        format!("BEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT{n}M\nDESCRIPTION:a\nEND:VALARM\n")
    };
    let of = |kind: &str, first: &str, own: &str| {
        format!(
            "BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//x//EN\nBEGIN:{kind}\nUID:u\n\
             DTSTAMP:20261101T000000Z\nSUMMARY:Walk\n{first}RRULE:FREQ=WEEKLY\nEND:{kind}\n\
             BEGIN:{kind}\nUID:u\nDTSTAMP:20261101T000000Z\nSUMMARY:Run\nX-KEEP:1\n{own}\
             END:{kind}\nEND:VCALENDAR\n"
        )
        .replace('\n', "\r\n")
    };
    let nine = "DTSTART:20261102T090000Z\nDTEND:20261102T100000Z\n";
    let same = "RECURRENCE-ID:20261109T090000Z\nDTSTART:20261109T090000Z\nDTEND:20261109T100000Z\n";
    let two = format!("{nine}{}{}", alarm(5), alarm(9));
    let zoned = "RECURRENCE-ID:20261109T090000Z\nDTSTART;TZID=Europe/Prague:20261109T140000\n\
                 DTEND;TZID=Europe/Prague:20261109T150000\n";
    for (case, body, task) in [
        (
            "no time",
            of(
                "VTODO",
                "DTSTART:20261102T090000Z\nDUE:20261102T100000Z\n",
                "RECURRENCE-ID:20261109T090000Z\n",
            ),
            true,
        ),
        (
            "other alarms",
            of("VEVENT", &two, &format!("{same}{}", alarm(7))),
            false,
        ),
        ("another zone", of("VEVENT", nine, zoned), false),
    ] {
        let d = decode(&body, task).expect("reads");
        let member = if task { "progress" } else { "status" };
        let status = |v: Value| Map::from_iter([(member.to_owned(), v)]);
        let written = |body: &str, patch: &Map| {
            let raw = encode(body, patch, task).unwrap_or_else(|e| panic!("{case}: {e:?}"));
            String::from_utf8(raw.body).expect("utf-8")
        };
        let off = written(&body, &status(json!("cancelled")));
        assert_eq!(off.matches("STATUS:CANCELLED").count(), 2, "{case}\n{off}");
        let mut back = status(d.get(member).cloned().unwrap_or(Value::Null));
        back.insert(
            "recurrenceOverrides".into(),
            d["recurrenceOverrides"].clone(),
        );
        let on = written(&off, &back);
        let plain = |b: &str| -> Vec<String> {
            let all = lines(b).into_iter();
            all.filter(|l| name(l) != "STATUS").collect()
        };
        assert_eq!(plain(&on), plain(&body), "{case}");
        assert!(!on.contains("CANCELLED"), "{case}\n{on}");
    }
}
