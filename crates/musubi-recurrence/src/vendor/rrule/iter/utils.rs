use std::ops;

use jiff::civil::Date;

/// musubi: days since the Unix epoch of a proleptic Gregorian date, for any `i32` year. The
/// core's years (`YEAR_RANGE`, plus one on either side) exceed jiff's `-9999..=9999`.
pub(crate) fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let month = i64::from(month);
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// musubi: the (year, month, day) `days` after the Unix epoch; inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = (shifted_month + 2) % 12 + 1;
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// musubi: weekday (Monday = 0) of a day `days` after the Unix epoch, a Thursday.
pub(crate) fn weekday_from_days(days: i64) -> u32 {
    u32::try_from((days + 3).rem_euclid(7)).expect("0-6 is covered by u32")
}

/// Converts number of days since unix epoch to a (naive) date.
///
/// musubi: a date outside jiff's range is jiff's `year` range error; the edge reports it as
/// `RecurrenceError::OutOfRange`.
pub(crate) fn date_from_ordinal(ordinal: i64) -> Result<Date, jiff::Error> {
    let (year, month, day) = civil_from_days(ordinal);
    // Any year beyond i16 clamps to an out-of-range year, so the error stays a `year` range error.
    let year = i16::try_from(year).unwrap_or(i16::MAX);
    // `month` and `day` come from `civil_from_days`, so they are 1-12 and 1-31.
    Date::new(year, month as i8, day as i8)
}

/// Returns true if given year is a leap year
pub(crate) fn is_leap_year(year: i32) -> bool {
    // Every 4 years, and every 100 years,
    // but not if dividable by 400.
    year.trailing_zeros() >= 2 && (year % 25 != 0 || year.trailing_zeros() >= 4)
}

/// Returns number of days in year,
/// So 365 or 366 depending on the year
pub(crate) fn get_year_len(year: i32) -> u16 {
    if is_leap_year(year) { 366 } else { 365 }
}

pub(crate) trait DifferentSigns {
    fn different_sign(a: Self, b: Self) -> bool;
}

macro_rules! impl_different_signs {
    ($($ty:ty),*) => {
        $(
        impl DifferentSigns for $ty {
            fn different_sign(a: Self, b: Self) -> bool {
                a > 0 && b < 0 || a < 0 && b > 0
            }
        })*
    };
    (@unsigned, $($ty:ty),*) => {
        $(
        impl DifferentSigns for $ty {
            fn different_sign(_: Self, _: Self) -> bool {
                false
            }
        })*
    };
}
impl_different_signs!(isize, i32, i16);
impl_different_signs!(@unsigned, usize, u32, u16, u8);

pub(crate) fn pymod<T>(a: T, b: T) -> T
where
    T: DifferentSigns + Copy + ops::Rem<Output = T> + ops::Add<Output = T>,
{
    let r = a % b;
    // If r and b differ in sign, add b to wrap the result to the correct sign.
    if T::different_sign(r, b) { r + b } else { r }
}

#[cfg(test)]
mod test {

    use jiff::ToSpan;
    use jiff::civil::date;

    use super::*;

    #[test]
    fn naive_date_from_ordinal() {
        let tests = [
            (-1, date(1969, 12, 31)),
            (0, date(1970, 1, 1)),
            (1, date(1970, 1, 2)),
            (10, date(1970, 1, 11)),
            (365, date(1971, 1, 1)),
            (19877, date(2024, 6, 3)),
        ];

        for (days, expected) in tests {
            assert_eq!(
                date_from_ordinal(days).unwrap(),
                expected,
                "seconds: {}",
                days
            );
        }
    }

    #[test]
    fn python_mod() {
        assert_eq!(pymod(2, -3), -1);
        assert_eq!(pymod(-2, 3), 1);
        assert_eq!(pymod(-2, -3), -2);
        assert_eq!(pymod(-3, -3), 0);
        assert_eq!(pymod(0, 3), 0);
        assert_eq!(pymod(1, 3), 1);
        assert_eq!(pymod(2, 3), 2);
        assert_eq!(pymod(3, 3), 0);
        assert_eq!(pymod(4, 3), 1);
        assert_eq!(pymod(6, 3), 0);
        assert_eq!(pymod(-6, 3), 0);
        assert_eq!(pymod(-6, -3), 0);
        assert_eq!(pymod(6, -3), 0);
    }

    #[test]
    fn leap_year() {
        let tests = [
            (2015, false),
            (2016, true),
            (2017, false),
            (2018, false),
            (2019, false),
            (2020, true),
            (2021, false),
        ];

        for (year, expected_output) in tests {
            let res = is_leap_year(year);
            assert_eq!(res, expected_output);
        }
    }

    #[test]
    fn year_length() {
        let tests = [(2015, 365), (2016, 366)];

        for (year, expected_output) in tests {
            let res = get_year_len(year);
            assert_eq!(res, expected_output);
        }
    }

    /// musubi: the calendar arithmetic agrees with jiff over its whole range, day by day.
    #[test]
    fn civil_arithmetic_matches_jiff() {
        let mut day = date(-9999, 1, 1);
        let mut ordinal = days_from_civil(-9999, 1, 1);
        loop {
            let (y, m, d) = (i32::from(day.year()), day.month() as u32, day.day() as u32);
            assert_eq!(days_from_civil(y, m, d), ordinal, "{day}");
            assert_eq!(date_from_ordinal(ordinal).unwrap(), day);
            assert_eq!(
                weekday_from_days(ordinal),
                day.weekday().to_monday_zero_offset() as u32
            );
            let Ok(next) = day.checked_add(1.day()) else {
                break;
            };
            day = next;
            ordinal += 1;
        }
        assert_eq!(day, date(9999, 12, 31));
        assert_eq!(ordinal, 2_932_896);
        // Beyond jiff's range (the core's years reach -10_001 and 10_000).
        assert_eq!(days_from_civil(10_000, 1, 1), ordinal + 1);
        assert_eq!(weekday_from_days(ordinal + 1), 5); // 10000-01-01 is a Saturday
        assert!(date_from_ordinal(ordinal + 1).is_err());
        let minus_9999 = days_from_civil(-9999, 1, 1);
        assert_eq!(days_from_civil(-10_000, 1, 1), minus_9999 - 366); // a leap year
        assert_eq!(days_from_civil(-10_001, 1, 1), minus_9999 - 366 - 365);
    }
}
