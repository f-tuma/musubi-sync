//! Accept checks an edit of a series without the exceptions it does not
//! concern (`Codecs::excerpt`). On random series it answers what the check of
//! the whole does, and the provider gets the same body.

use std::cell::RefCell;
use std::collections::BTreeMap;

use jiff::ToSpan;
use jiff::civil::{DateTime, date};
use jiff::tz::TimeZone;
use musubi_engine::Codecs;
use musubi_model::Raw;
use musubi_model::patch::Map;
use proptest::collection::{btree_map, vec};
use proptest::prelude::{Just, Strategy, any};
use proptest::sample::select;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestRunner};
use proptest::{option, prop_assert_eq, prop_oneof};
use serde_json::{Value, json};

use crate::shapes::{self, Shape};
use crate::world::{World, codecs};

const OVERRIDES: &str = "recurrenceOverrides";

/// The first and the last zone of the world: a time in one can be two days
/// later in the other.
const ENDS: [&str; 2] = ["Pacific/Kiritimati", "Etc/GMT+12"];

/// How a series says its times.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Times {
    Days,
    Floating,
    In(&'static str),
}

#[derive(Debug, Clone, Copy)]
enum What {
    Excluded,
    Added,
    /// Moved by so many hours.
    Changed(i8),
}

#[derive(Debug, Clone)]
struct Exception {
    what: What,
    guest: bool,
    /// The zone its date is written in, if not in that of its series.
    said: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Series {
    times: Times,
    hour: i8,
    count: Option<u8>,
    guests: bool,
    /// By the days from the start.
    exceptions: BTreeMap<u8, Exception>,
}

/// An edit of the exception that `at` chooses.
#[derive(Debug, Clone)]
struct Edit {
    /// Of the exceptions there are, or a day that may have none.
    of: Result<u8, u8>,
    value: Value,
    /// Sent in the whole document and not alone.
    whole: bool,
}

fn zones() -> impl Strategy<Value = &'static str> {
    let usual = vec!["Europe/Prague", "America/New_York", "UTC"];
    prop_oneof![select(usual), select(ENDS.to_vec())]
}

fn series(google: bool) -> impl Strategy<Value = Series> {
    // Google has no floating times, and keeps a changed occurrence as an
    // event of its own.
    let times = match google {
        true => prop_oneof![1 => Just(Times::Days), 4 => zones().prop_map(Times::In)].boxed(),
        false => prop_oneof![
            1 => Just(Times::Days),
            1 => Just(Times::Floating),
            5 => zones().prop_map(Times::In),
        ]
        .boxed(),
    };
    let own = prop_oneof![Just(What::Excluded), Just(What::Added)];
    let what = match google {
        true => own.boxed(),
        false => prop_oneof![2 => own, 1 => (-30i8..30).prop_map(What::Changed)].boxed(),
    };
    let exception = (what, any::<bool>(), option::of(zones()));
    let exception = exception.prop_map(|(what, guest, said)| Exception { what, guest, said });
    let hour = select(vec![1i8, 10, 23]);
    let exceptions = btree_map(1u8..30, exception, 0..7);
    let all = (times, hour, option::of(10u8..40), any::<bool>(), exceptions);
    all.prop_map(|(times, hour, count, guests, exceptions)| Series {
        times,
        hour,
        count,
        guests,
        exceptions,
    })
}

fn edit() -> impl Strategy<Value = Edit> {
    let guest = json!({ "email": "carl@x.test", "roles": { "attendee": true } });
    let value = select(vec![
        Value::Null,
        json!({}),
        json!({ "excluded": true }),
        json!({ "excluded": false }),
        json!({ "title": "Other" }),
        json!({ "title": "Other", "status": "cancelled" }),
        // Where another may be.
        json!({ "start": "2026-03-12T10:00:00" }),
        json!({ "duration": "PT2H" }),
        json!({ "timeZone": "Asia/Tokyo" }),
        json!({ "showWithoutTime": true }),
        json!({ "participants": { "c": guest } }),
    ]);
    let of = prop_oneof![2 => any::<u8>().prop_map(Ok), 1 => (1u8..35).prop_map(Err)];
    (of, value, any::<bool>()).prop_map(|(of, value, whole)| Edit { of, value, whole })
}

fn zone(name: &str) -> TimeZone {
    TimeZone::get(name).expect("a zone")
}

impl Series {
    fn nth(&self, day: u8) -> DateTime {
        date(2026, 3, 2).at(self.hour, 0, 0, 0) + i64::from(day).days()
    }

    /// The parameters and value of an iCalendar property with the time `t` of
    /// the series, written in the zone `said`.
    fn property(&self, t: DateTime, said: Option<&str>) -> String {
        let (t, name) = match (self.times, said) {
            (Times::Days, _) => return t.strftime(";VALUE=DATE:%Y%m%d").to_string(),
            (Times::Floating, _) => return t.strftime(":%Y%m%dT%H%M%S").to_string(),
            (Times::In(own), None) => (t, own),
            (Times::In(own), Some(said)) => {
                let t = t.to_zoned(zone(own)).expect("a time");
                (t.with_time_zone(zone(said)).datetime(), said)
            }
        };
        let t = t.strftime("%Y%m%dT%H%M%S");
        match name {
            "UTC" => format!(":{t}Z"),
            name => format!(";TZID={name}:{t}"),
        }
    }

