//! The end `expand_with_end` reports against the full expansion: an index that stores an end
//! too early, or an end while an occurrence still starts at or after its horizon, never shows
//! the occurrences after it; an end found too late only costs an extension. Generated finite
//! series mix COUNT and UNTIL rules with RDATEs, EXDATEs, overrides moved past the last
//! generated occurrence, zero-length, all-day and floating series, and zones with DST and odd
//! offsets; horizons fall anywhere, also exactly on an occurrence's start.

use jiff::civil::{DateTime, date};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use musubi_recurrence::{
    Instance, Moment, Override, RecurrenceError, Series, expand, expand_with_end,
};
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

/// Past every generated occurrence (60 yearly occurrences 3 years apart from 2030 included).
fn far() -> Timestamp {
    utc(2600)
}

/// The end an index needs: the latest start or end of all occurrences, or DTSTART's key
/// when every occurrence is excluded.
fn end_of(s: &Series, full: &[Instance]) -> Timestamp {
    let dtstart = musubi_recurrence::recurrence_id(s.start, s.zone.as_ref()).unwrap();
    full.iter()
        .map(|i| i.start.max(i.end))
        .fold(dtstart, Timestamp::max)
}

/// The full expansion, or `None` for a generated rule the core rejects (e.g. an ordinal
/// BYDAY on WEEKLY); `expand_with_end` must then fail the same way.
fn full(s: &Series) -> Result<Option<Vec<Instance>>, TestCaseError> {
    match expand(s, utc(1900)..far(), LIMIT) {
        Ok(full) => Ok(Some(full)),
        Err(e @ RecurrenceError::InvalidRule { .. }) => {
            prop_assert_eq!(
                expand_with_end(s, utc(1900)..far(), LIMIT).map(|x| x.end),
                Err(e)
            );
            Ok(None)
        }
        Err(e) => Err(TestCaseError::fail(format!("unexpected error {e}"))),
    }
}

