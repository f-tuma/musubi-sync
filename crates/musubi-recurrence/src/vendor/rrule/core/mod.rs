mod datetime;
mod rrule;

pub use self::rrule::{Frequency, NWeekday, RRule};
pub(crate) use datetime::{get_day, get_hour, get_minute, get_month, get_second, weekday_num};

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
/// An empty struct to keep the validated stage
pub struct Validated;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
/// An empty struct to keep the unvalidated (or not-yet-validated) stage
pub struct Unvalidated;