    fn rule(&self) -> String {
        let count = self.count.map(|c| format!(";COUNT={c}"));
        format!("RRULE:FREQ=DAILY{}", count.unwrap_or_default())
    }

    /// The lines of its excluded and added occurrences.
    fn dates(&self) -> Vec<String> {
        let line = |(day, e): (&u8, &Exception)| {
            let t = self.nth(*day);
            match e.what {
                What::Excluded => Some(format!("EXDATE{}", self.property(t, e.said))),
                // Beside the occurrence of the day.
                What::Added if self.times != Times::Days => {
                    Some(format!("RDATE{}", self.property(t + 30.minutes(), e.said)))
                }
                What::Added => Some(format!("RDATE{}", self.property(t, e.said))),
                What::Changed(_) => None,
            }
        };
        self.exceptions.iter().filter_map(line).collect()
    }

    fn ical(&self) -> String {
        let guests =
            |who: &str| format!("ORGANIZER:mailto:boss@x.test\r\nATTENDEE:mailto:{who}@x.test\r\n");
        let event = |t: DateTime, own: &str, guest: Option<&str>| {
            let length = match self.times {
                Times::Days => "",
                _ => "DURATION:PT1H\r\n",
            };
            format!(
                "BEGIN:VEVENT\r\nUID:s\r\nDTSTAMP:20260101T000000Z\r\nDTSTART{}\r\n\
                 {length}{own}\r\n{}END:VEVENT\r\n",
                self.property(t, None),
                guest.map(guests).unwrap_or_default()
            )
        };
        let mut own = vec!["SUMMARY:Standup".to_owned(), self.rule()];
        own.extend(self.dates());
        let master = event(self.nth(0), &own.join("\r\n"), self.guests.then_some("ann"));
        let changed = self.exceptions.iter().filter_map(|(day, e)| {
            let What::Changed(hours) = e.what else {
                return None;
            };
            let t = self.nth(*day);
            let id = self.property(t, e.said);
            let own = format!("SUMMARY:Changed {day}\r\nRECURRENCE-ID{id}");
            let moved = t + i64::from(hours).hours();
            Some(event(moved, &own, e.guest.then_some("bob")))
        });
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\n{master}{}END:VCALENDAR\r\n",
            changed.collect::<String>()
        )
    }

    fn google(&self) -> String {
        let (start, end) = match self.times {
            Times::In(name) => {
                let start = self.nth(0).to_zoned(zone(name)).expect("a time");
                let time = |t: &jiff::Zoned| json!({ "dateTime": t.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(), "timeZone": name });
                (time(&start), time(&(&start + 1.hour())))
            }
            _ => (
                json!({ "date": self.nth(0).date() }),
                json!({ "date": self.nth(1).date() }),
            ),
        };
        let mut lines = vec![self.rule()];
        lines.extend(self.dates());
        let mut body = json!({
            "id": "s", "iCalUID": "s@google.com", "status": "confirmed", "summary": "Standup",
            "start": start, "end": end, "recurrence": lines,
        });
        if self.guests {
            body["organizer"] = json!({ "email": "boss@x.test" });
            body["attendees"] = json!([{ "email": "ann@x.test", "responseStatus": "accepted" }]);
        }
        body.to_string()
    }

    /// The series as the provider of `like` has it.
    fn shape(&self, like: &Shape) -> Shape {
        let body = match is_google(like) {
            true => self.google(),
            false => self.ical(),
        };
        let raw = Raw {
            media_type: like.raw.media_type,
            body: body.into_bytes(),
        };
        let doc = (like.read)(&raw).expect("a series");
        Shape {
            name: "a random series".into(),
            raw,
            doc,
            ..*like
        }
    }

    fn patch(&self, doc: &Map, edit: &Edit) -> Map {
        let keys = exceptions(doc);
        let key = match edit.of {
            Ok(n) if !keys.is_empty() => keys.keys().nth(usize::from(n) % keys.len()).cloned(),
            Ok(day) | Err(day) if self.times == Times::Days => {
                Some(self.nth(day % 35).date().at(0, 0, 0, 0).to_string())
            }
            Ok(day) | Err(day) => Some(self.nth(day % 35).to_string()),
        };
        let key = key.expect("one of the keys");
        if !edit.whole {
            return Map::from_iter([(format!("{OVERRIDES}/{key}"), edit.value.clone())]);
        }
        let mut all = keys;
        match &edit.value {
            Value::Null => all.remove(&key),
            v => all.insert(key, v.clone()),
        };
        let mut whole = doc.clone();
        whole.insert(OVERRIDES.into(), Value::Object(all));
        whole
    }
}

fn is_google(s: &Shape) -> bool {
    s.provider.starts_with("Google")
}

