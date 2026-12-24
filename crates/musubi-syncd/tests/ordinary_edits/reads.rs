//! What accept reads of a series does not grow with the exceptions an edit
//! does not name: the exceptions its codec decodes, projects and encodes are
//! counted.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use jiff::ToSpan;
use jiff::civil::{DateTime, date};
use musubi_engine::{Codecs, DecodeFn, WriteFn};
use musubi_google::GoogleCodec;
use musubi_ical::IcalCodec;
use musubi_model::patch::Map;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::write::{CodecWrite, EventPatch, Unsupported};
use musubi_model::{CalendarEvent, Event, Raw};
use serde_json::{Value, json};

use crate::shapes::{self, Shape};
use crate::world::{World, codecs};

/// The exceptions the codecs of [`counting`] were given or gave.
static READ: AtomicUsize = AtomicUsize::new(0);

const OVERRIDES: &str = "recurrenceOverrides";

fn count(doc: &Value) {
    let all = doc.get(OVERRIDES).and_then(Value::as_object);
    READ.fetch_add(all.map_or(0, |o| o.len()), SeqCst);
}

fn decode<C: Codec<Event>>(raw: &Raw) -> Decoded<CalendarEvent> {
    let decoded = C::decode(raw);
    if let Decoded::Canonical(e) = &decoded {
        count(&serde_json::to_value(e).expect("JSON"));
    }
    decoded
}

fn encode<C: CodecWrite<Event>>(raw: Option<&Raw>, patch: &Map) -> Result<Raw, Unsupported> {
    let one = |k: &&String| k.starts_with("recurrenceOverrides/");
    READ.fetch_add(patch.keys().filter(one).count(), SeqCst);
    count(&Value::Object(patch.clone()));
    C::encode(raw, &EventPatch(patch.clone()))
}

fn project<C: CodecWrite<Event>>(doc: &Value) -> Option<Value> {
    count(doc);
    (WriteFn::of::<Event, C>().project)(doc)
}

/// The codecs of the node, that of events counting.
fn counting(google: bool) -> Codecs {
    fn with<C: CodecWrite<Event>>(node: Codecs) -> Codecs {
        Codecs {
            event: Some(DecodeFn {
                mapping_version: C::MAPPING_VERSION,
                decode: decode::<C>,
            }),
            event_write: Some(WriteFn {
                encode: encode::<C>,
                project: project::<C>,
            }),
            ..node
        }
    }
    match google {
        true => with::<GoogleCodec>(codecs(true)),
        false => with::<IcalCodec>(codecs(false)),
    }
}

/// The `n`th exception, five days after the one before it.
fn nth(n: usize) -> DateTime {
    let days = i64::try_from(n).expect("a few") * 5;
    date(2026, 3, 2).at(10, 0, 0, 0) + days.days()
}

/// A daily series with `n` exceptions: excluded ones and, where they are in
/// the series' own body, changed ones by turns.
fn series(like: &Shape, n: usize) -> Shape {
    let at = |i: usize| nth(i).strftime("%Y%m%dT%H%M%S").to_string();
    let body = match like.provider {
        "Google Calendar" => {
            let out = |i| format!("EXDATE;TZID=Europe/Prague:{}", at(i));
            let rule = "RRULE:FREQ=DAILY".to_owned();
            let lines: Vec<String> = std::iter::once(rule).chain((1..=n).map(out)).collect();
            let time = |t: &str| json!({ "dateTime": t, "timeZone": "Europe/Prague" });
            let body = json!({
                "id": "s", "iCalUID": "s@google.com", "status": "confirmed", "summary": "Standup",
                "start": time("2026-03-02T10:00:00+01:00"),
                "end": time("2026-03-02T11:00:00+01:00"),
                "recurrence": lines,
            });
            body.to_string()
        }
        _ => {
            let event = |own: &str| {
                format!(
                    "BEGIN:VEVENT\r\nUID:s\r\nDTSTAMP:20260101T000000Z\r\n{own}\
                     DURATION:PT1H\r\nEND:VEVENT\r\n"
                )
            };
            let (even, odd): (Vec<_>, Vec<_>) = (1..=n).partition(|i| i % 2 == 0);
            let out = |i: usize| format!("EXDATE:{}\r\n", at(i));
            let changed = |i: usize| {
                let t = at(i);
                event(&format!(
                    "RECURRENCE-ID:{t}\r\nDTSTART:{t}\r\nSUMMARY:Changed {i}\r\n"
                ))
            };
            let out: String = even.into_iter().map(out).collect();
            let master = format!(
                "DTSTART:{}\r\nRRULE:FREQ=DAILY\r\nSUMMARY:Standup\r\n{out}",
                at(0)
            );
            let changed: String = odd.into_iter().map(changed).collect();
            format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\n{}{changed}\
                 END:VCALENDAR\r\n",
                event(&master)
            )
        }
    };
    let raw = Raw {
        media_type: like.raw.media_type,
        body: body.into_bytes(),
    };
    let doc = (like.read)(&raw).expect("a series");
    assert_eq!(doc[OVERRIDES].as_object().map(Map::len), Some(n));
    Shape {
        name: format!("{n} exceptions"),
        raw,
        doc,
        ..*like
    }
}

/// Edits of one exception of `s`, as pointers and as a client that sends the
/// whole document has them.
fn edits(s: &Shape) -> Vec<(&'static str, Map)> {
    let (new, old) = (nth(1) + 1.day(), nth(2));
    let pointer = |at: DateTime, v: Value| Map::from_iter([(format!("{OVERRIDES}/{at}"), v)]);
    let mut whole = s.doc.clone();
    whole[OVERRIDES][new.to_string()] = json!({ "excluded": true });
    vec![
        ("exclude", pointer(new, json!({ "excluded": true }))),
        ("change", pointer(new, json!({ "title": "Other" }))),
        ("restore", pointer(old, Value::Null)),
        ("exclude in the whole", whole),
        ("title", Map::from_iter([("title".into(), json!("Other"))])),
    ]
}

#[test]
fn accept_reads_no_more_of_a_series_with_more_exceptions() {
    let all = shapes::all();
    for provider in ["iCalendar event", "Google Calendar"] {
        let like = all.iter().find(|s| s.provider == provider);
        let like = like.expect("a shape of the provider");
        let read = |n: usize| -> Vec<(&str, usize)> {
            let s = series(like, n);
            let one = |(name, edit): (&'static str, Map)| {
                let mut w = World::with(&s, counting(provider.starts_with("Google")));
                w.has(&s).expect("the series is synced");
                READ.store(0, SeqCst);
                let taken = w.accept(&s, &edit, None).expect("an answer");
                assert!(taken.is_ok(), "{provider}, {name}: {:?}", taken.err());
                (name, READ.load(SeqCst))
            };
            edits(&s).into_iter().map(one).collect()
        };
        let (few, many) = (read(4), read(60));
        println!("{provider}: {few:?} of 4, {many:?} of 60");
        assert_eq!(few, many, "{provider}");
        let named = |(name, read): &(&str, usize)| (*name == "title") == (*read == 0);
        assert!(few.iter().all(named), "{provider}: {few:?}");
    }
}
