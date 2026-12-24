//! `last_end` against the full expansion: a stored end that is too early hides occurrences
//! from every later index extension, one too late only costs an extension. Generated finite
//! series mix COUNT and UNTIL rules with RDATEs, EXDATEs, overrides moved past the last
//! generated occurrence, all-day and floating series, and zones with DST and odd offsets.

use jiff::civil::{DateTime, date};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use musubi_recurrence::{Moment, Override, RecurrenceError, Series, expand, last_end};
use proptest::prelude::*;

const ZONES: &[Option<&str>] = &[
    None,
    Some("UTC"),
    Some("Europe/Prague"),
    Some("America/New_York"),
    Some("Australia/Lord_Howe"),
    Some("Pacific/Apia"),
];

/// Far more than any generated series has.
const LIMIT: usize = 100_000;

fn local() -> impl Strategy<Value = DateTime> {
    (
        2020i16..2030,
        1i8..=12,
        1i8..=28,
        0i8..24,
        prop::sample::select(vec![0i8, 15, 30, 59]),
    )
        .prop_map(|(y, m, d, h, min)| date(y, m, d).at(h, min, 0, 0))
}

/// A rule that ends: COUNT, a UTC UNTIL, a local UNTIL or a DATE UNTIL.
fn finite_rule() -> impl Strategy<Value = String> {
    let freq = prop::sample::select(vec!["YEARLY", "MONTHLY", "WEEKLY", "DAILY", "HOURLY"]);
    let byday = prop::sample::subsequence(vec!["MO", "WE", "SA", "SU"], 0..3);
    let end = prop_oneof![
        (1u16..60).prop_map(|c| format!(";COUNT={c}")),
        local().prop_map(|u| u.strftime(";UNTIL=%Y%m%dT%H%M%SZ").to_string()),
        local().prop_map(|u| u.strftime(";UNTIL=%Y%m%dT%H%M%S").to_string()),
        local().prop_map(|u| u.strftime(";UNTIL=%Y%m%d").to_string()),
    ];
    (freq, 1u8..4, end, byday).prop_map(|(freq, interval, end, byday)| {
        let mut r = format!("FREQ={freq};INTERVAL={interval}{end}");
        if !byday.is_empty() {
            r += &format!(";BYDAY={}", byday.join(","));
        }
        r
    })
}

/// A moment of the series; exact instants only where the series has a zone.
fn moment(zoned: bool, all_day: bool) -> BoxedStrategy<Moment> {
    if all_day {
        return local().prop_map(|l| Moment::Day(l.date())).boxed();
    }
    let instant =
        local().prop_map(|l| Moment::Instant(l.to_zoned(TimeZone::UTC).unwrap().timestamp()));
    match zoned {
        true => prop_oneof![
            local().prop_map(Moment::Local),
            local().prop_map(|l| Moment::Day(l.date())),
            instant,
        ]
        .boxed(),
        false => prop_oneof![
            local().prop_map(Moment::Local),
            local().prop_map(|l| Moment::Day(l.date())),
        ]
        .boxed(),
    }
}

/// An override at `rid` moved by `days` and `hours` (up to beyond every rule's end).
fn moved(rid: Moment, days: i64, hours: i64, this_and_future: bool) -> Override {
    let start = match rid {
        Moment::Local(l) => Moment::Local(l + days.days() + hours.hours()),
        Moment::Day(d) => Moment::Day(d + days.days()),
        Moment::Instant(t) => Moment::Instant(t + (days * 24 + hours).hours()),
    };
    Override {
        recurrence_id: rid,
        start,
        duration: None,
        this_and_future,
    }
}

fn series() -> impl Strategy<Value = Series> {
    (prop::sample::select(ZONES), any::<bool>()).prop_flat_map(|(zone, all_day)| {
        let zone = if all_day { None } else { zone };
        let zoned = zone.is_some();
        (
            local(),
            if all_day {
                (24i64..24 * 4).boxed()
            } else {
                (0i64..50).boxed()
            },
            prop::collection::vec(finite_rule(), 0..3),
            prop::collection::vec(finite_rule(), 0..2),
            prop::collection::vec(moment(zoned, all_day), 0..4),
            prop::collection::vec(moment(zoned, all_day), 0..3),
            prop::collection::vec(
                (
                    moment(zoned, all_day),
                    0i64..4000,
                    -30i64..30,
                    any::<bool>(),
                ),
                0..3,
            ),
        )
            .prop_map(
                move |(start, hours, rules, exrules, rdates, exdates, overrides)| {
                    let (start, duration) = match all_day {
                        true => (
                            start.date().to_datetime(jiff::civil::Time::midnight()),
                            (hours / 24).days(),
                        ),
                        false => (start, hours.hours()),
                    };
                    Series {
                        start,
                        zone: zone.map(|z| jiff::tz::db().get(z).unwrap()),
                        duration,
                        rules,
                        exrules,
                        rdates,
                        exdates,
                        overrides: overrides
                            .into_iter()
                            .map(|(rid, days, h, tf)| {
                                moved(rid, days, if all_day { 0 } else { h }, tf)
                            })
                            .collect(),
                    }
                },
            )
    })
}

