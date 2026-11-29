use jiff::civil::{DateTime, Weekday};

pub(crate) fn get_month(dt: &DateTime) -> u8 {
    u8::try_from(dt.month()).expect("month is between 1-12 which is covered by u8")
}

pub(crate) fn get_day(dt: &DateTime) -> i8 {
    dt.day()
}

pub(crate) fn get_hour(dt: &DateTime) -> u8 {
    u8::try_from(dt.hour()).expect("hour is between 0-23 which is covered by u8")
}

pub(crate) fn get_minute(dt: &DateTime) -> u8 {
    u8::try_from(dt.minute()).expect("minute is between 0-59 which is covered by u8")
}

pub(crate) fn get_second(dt: &DateTime) -> u8 {
    u8::try_from(dt.second()).expect("second is between 0-59 which is covered by u8")
}

/// musubi: days from Monday (0-6).
pub(crate) fn weekday_num(weekday: Weekday) -> u32 {
    u32::from(weekday.to_monday_zero_offset().unsigned_abs())
}
