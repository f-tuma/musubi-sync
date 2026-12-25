//! The VTIMEZONE a create writes covers every occurrence of the series, as
//! `musubi-recurrence` expands it: the codec bounds a series from its rule
//! text alone, and a bound before the last occurrence would leave that
//! occurrence at a wrong offset in a zone without yearly rules. Moved
//! exceptions and added dates (RDATE) count wherever they lie; an open
//! series is covered for 30 years from its start, and past them as far as
//! the VTIMEZONE's yearly rules reach.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use musubi_ical::IcalCodec;
use musubi_model::Event;
use musubi_model::write::{CodecWrite, EventPatch};
use musubi_recurrence::{Moment, Override, Series, expand};
use proptest::prelude::*;
use serde_json::{Value, json};
use support::zone_offsets;

mod support;

/// Zones with yearly rules, and zones whose tzdb rule the VTIMEZONE cannot
/// carry (it lists their transitions up to the series' end).
const ZONES: &[&str] = &[
    "Europe/Berlin",
    "Australia/Sydney",
    "Africa/Cairo",
    "America/Santiago",
    "America/Nuuk",
    "Africa/Casablanca",
];

/// Rule parts besides FREQ, INTERVAL and the bound, per FREQ.
fn by_part(freq: &'static str) -> BoxedStrategy<&'static str> {
    let parts: &[&'static str] = match freq {
        "DAILY" => &["", ";BYMONTH=1,7", ";BYDAY=SA,SU"],
        "WEEKLY" => &["", ";BYDAY=MO,WE,FR", ";BYDAY=SU;WKST=MO"],
        "MONTHLY" => &[
            "",
            ";BYMONTHDAY=31",
            ";BYDAY=-1SU",
            ";BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
        ],
        _ => &["", ";BYMONTH=2;BYMONTHDAY=29", ";BYMONTH=3;BYDAY=1MO"],
    };
    prop::sample::select(parts).boxed()
}

#[derive(Debug, Clone)]
struct Case {
    zone: &'static str,
    start: DateTime,
    rule: String,
    /// Days after the start: the first occurrence moved there.
    moved: Option<i64>,
    /// Days after the start: a date added there.
    added: Option<i64>,
}

fn case() -> impl Strategy<Value = Case> {
    let freq = prop::sample::select(&["DAILY", "WEEKLY", "MONTHLY", "YEARLY"][..]);
    let bound = prop_oneof![
        Just(None),
        (1u32..120).prop_map(|n| Some(format!(";COUNT={n}"))),
        (1i64..18_000).prop_map(|d| Some(format!("+{d}"))),
    ];
    (
        prop::sample::select(ZONES),
        (2026i16..2033, 1i8..13, 1i8..32, 8i8..21),
        freq.prop_flat_map(|f| (Just(f), 1u32..4, by_part(f))),
        bound,
        prop::option::of(1i64..20_000),
        prop::option::of(1i64..20_000),
    )
        .prop_map(
            |(zone, (y, m, d, h), (freq, interval, by), bound, moved, added)| {
                let day = Date::new(y, m, 1).expect("date");
                let start = day
                    .with()
                    .day(d.min(day.days_in_month()))
                    .build()
                    .expect("date")
                    .at(h, 0, 0, 0);
                let bound = match bound {
                    Some(b) if b.starts_with('+') => {
                        let days: i64 = b[1..].parse().expect("days");
                        let tz = TimeZone::get(zone).expect("tzdb");
                        let until = start
                            .checked_add(days.days())
                            .expect("until")
                            .to_zoned(tz)
                            .expect("zoned")
                            .timestamp()
                            .strftime("%Y%m%dT%H%M%SZ");
                        format!(";UNTIL={until}")
                    }
                    other => other.unwrap_or_default(),
                };
                Case {
                    zone,
                    start,
                    rule: format!("FREQ={freq};INTERVAL={interval}{by}{bound}"),
                    moved,
                    added,
                }
            },
        )
}

/// A local time `days` after `from`, off the rule's times of day.
fn off_rule(from: DateTime, days: i64, minutes: i64) -> DateTime {
    from.checked_add(days.days().minutes(minutes))
        .expect("time")
}

fn check(c: &Case) -> Result<(), TestCaseError> {
    let tz = TimeZone::get(c.zone).expect("tzdb");
    let moved = c.moved.map(|d| off_rule(c.start, d, 17));
    let added = c.added.map(|d| off_rule(c.start, d, 30));
    let mut overrides = serde_json::Map::new();
    if let Some(m) = moved {
        overrides.insert(c.start.to_string(), json!({"start": m.to_string()}));
    }
    if let Some(a) = added {
        overrides.insert(a.to_string(), json!({}));
    }
    let item = json!({
        "uid": "reach@example.com",
        "start": c.start.to_string(),
        "timeZone": c.zone,
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
        "recurrenceRules": [c.rule],
        "recurrenceOverrides": overrides,
    });
    let Value::Object(item) = item else {
        unreachable!("an object")
    };
    let out = <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(item))
        .map_err(|e| TestCaseError::fail(format!("{c:?}: refused: {e:?}")))?;
    let text = String::from_utf8(out.body).expect("utf-8");
    let ours = zone_offsets(&text, c.zone);
    let series = Series {
        start: c.start,
        zone: Some(tz.clone()),
        duration: 1.hour(),
        rules: vec![c.rule.clone()],
        exrules: Vec::new(),
        rdates: added.map(Moment::Local).into_iter().collect(),
        exdates: Vec::new(),
        overrides: moved
            .map(|m| Override {
                recurrence_id: Moment::Local(c.start),
                start: Moment::Local(m),
                duration: None,
                this_and_future: false,
            })
            .into_iter()
            .collect(),
    };
    let from = tz.to_timestamp(c.start).expect("start") - jiff::SignedDuration::from_hours(48);
    let to: Timestamp = "2100-01-01T00:00:00Z".parse().expect("window");
    let instances = expand(&series, from..to, 100_000).expect("expands");
    let horizon = tz
        .to_timestamp(c.start.checked_add(30.years()).expect("horizon"))
        .expect("horizon");
    let vtimezone = &text[..text.find("END:VTIMEZONE").expect("a VTIMEZONE")];
    let yearly = vtimezone.contains("RRULE:FREQ=YEARLY");
    let placed: Vec<Timestamp> = moved
        .into_iter()
        .chain(added)
        .map(|d| tz.to_timestamp(d).expect("placed"))
        .collect();
    for i in instances {
        let named = placed.contains(&i.start);
        for t in [i.start, i.end] {
            if t <= horizon || yearly || named {
                prop_assert_eq!(ours(t), tz.to_offset(t), "{:?} at {}: {}", c, t, text);
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_occurrence_has_its_tzdb_offset(c in case()) {
        check(&c)?;
    }
}

fn created(zone: &str, start: &str) -> String {
    let item = json!({
        "uid": "open@example.com",
        "start": start,
        "timeZone": zone,
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
        "recurrenceRules": ["FREQ=WEEKLY"],
    });
    let Value::Object(item) = item else {
        unreachable!("an object")
    };
    let out = <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(item)).expect("created");
    String::from_utf8(out.body).expect("utf-8")
}

/// Past the 30 years an open series is covered for, its VTIMEZONE's last
/// yearly rules give the offset where the zone has such rules. Where it
/// has none (Cairo's transitions at 24:00 have no RRULE form here), the
/// VTIMEZONE ends in the offset of its last listed transition: a reader
/// that takes the VTIMEZONE over its own zone data shows summer occurrences
/// after that an hour off, until an edit writes the VTIMEZONE anew from
/// that edit on. The codec and the engine read the zone by its IANA name.
#[test]
fn past_the_horizon_an_open_series_keeps_the_last_rule() {
    let summer: Timestamp = "2066-07-06T08:00:00Z".parse().expect("t");
    let winter: Timestamp = "2066-12-07T08:00:00Z".parse().expect("t");

    let berlin = created("Europe/Berlin", "2026-12-01T10:00:00");
    let tz = TimeZone::get("Europe/Berlin").expect("tzdb");
    let ours = zone_offsets(&berlin, "Europe/Berlin");
    for t in [summer, winter] {
        assert_eq!(ours(t), tz.to_offset(t), "Berlin at {t}: {berlin}");
    }

    let cairo = created("Africa/Cairo", "2026-12-01T10:00:00");
    assert!(!cairo.contains("RRULE:FREQ=YEARLY"), "{cairo}");
    let tz = TimeZone::get("Africa/Cairo").expect("tzdb");
    let ours = zone_offsets(&cairo, "Africa/Cairo");
    assert_eq!(ours(winter), tz.to_offset(winter), "{cairo}");
    assert_eq!(ours(summer), ours(winter), "the last listed offset holds");
    assert_ne!(ours(summer), tz.to_offset(summer), "{cairo}");
}

/// An override's own length counts in the reach: an occurrence of a June
/// Cairo series, whose VTIMEZONE lists only the April onset, made 160 days
/// long ends past the change back on 1 November, and the VTIMEZONE is
/// written anew to cover that end.
#[test]
fn an_overrides_own_length_counts_in_the_reach() {
    let item = json!({
        "uid": "cairo@example.com",
        "start": "2030-06-04T10:00:00",
        "timeZone": "Africa/Cairo",
        "duration": "PT1H",
        "updated": "2026-11-20T08:00:00Z",
        "recurrenceRules": ["FREQ=WEEKLY;COUNT=5"],
    });
    let Value::Object(item) = item else {
        unreachable!("an object")
    };
    let base = <IcalCodec as CodecWrite<Event>>::encode(None, &EventPatch(item)).expect("created");
    let text = String::from_utf8(base.body.clone()).expect("utf-8");
    assert!(!text.contains("DTSTART:20301101"), "{text}");
    let patch = json!({"recurrenceOverrides": {"2030-06-11T10:00:00": {"duration": "P160D"}}});
    let Value::Object(patch) = patch else {
        unreachable!("an object")
    };
    let out = <IcalCodec as CodecWrite<Event>>::encode(Some(&base), &EventPatch(patch))
        .expect("lengthened");
    let text = String::from_utf8(out.body).expect("utf-8");
    let tz = TimeZone::get("Africa/Cairo").expect("tzdb");
    let end = tz
        .to_timestamp("2030-11-18T10:00:00".parse().expect("end"))
        .expect("end");
    assert_eq!(
        zone_offsets(&text, "Africa/Cairo")(end),
        tz.to_offset(end),
        "{text}"
    );
}