fn utc(y: i16) -> Timestamp {
    date(y, 1, 1)
        .at(0, 0, 0, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
}

/// The end `last_end` must give: the latest end of the full expansion, or DTSTART's key
/// when every occurrence is excluded.
fn check(s: &Series) -> Result<(), TestCaseError> {
    let full = match expand(s, utc(1900)..utc(2200), LIMIT) {
        Ok(full) => full,
        // Generated rules may be invalid (e.g. a DATE UNTIL before a timed DTSTART is fine,
        // BYDAY with an ordinal on WEEKLY is not); then `last_end` fails the same way.
        Err(e @ RecurrenceError::InvalidRule { .. }) => {
            prop_assert_eq!(last_end(s, LIMIT), Err(e));
            return Ok(());
        }
        Err(e) => return Err(TestCaseError::fail(format!("unexpected error {e}"))),
    };
    let expected = match full.iter().map(|i| i.end).max() {
        Some(end) => end,
        None => musubi_recurrence::recurrence_id(s.start, s.zone.as_ref()).unwrap(),
    };
    prop_assert_eq!(last_end(s, LIMIT), Ok(Some(expected)));
    // Nothing outside the reference window was missed: no occurrence ends after it.
    let later = expand(s, expected..Timestamp::MAX, LIMIT).unwrap();
    prop_assert!(
        later.iter().all(|i| i.start == i.end && i.end == expected),
        "occurrences after the end: {:?}",
        later
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn last_end_is_the_end_of_the_full_expansion(s in series()) {
        check(&s)?;
    }

    /// One rule without COUNT or UNTIL makes the series unbounded, whatever the others say.
    #[test]
    fn an_unbounded_rule_has_no_end(mut s in series(), at in 0usize..3) {
        let at = at.min(s.rules.len());
        s.rules.insert(at, "FREQ=WEEKLY;BYDAY=TU".into());
        prop_assert_eq!(last_end(&s, LIMIT), Ok(None));
    }
}

fn plain(start: DateTime, zone: Option<&str>, rules: &[&str]) -> Series {
    Series {
        start,
        zone: zone.map(|z| jiff::tz::db().get(z).unwrap()),
        duration: 1.hour(),
        rules: rules.iter().map(|r| (*r).to_owned()).collect(),
        exrules: vec![],
        rdates: vec![],
        exdates: vec![],
        overrides: vec![],
    }
}

/// An override moved months past the last COUNT occurrence ends the series.
#[test]
fn a_moved_occurrence_after_the_last_one_ends_the_series() {
    let mut s = plain(
        date(2026, 3, 2).at(9, 0, 0, 0),
        Some("Europe/Prague"),
        &["FREQ=DAILY;COUNT=3"],
    );
    s.overrides.push(Override {
        recurrence_id: Moment::Local(date(2026, 3, 3).at(9, 0, 0, 0)),
        start: Moment::Local(date(2026, 7, 1).at(9, 0, 0, 0)),
        duration: None,
        this_and_future: false,
    });
    let end = date(2026, 7, 1)
        .at(10, 0, 0, 0)
        .in_tz("Europe/Prague")
        .unwrap()
        .timestamp();
    assert_eq!(last_end(&s, 10), Ok(Some(end)));
    check(&s).unwrap();
}

/// The last occurrence before an UNTIL in the fall-back hour is the first 01:30.
#[test]
fn until_inside_the_fold() {
    let s = plain(
        date(2026, 11, 1).at(0, 30, 0, 0),
        Some("America/New_York"),
        &["FREQ=HOURLY;UNTIL=20261101T053000Z"],
    );
    let end = date(2026, 11, 1)
        .at(1, 30, 0, 0)
        .in_tz("America/New_York")
        .unwrap()
        .timestamp()
        + 1.hour();
    assert_eq!(last_end(&s, 10), Ok(Some(end)));
    check(&s).unwrap();
}

/// More occurrences than the limit is the expansion's error, never a cut end.
#[test]
fn more_than_the_limit_is_an_error() {
    let s = plain(
        date(2026, 1, 1).at(9, 0, 0, 0),
        None,
        &["FREQ=DAILY;COUNT=20"],
    );
    assert_eq!(
        last_end(&s, 19),
        Err(RecurrenceError::TooManyOccurrences { limit: 19 })
    );
}