fn exceptions(doc: &Map) -> Map {
    let all = doc.get(OVERRIDES).and_then(Value::as_object);
    all.cloned().unwrap_or_default()
}

/// `test` of `cases` series of each provider and what `with` has beside them.
fn of_each<T: std::fmt::Debug>(
    cases: u32,
    with: impl Fn() -> proptest::strategy::BoxedStrategy<T>,
    test: impl Fn(&Series, &Shape, T) -> Result<(), TestCaseError>,
) {
    let all = shapes::all();
    for provider in ["iCalendar event", "Google Calendar"] {
        let like = all.iter().find(|s| s.provider == provider);
        let like = like.expect("a shape of the provider");
        // The same cases each time, for a gate does not depend on luck;
        // `PROPTEST_RNG_SEED` asks for others.
        let rng_seed = match Config::default().rng_seed {
            RngSeed::Random => RngSeed::Fixed(5),
            given => given,
        };
        let config = Config {
            cases,
            rng_seed,
            failure_persistence: None,
            ..Config::default()
        };
        let case = (series(is_google(like)), with());
        let r = TestRunner::new(config).run(&case, |(s, t)| test(&s, &s.shape(like), t));
        if let Err(e) = r {
            panic!("{provider}: {e}");
        }
    }
}

/// The answers of a node with `codecs` to `edits` of `s`, none delivered
/// before the last is accepted, and what the provider then has.
fn answers(s: &Shape, codecs: Codecs, edits: &[Map]) -> (Vec<String>, usize) {
    let mut w = World::with(s, codecs);
    let (mut told, mut last, mut taken) = (Vec::new(), None, 0);
    for edit in edits {
        let over = last
            .as_ref()
            .and_then(|a: &musubi_engine::Acceptance| a.rev);
        match w.accept(s, edit, over) {
            Ok(Ok(accepted)) => {
                told.push("accepted".to_owned());
                last = Some(accepted);
                taken += 1;
            }
            other => told.push(format!("{:?}", other.map(|a| a.map(|_| ())))),
        }
    }
    if let Some(last) = last {
        told.push(match w.deliver(s, &last) {
            Ok(there) => {
                let body = String::from_utf8_lossy(&there.shape.raw.body).into_owned();
                format!("{} {body}", there.want)
            }
            Err(e) => e,
        });
    }
    (told, taken)
}

#[test]
fn the_short_check_answers_what_the_whole_one_does() {
    // The edits that were taken, refused and taken over a waiting one.
    let seen = RefCell::new([0; 3]);
    of_each(
        32,
        || vec(edit(), 1..4).boxed(),
        |series, s, edits| {
            let edits: Vec<Map> = edits.iter().map(|e| series.patch(&s.doc, e)).collect();
            let node = codecs(is_google(s));
            let whole = Codecs {
                excerpt: None,
                ..node
            };
            let (want, _) = answers(s, whole, &edits);
            let (got, taken) = answers(s, node, &edits);
            let mut seen = seen.borrow_mut();
            seen[0] += taken;
            seen[1] += edits.len() - taken;
            seen[2] += taken.saturating_sub(1);
            let raw = String::from_utf8_lossy(&s.raw.body);
            prop_assert_eq!(got, want, "{:?} of {}", edits, raw);
            Ok(())
        },
    );
    let seen = seen.into_inner();
    println!("{seen:?}");
    assert!(
        seen.iter().all(|n| *n > 10),
        "the cases prove nothing: {seen:?}"
    );
}

/// Whatever zone the provider writes the date of an exception in, the excerpt
/// of its time has it, and as the whole does.
#[test]
fn an_excerpt_reads_an_exception_as_the_whole_does() {
    // The exceptions, and those written two days from their time.
    let seen = RefCell::new([0; 2]);
    of_each(
        512,
        || Just(()).boxed(),
        |series, s, ()| {
            let excerpt = codecs(is_google(s)).excerpt.expect("an excerpt");
            for (key, want) in exceptions(&s.doc) {
                let at = [key.parse().expect("a time")].into();
                let raw = excerpt(&s.raw, &at).expect("a series");
                let got = exceptions(&(s.read)(&raw).expect("a series"));
                let body = String::from_utf8_lossy(&s.raw.body);
                prop_assert_eq!(got.get(&key), Some(&want), "{} of {}", key, body);
                seen.borrow_mut()[0] += 1;
            }
            let far = series.exceptions.iter().filter(|(day, e)| {
                let (Times::In(own), Some(said)) = (series.times, e.said) else {
                    return false;
                };
                let t = series.nth(**day);
                let there = t.to_zoned(zone(own)).expect("a time");
                let there = there.with_time_zone(zone(said)).date();
                (there - t.date()).get_days().abs() == 2
            });
            seen.borrow_mut()[1] += far.count();
            Ok(())
        },
    );
    let seen = seen.into_inner();
    println!("{seen:?}");
    assert!(
        seen.iter().all(|n| *n > 10),
        "the cases prove nothing: {seen:?}"
    );
}
