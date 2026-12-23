//! A series that moves with its exceptions: each keeps its component, its
//! content and its own time, and only the occurrence it names moves
//! (`RECURRENCE-ID`, `EXDATE`, `RDATE`). The patches are those the engine
//! accepts: the new time of the series and the overrides whose key changes
//! under the new one (`musubi_engine::series`).

use std::collections::BTreeMap;

use jiff::Span;
use jiff::civil::DateTime;
use musubi_ical::IcalCodec;
use musubi_model::patch::{Map, apply, diff};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::series::SeriesMove;
use musubi_model::write::{CodecWrite, EventPatch, TaskPatch, Unsupported};
use musubi_model::{Event, Raw, Task};
use serde_json::{Value, json};

fn fixture(path: &str) -> String {
    let path = format!("{}/tests/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn raw(body: &str) -> Raw {
    Raw {
        media_type: MediaType::Calendar,
        body: body.as_bytes().to_vec(),
    }
}

fn is_task(body: &str) -> bool {
    !body.contains("BEGIN:VEVENT")
}

fn decode(body: &str) -> Option<Map> {
    fn json<T: serde::Serialize>(d: Decoded<T>) -> Option<Value> {
        match d {
            Decoded::Canonical(c) => serde_json::to_value(&c).ok(),
            _ => None,
        }
    }
    let item = match is_task(body) {
        true => json(<IcalCodec as Codec<Task>>::decode(&raw(body))),
        false => json(<IcalCodec as Codec<Event>>::decode(&raw(body))),
    };
    item?.as_object().cloned()
}

fn encode(body: &str, patch: Value) -> Result<String, Unsupported> {
    let patch = patch.as_object().cloned().expect("a patch");
    let base = raw(body);
    let out = match is_task(body) {
        true => <IcalCodec as CodecWrite<Task>>::encode(Some(&base), &TaskPatch(patch)),
        false => <IcalCodec as CodecWrite<Event>>::encode(Some(&base), &EventPatch(patch)),
    }?;
    Ok(String::from_utf8(out.body).expect("utf-8"))
}

/// The body under `patch`, which reads back as the patched item.
fn written(body: &str, patch: Value) -> String {
    let out = encode(body, patch.clone()).unwrap_or_else(|e| panic!("{e:?}"));
    let mut want = Value::Object(decode(body).expect("reads"));
    apply(&mut want, patch.as_object().expect("a patch")).expect("applies");
    let got = Value::Object(decode(&out).expect("reads back"));
    let bare = |mut v: Value| {
        // The zone data follows the zone; a floating item names none.
        let item = v.as_object_mut().expect("an item");
        item.remove("timeZones");
        item.retain(|k, v| k != "timeZone" || !v.is_null());
        v
    };
    let (got, want) = (bare(got), bare(want));
    let differs = diff(
        want.as_object().expect("an item"),
        got.as_object().expect("an item"),
    );
    assert!(differs.is_empty(), "{differs:?}\n{out}");
    out
}

/// The lines of `after` that are not in `before`, and the other way round.
fn changes(before: &str, after: &str) -> String {
    let count = |s: &str| {
        let mut m: BTreeMap<String, i32> = BTreeMap::new();
        for l in s.lines() {
            *m.entry(l.to_owned()).or_default() += 1;
        }
        m
    };
    let (a, b) = (count(before), count(after));
    let only = |sign: char, x: &str, m: &BTreeMap<String, i32>, o: &BTreeMap<String, i32>| {
        let mut seen: BTreeMap<&str, i32> = BTreeMap::new();
        let mut out = String::new();
        for l in x.lines() {
            let n = seen.entry(l).or_default();
            *n += 1;
            if *n > o.get(l).copied().unwrap_or(0).min(m[l]) {
                out.push_str(&format!("{sign}{l}\n"));
            }
        }
        out
    };
    only('-', before, &a, &b) + &only('+', after, &b, &a)
}

/// The patch that moves `d` by `by`, its exceptions along.
fn moved(d: &Map, by: Span) -> Option<Value> {
    let mut patch = Map::new();
    let mut new = d.clone();
    for k in ["start", "due"] {
        let Some(at) = d.get(k).and_then(Value::as_str) else {
            continue;
        };
        let at: DateTime = at.parse().ok()?;
        let at = json!(at.checked_add(by).ok()?);
        patch.insert(k.into(), at.clone());
        new.insert(k.into(), at);
    }
    let shift = SeriesMove::between(d, &new)?;
    let old = d.get("recurrenceOverrides")?.as_object()?;
    let mut now = Map::new();
    for (k, o) in old {
        let at = shift.key(k.parse().ok()?)?;
        let mut o = o.clone();
        // A due that follows from the series goes along with it.
        let due = |d: &Map, k: DateTime| -> Option<Value> {
            let time = |m: &str| d.get(m)?.as_str()?.parse::<DateTime>().ok();
            let from = time("start").or(time("due"))?;
            Some(json!(k.checked_add(from.until(time("due")?).ok()?).ok()?))
        };
        if o.get("due").is_some() && o.get("due") == due(d, k.parse().ok()?).as_ref() {
            o["due"] = due(&new, at)?;
        }
        // A time of its own that is the series' now is no difference.
        if o.get("start") == Some(&json!(at)) {
            o.as_object_mut()?.remove("start");
        }
        now.insert(at.to_string(), o);
    }
    for k in old.keys().chain(now.keys()) {
        if old.get(k) != now.get(k) {
            let v = now.get(k).cloned().unwrap_or(Value::Null);
            patch.insert(format!("recurrenceOverrides/{k}"), v);
        }
    }
    Some(Value::Object(patch))
}

/// The case of the decision: Mondays at 9:00 with one occurrence moved to
/// 14:00, one cancelled, one excluded, one renamed and one added.
fn standup() -> String {
    fixture("events/series.ics")
        .replace("20261116T100000", "20261116T140000")
        .replace("20261116T103000", "20261116T143000")
        .replace(
            "END:VEVENT\nEND:VCALENDAR",
            "X-KEEP:cancelled\nEND:VEVENT\nBEGIN:VEVENT\nUID:series-1@example.com\n\
             DTSTAMP:20261111T080000Z\n\
             RECURRENCE-ID;TZID=\"W. Europe Standard Time\":20261207T090000\nSUMMARY:Demo\n\
             DTSTART;TZID=\"W. Europe Standard Time\":20261207T090000\n\
             DTEND;TZID=\"W. Europe Standard Time\":20261207T091500\n\
             ORGANIZER:mailto:alex@example.com\nATTACH:https://example.com/demo.pdf\n\
             BEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT10M\nDESCRIPTION:Standup\nEND:VALARM\n\
             END:VEVENT\nEND:VCALENDAR",
        )
}

#[test]
fn another_time_of_day_keeps_each_exception() {
    let base = standup();
    let d = decode(&base).expect("reads");
    let out = written(&base, moved(&d, Span::new().hours(1)).expect("moves"));
    insta::assert_snapshot!(changes(&base, &out));
}

/// Mondays become Tuesdays.
#[test]
fn on_another_weekday_every_exception_goes_along() {
    let base = standup();
    let d = decode(&base).expect("reads");
    let mut patch = moved(&d, Span::new().days(1)).expect("moves");
    patch["recurrenceRules"] = json!(["FREQ=WEEKLY;COUNT=10;BYDAY=TU"]);
    let out = written(&base, patch);
    insta::assert_snapshot!(changes(&base, &out));
}

/// The Mondays from the second one on: each exception is on its day.
#[test]
fn a_later_start_leaves_the_exceptions_where_they_are() {
    let base = standup();
    let out = written(&base, json!({ "start": "2026-11-09T09:00:00" }));
    insta::assert_snapshot!(changes(&base, &out));
}

/// Two extra dates next to each other: the second has the key the first
/// one gets, and each keeps its own lines.
#[test]
fn neighbours_go_along_one_by_one() {
    let extra = |day: &str, title: &str| {
        format!(
            "BEGIN:VEVENT\nUID:series-1@example.com\nDTSTAMP:20261111T080000Z\n\
             RECURRENCE-ID;TZID=\"W. Europe Standard Time\":202611{day}T090000\n\
             SUMMARY:{title}\nX-KEEP:{title}\n\
             DTSTART;TZID=\"W. Europe Standard Time\":202611{day}T090000\n\
             DTEND;TZID=\"W. Europe Standard Time\":202611{day}T091500\nEND:VEVENT\n"
        )
    };
    let two = extra("18", "One") + &extra("19", "Two");
    let base = standup().replace("END:VCALENDAR", &format!("{two}END:VCALENDAR"));
    let d = decode(&base).expect("reads");
    let out = written(&base, moved(&d, Span::new().days(1)).expect("moves"));
    assert_eq!(contents(&base), contents(&out), "{out}");
}

#[test]
fn a_task_series_moves_with_a_completed_occurrence() {
    let base = fixture("tasks/recurring.ics");
    let d = decode(&base).expect("reads");
    let out = written(&base, moved(&d, Span::new().hours(2)).expect("moves"));
    insta::assert_snapshot!(changes(&base, &out));
}

/// 14:00 in Berlin is 8:00 in New York; the others follow the series.
#[test]
fn another_zone_keeps_the_moment_of_a_moved_occurrence() {
    let base = standup();
    let out = written(
        &base,
        json!({
            "timeZone": "America/New_York",
            "recurrenceOverrides/2026-11-16T09:00:00/start": "2026-11-16T08:00:00",
        }),
    );
    assert_eq!(out.matches("BEGIN:VTIMEZONE").count(), 1, "{out}");
    assert!(!out.contains("W. Europe"), "{out}");
    let times: Vec<&str> = out
        .lines()
        .filter(|l| l.contains(";TZID=") || l.starts_with("X-KEEP") || l.starts_with("ATTACH"))
        .collect();
    insta::assert_snapshot!(times.join("\n"));
}

#[test]
fn a_series_becomes_all_day_with_its_exceptions() {
    let base = standup();
    let d = decode(&base).expect("reads");
    let mut patch = json!({
        "start": "2026-11-02T00:00:00", "timeZone": null, "showWithoutTime": true,
        "duration": "P1D",
    });
    let p = patch.as_object_mut().expect("a patch");
    for (k, o) in d["recurrenceOverrides"].as_object().expect("overrides") {
        let mut o = o.clone();
        let own = o.as_object_mut().expect("an override");
        own.remove("start");
        own.remove("duration");
        p.insert(format!("recurrenceOverrides/{k}"), Value::Null);
        p.insert(format!("recurrenceOverrides/{}T00:00:00", &k[..10]), o);
    }
    let out = written(&base, patch);
    assert!(!out.contains("TZID"), "{out}");
    insta::assert_snapshot!(changes(&base, &out));
}

/// An occurrence the edited series does not have: a cancelled one the patch
/// drops leaves the body, one the patch does not mention refuses the edit.
#[test]
fn an_exception_without_an_occurrence_goes_only_when_named() {
    let base = standup();
    let d = decode(&base).expect("reads");
    let mut patch = moved(&d, Span::new().hours(1)).expect("moves");
    let p = patch.as_object_mut().expect("a patch");
    p.remove("recurrenceOverrides/2026-11-30T10:00:00");
    p.remove("recurrenceOverrides/2026-11-23T10:00:00");
    let out = written(&base, patch.clone());
    assert!(
        !out.contains("X-KEEP:cancelled") && !out.contains("EXDATE"),
        "{out}"
    );
    let p = patch.as_object_mut().expect("a patch");
    p.remove("recurrenceOverrides/2026-11-30T09:00:00");
    let e = encode(&base, patch).expect_err("30 November is not mentioned");
    assert_eq!(e.fields, ["start", "recurrenceOverrides"]);

    let all_day = json!({
        "start": "2026-11-02T00:00:00", "timeZone": null, "showWithoutTime": true,
        "duration": "P1D",
    });
    let e = encode(&base, all_day).expect_err("no exception is mentioned");
    assert_eq!(
        e.fields,
        [
            "start",
            "timeZone",
            "showWithoutTime",
            "recurrenceOverrides"
        ]
    );
}

/// Date lines in the forms other clients write: a list, UTC, another zone,
/// plain dates, periods with an end and with a length.
#[test]
fn date_lines_keep_their_own_form() {
    let base = fixture("events/series.ics")
        .replace(
            "EXDATE;TZID=\"W. Europe Standard Time\":20261123T090000\n",
            "EXDATE:20261123T080000Z,20261207T080000Z\nEXDATE;VALUE=DATE:20261214\n",
        )
        .replace(
            "RDATE;TZID=\"W. Europe Standard Time\":20261125T090000\n",
            "RDATE;VALUE=PERIOD:20261125T080000Z/PT1H,20261126T080000Z/20261126T083000Z\n",
        );
    let d = decode(&base).expect("reads");
    let out = written(&base, moved(&d, Span::new().days(1)).expect("moves"));
    let dates = |s: &str| -> String {
        let own = s
            .lines()
            .filter(|l| l.contains("DATE") && !l.contains("RECURRENCE"));
        own.collect::<Vec<_>>().join("\n")
    };
    insta::assert_snapshot!(dates(&out));
}

/// Mondays and Wednesdays with one Wednesday that holds what no member
/// carries.
fn twice_a_week(days: &str, changed: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iCloud//EN\r\n\
         BEGIN:VEVENT\r\nUID:s1\r\nDTSTAMP:20261001T080000Z\r\nDTSTART:20261005T070000Z\r\n\
         DTEND:20261005T073000Z\r\nRRULE:FREQ=WEEKLY;BYDAY={days}\r\nSUMMARY:Standup\r\n\
         EXDATE:20261007T070000Z\r\nEND:VEVENT\r\n\
         BEGIN:VEVENT\r\nUID:s1\r\nDTSTAMP:20261001T080000Z\r\nRECURRENCE-ID:{changed}T070000Z\r\n\
         DTSTART:{changed}T070000Z\r\nDTEND:{changed}T073000Z\r\nSUMMARY:Demo\r\n\
         X-APPLE-STRUCTURED-LOCATION;VALUE=URI;X-TITLE=Dlouha:geo:50.1,14.4\r\n\
         GEO:50.1;14.4\r\nATTACH:https://example.com/file.pdf\r\nCOMMENT:note\r\n\
         BEGIN:VALARM\r\nUID:AL-UID\r\nACTION:AUDIO\r\nTRIGGER:-PT15M\r\n\
         ATTACH;VALUE=URI:Basso\r\nX-APPLE-DEFAULT-ALARM:TRUE\r\nEND:VALARM\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// Only the rule changes: the changed occurrence is another one of it, with
/// every line it had, also where the patch renames it on the way.
#[test]
fn another_rule_keeps_each_exception() {
    for (was, now, from, to) in [
        ("MO,WE", "MO,TH", "28", "29"),
        ("MO,TU", "TU,WE", "26", "21"),
        ("MO,WE,FR", "MO,TH,FR", "28", "29"),
    ] {
        let base = twice_a_week(was, &format!("202610{from}"));
        let d = decode(&base).expect("reads");
        let k = |day: &str| format!("2026-10-{day}T07:00:00");
        let o = &d["recurrenceOverrides"][k(from).as_str()];
        let mut patch = json!({
            "recurrenceRules": [format!("FREQ=WEEKLY;BYDAY={now}")],
            format!("recurrenceOverrides/{}", k("07")): null,
            format!("recurrenceOverrides/{}", k("08")): { "excluded": true },
            format!("recurrenceOverrides/{}", k(from)): null,
            format!("recurrenceOverrides/{}", k(to)): o,
        });
        let out = written(&base, patch.clone());
        assert_eq!(
            contents(&base)[1],
            contents(&out)[1],
            "{was} to {now}\n{out}"
        );
        assert!(out.contains(&format!("RECURRENCE-ID:202610{to}T070000Z")));
        assert!(out.contains("EXDATE:20261008T070000Z"), "{out}");

        patch[format!("recurrenceOverrides/{}", k(to))]["title"] = json!("Review");
        let out = written(&base, patch);
        let renamed = contents(&base)[1].replace("SUMMARY:Demo", "SUMMARY:Review");
        assert_eq!(renamed, contents(&out)[1], "{was} to {now}\n{out}");
    }
}

/// Every component of `body` is cancelled in `out` with each line it had, but
/// one with a status of its own, which stays as it is. The overrides of `out`
/// that do not read as excluded.
fn cancelled(body: &str, out: &str) -> Vec<Value> {
    let strip = |c: String| -> Vec<String> {
        let lines = c.lines().filter(|l| !l.starts_with("STATUS"));
        lines.map(str::to_owned).collect()
    };
    let (was, now) = (contents(body), contents(out));
    assert_eq!(was.len(), now.len(), "a component is gone\n{out}");
    for (was, now) in was.into_iter().zip(now) {
        assert!(
            now.contains("STATUS:CANCELLED") || was == now,
            "{now}\n{out}"
        );
        assert_eq!(strip(was), strip(now), "{out}");
    }
    let now = decode(out).expect("reads");
    let all = now["recurrenceOverrides"].as_object().expect("overrides");
    let excluded = json!({ "excluded": true });
    all.values().filter(|o| **o != excluded).cloned().collect()
}

/// A series with an occurrence that differs only in lines no member carries.
fn attached() -> String {
    let own = |c: &str| c.replace("SUMMARY:Demo", "SUMMARY:Standup");
    let body = own(&twice_a_week("MO,TU", "20261027"));
    let (head, rest) = body.split_once("BEGIN:VALARM").expect("an alarm");
    let (_, tail) = rest.split_once("END:VALARM\r\n").expect("its end");
    format!("{head}{tail}")
}

/// A whole series can always be cancelled: each exception is cancelled in its
/// own component, which keeps every other line, and reads as excluded.
#[test]
fn a_cancelled_series_cancels_each_exception_in_its_component() {
    let body = attached();
    let d = decode(&body).expect("reads");
    let at = "2026-10-27T07:00:00";
    assert_eq!(d["recurrenceOverrides"][at], json!({}));
    let out = encode(&body, json!({ "status": "cancelled" })).expect("written");
    assert!(cancelled(&body, &out).is_empty());

    // Also where the series moves in the same edit, or the occurrence changes.
    let patch = json!({
        "status": "cancelled",
        "start": "2026-10-05T08:00:00",
        "recurrenceOverrides": {
            "2026-10-07T08:00:00": { "excluded": true },
            "2026-10-27T08:00:00": {},
        },
    });
    let out = encode(&body, patch).expect("written");
    assert!(cancelled(&body, &out).is_empty());
    assert!(out.contains("RECURRENCE-ID:20261027T080000Z"), "{out}");
    let title = format!("recurrenceOverrides/{at}/title");
    let out = encode(&body, json!({ "status": "cancelled", title: "Demo" }));
    assert!(cancelled(&body, &out.expect("written")).is_empty());
}

/// The law over every real series: cancelled, alone and with a move by a day.
#[test]
fn every_real_series_can_be_cancelled() {
    for (name, body) in &series() {
        let member = if is_task(body) { "progress" } else { "status" };
        let d = decode(body).expect("reads");
        let mut patches = vec![json!({ member: "cancelled" })];
        if let Some(mut p) = moved(&d, Span::new().days(1)) {
            p[member] = json!("cancelled");
            patches.push(p);
        }
        for patch in patches {
            let out =
                encode(body, patch.clone()).unwrap_or_else(|e| panic!("{name} {patch}: {e:?}"));
            let left = cancelled(body, &out);
            // An added date is a line of the series, at most with a length.
            let own = |o: &Value| {
                let mut members = o.as_object().expect("an override").keys();
                o.get(member).is_some() || members.all(|m| m == "duration")
            };
            assert!(left.iter().all(own), "{name}: {left:?}\n{out}");
        }
    }
}

/// Every series of the fixtures and of the corpus with exceptions.
fn series() -> Vec<(String, String)> {
    let root = env!("CARGO_MANIFEST_DIR");
    let mut out = vec![("standup".to_owned(), standup())];
    for dir in [
        "tests/fixtures/events",
        "tests/fixtures/tasks",
        "../../spikes/calcard-fidelity/corpus/synth",
        "../../spikes/calcard-fidelity/corpus/musubi",
    ] {
        let dir = std::fs::read_dir(format!("{root}/{dir}")).expect("a corpus");
        for f in dir {
            let path = f.expect("an entry").path();
            if path.extension().is_none_or(|e| e != "ics") {
                continue;
            }
            let bytes = std::fs::read(&path).expect("a body");
            let body = String::from_utf8_lossy(&bytes).into_owned();
            let excepted = decode(&body).is_some_and(|d| {
                let o = d.get("recurrenceOverrides").and_then(Value::as_object);
                d.contains_key("recurrenceRules") && o.is_some_and(|o| !o.is_empty())
            });
            if excepted {
                out.push((path.display().to_string(), body));
            }
        }
    }
    out
}

/// The components of the item, each without the lines that hold a time.
fn contents(body: &str) -> Vec<String> {
    let timed = [
        "DTSTART",
        "DTEND",
        "DUE",
        "DURATION",
        "RECURRENCE-ID",
        "EXDATE",
        "RDATE",
    ];
    let body = body.replace("\r\n", "\n").replace("\n ", "");
    let kind = if is_task(&body) { "VTODO" } else { "VEVENT" };
    let (begin, end) = (format!("BEGIN:{kind}\n"), format!("END:{kind}\n"));
    let comps = body.split(&begin).skip(1);
    let own = comps.filter_map(|c| c.split(&end).next());
    let content = |c: &str| {
        let lines = c.lines().filter(|l| {
            let name = l.split([':', ';']).next().unwrap_or_default();
            !timed.contains(&name)
        });
        lines.collect::<Vec<_>>().join("\n")
    };
    own.map(content).collect()
}

/// The law: every real series with exceptions moves by an hour, a day and
/// two days, reads back as the patched item, and no component loses or changes a
/// line that is not a time.
#[test]
fn every_real_series_moves_with_its_exceptions() {
    let all = series();
    assert!(all.len() >= 5, "{} series", all.len());
    let mut refused = Vec::new();
    for (name, body) in &all {
        let d = decode(body).expect("reads");
        let all_day = d.get("showWithoutTime") == Some(&json!(true));
        let hour = Span::new().hours(1);
        for by in [hour, Span::new().days(1), Span::new().days(2)] {
            if all_day && by.fieldwise() == hour.fieldwise() {
                continue;
            }
            let Some(patch) = moved(&d, by) else {
                refused.push(format!("{name} {by}: no move"));
                continue;
            };
            match encode(body, patch.clone()) {
                Err(e) => refused.push(format!("{name} {by}: {e:?}")),
                Ok(_) => {
                    let out = written(body, patch);
                    assert_eq!(contents(body), contents(&out), "{name} {by}\n{out}");
                }
            }
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}

/// The untouched law of an exception that gets another key and nothing else:
/// in every real series each one in turn goes to a later occurrence with an
/// edit of the rule alone, and all components keep each line that is not a
/// time.
#[test]
fn every_real_exception_goes_to_another_occurrence_whole() {
    let mut went = 0;
    for (name, body) in &series() {
        let d = decode(body).expect("reads");
        let all = d["recurrenceOverrides"].as_object().expect("overrides");
        let mut rules = d["recurrenceRules"].clone();
        rules[0] = json!(format!("{};WKST=SU", rules[0].as_str().expect("a rule")));
        if d["recurrenceRules"][0]
            .as_str()
            .is_some_and(|r| r.contains("WKST"))
        {
            rules = json!(["FREQ=DAILY"]);
        }
        for (k, o) in all {
            let at: DateTime = k.parse().expect("a time");
            let to = (1..).map(|n| at + Span::new().days(n));
            let mut to = to.filter(|t| !all.contains_key(&t.to_string()));
            let to = to.next().expect("a free day");
            let mut patch = json!({ "recurrenceRules": rules });
            patch[format!("recurrenceOverrides/{k}")] = Value::Null;
            patch[format!("recurrenceOverrides/{to}")] = o.clone();
            let out = written(body, patch);
            let but_rule = |body: &str| -> Vec<String> {
                let body = body.replace("\r\n", "\n").replace("\n ", "");
                let lines = body.lines().filter(|l| !l.starts_with("RRULE"));
                contents(&lines.map(|l| format!("{l}\n")).collect::<String>())
            };
            assert_eq!(but_rule(body), but_rule(&out), "{name} {k}\n{out}");
            went += 1;
        }
    }
    assert!(went >= 8, "{went} exceptions");
}