/// The store's rule at `horizon`: rows exist for occurrences starting before it, and a series
/// with an end is never extended again. So an end is only allowed when no occurrence starts at
/// or after the horizon, and it must be the series' true end. It does not depend on where the
/// window starts (a fresh index or an extension from `from`).
fn check(s: &Series, horizon: Timestamp, from: Timestamp) -> Result<(), TestCaseError> {
    let Some(full) = full(s)? else {
        return Ok(());
    };
    let fresh = expand_with_end(s, Timestamp::MIN..horizon, LIMIT).unwrap();
    if from < horizon {
        let ext = expand_with_end(s, from..horizon, LIMIT).unwrap();
        prop_assert_eq!(ext.end, fresh.end, "the end depends on the window start");
    }
    if let Some(end) = fresh.end {
        let late: Vec<_> = full.iter().filter(|i| i.start >= horizon).collect();
        prop_assert!(late.is_empty(), "ended at {} before {:?}", horizon, late);
        prop_assert_eq!(end, end_of(s, &full));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Horizons from a month before DTSTART to 15 years after it, off whole seconds, or on an
    /// occurrence's start or up to three days after it; extension windows start anywhere
    /// before them.
    #[test]
    fn the_end_never_hides_an_occurrence(
        s in series(),
        offset in -720i64..24 * 365 * 15,
        nanos in 0i64..1_000_000_000,
        on_start in prop::option::of(any::<prop::sample::Index>()),
        after in prop_oneof![Just(0i64), Just(1), 0i64..3 * 86_400 * 1_000_000_000],
        back in 0i64..24 * 400,
    ) {
        let dtstart = s.start.to_zoned(TimeZone::UTC).unwrap().timestamp();
        let mut horizon = dtstart + offset.hours() + nanos.nanoseconds();
        if let (Some(at), Ok(full)) = (on_start, expand(&s, utc(1900)..far(), LIMIT))
            && !full.is_empty()
        {
            horizon = full[at.index(full.len())].start + after.nanoseconds();
        }
        check(&s, horizon, horizon - back.hours())?;
    }

    /// Past every occurrence, a finite series has its end.
    #[test]
    fn a_finite_series_ends(s in series()) {
        let Some(full) = full(&s)? else {
            return Ok(());
        };
        let end = expand_with_end(&s, Timestamp::MIN..far(), LIMIT).unwrap().end;
        prop_assert_eq!(end, Some(end_of(&s, &full)));
    }

    /// One rule without COUNT or UNTIL makes the series unbounded, whatever the others say.
    #[test]
    fn an_unbounded_rule_has_no_end(mut s in series(), at in 0usize..3) {
        let at = at.min(s.rules.len());
        s.rules.insert(at, "FREQ=WEEKLY;BYDAY=TU".into());
        if let Ok(x) = expand_with_end(&s, Timestamp::MIN..utc(2040), LIMIT) {
            prop_assert_eq!(x.end, None);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// One rule with a small COUNT and a horizon between two of its last starts: no end is
    /// reported while the last occurrence, counted by COUNT and not by the core, is to come.
    #[test]
    fn a_count_series_goes_on_until_its_last_occurrence(
        start in local(),
        zone in prop::sample::select(ZONES),
        freq in prop::sample::select(vec![
            "YEARLY", "MONTHLY", "WEEKLY", "DAILY;INTERVAL=4", "HOURLY;INTERVAL=100",
        ]),
        count in 1u16..8,
        byday in prop::sample::select(vec!["", ";BYDAY=SA", ";BYDAY=TU"]),
        hours in 0i64..50,
        back in 0usize..3,
        at in prop_oneof![Just(0u64), Just(1), 0u64..=1_000_000],
    ) {
        let mut s = plain(start, zone, &[&format!("FREQ={freq};COUNT={count}{byday}")]);
        s.duration = hours.hours();
        let Some(all) = full(&s)? else { return Ok(()); };
        // Independent of the core: COUNT occurrences, DTSTART included.
        prop_assert_eq!(all.len(), count as usize);
        let n = all.len() - 1 - back.min(all.len() - 1);
        let hi = all[n].start;
        let lo = if n == 0 { hi - 240.hours() } else { all[n - 1].start };
        let gap = hi.as_nanosecond() - lo.as_nanosecond();
        // 0: on the previous start, 1: one ns after it, else a point of the gap, its end included.
        let off = if at == 1 { 1 } else { gap * at as i128 / 1_000_000 };
        let horizon = Timestamp::from_nanosecond(lo.as_nanosecond() + off).unwrap();
        let got = expand_with_end(&s, Timestamp::MIN..horizon, LIMIT).unwrap().end;
        prop_assert_eq!(got, None, "an occurrence starts at {} >= {}", hi, horizon);
        let past = expand_with_end(&s, Timestamp::MIN..far(), LIMIT).unwrap().end;
        prop_assert_eq!(past, Some(end_of(&s, &all)));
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

fn end_at(s: &Series, horizon: Timestamp) -> Option<Timestamp> {
    expand_with_end(s, Timestamp::MIN..horizon, 100)
        .unwrap()
        .end
}

/// A zero-length last occurrence starting exactly at the horizon has no row yet, so the
/// series has not ended there; one nanosecond later it has.
#[test]
fn zero_length_last_occurrence_on_the_horizon() {
    let mut s = plain(
        date(2026, 3, 2).at(9, 0, 0, 0),
        Some("Europe/Prague"),
        &["FREQ=DAILY;COUNT=5"],
    );
    s.duration = 0.hours();
    let fifth = date(2026, 3, 6)
        .at(9, 0, 0, 0)
        .in_tz("Europe/Prague")
        .unwrap()
        .timestamp();
    assert_eq!(end_at(&s, fifth), None);
    assert_eq!(end_at(&s, fifth + 1.nanosecond()), Some(fifth));
    check(&s, fifth, fifth - 24.hours()).unwrap();
}

/// A COUNT occurrence after the horizon (and after the two days past it that expansion
/// walks) keeps the series going.
#[test]
fn a_count_occurrence_after_the_horizon_keeps_the_series_going() {
    let s = plain(
        date(2026, 3, 2).at(9, 0, 0, 0),
        None,
        &["FREQ=YEARLY;COUNT=3"],
    );
    let t = |y: i16| {
        date(y, 3, 2)
            .at(10, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
            .timestamp()
    };
    assert_eq!(end_at(&s, t(2027)), None);
    assert_eq!(end_at(&s, t(2028)), Some(t(2028)));
}

/// An override moved months past the last COUNT occurrence ends the series, once the horizon
/// is past it.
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
    let moved = date(2026, 7, 1)
        .at(9, 0, 0, 0)
        .in_tz("Europe/Prague")
        .unwrap()
        .timestamp();
    assert_eq!(end_at(&s, moved), None);
    assert_eq!(end_at(&s, moved + 1.nanosecond()), Some(moved + 1.hour()));
    check(&s, moved, utc(2026)).unwrap();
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
    assert_eq!(end_at(&s, utc(2027)), Some(end));
}

/// The limit applies to the window only: a series of more occurrences than it ends once a
/// window that holds the rest passes its last one.
#[test]
fn more_occurrences_than_the_limit_still_end() {
    let s = plain(
        date(2026, 1, 1).at(9, 0, 0, 0),
        None,
        &["FREQ=HOURLY;COUNT=150"],
    );
    let t = |d: i8| {
        date(2026, 1, d)
            .at(0, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
            .timestamp()
    };
    let first = expand_with_end(&s, Timestamp::MIN..t(5), 100).unwrap();
    assert_eq!((first.instances.len(), first.end), (87, None));
    let rest = expand_with_end(&s, t(5)..t(9), 100).unwrap();
    let last = date(2026, 1, 7)
        .at(14, 0, 0, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp();
    assert_eq!(
        (rest.instances.len(), rest.end),
        (63, Some(last + 1.hour()))
    );
}
