//! A series that moves as a whole: where the occurrences its
//! `recurrenceOverrides` are keyed by end up. The engine (which rekeys the
//! overrides of an accepted edit) and the iCalendar codec (which moves the
//! exception components and date lines) share it, so both name the same
//! occurrence.

use jiff::civil::{DateTime, Time};
use jiff::{Span, Unit};
use serde_json::Value;

use crate::patch::Map;

/// The member the occurrences of `item` are keyed by: `start`, for a task
/// without one its `due`; `None` for an item without times.
pub fn anchor(item: &Map) -> Option<DateTime> {
    ["start", "due"]
        .iter()
        .find_map(|k| item.get(*k).and_then(Value::as_str))?
        .parse()
        .ok()
}

/// How the occurrences of a series move between two states of it.
#[derive(Debug, Clone, Copy)]
pub struct SeriesMove {
    by: Span,
    date: bool,
}

impl SeriesMove {
    /// The move from `old` to `new`; `None` when either has no time to
    /// repeat from.
    pub fn between(old: &Map, new: &Map) -> Option<Self> {
        Some(Self {
            by: anchor(old)?.until((Unit::Day, anchor(new)?)).ok()?,
            date: new.get("showWithoutTime") == Some(&Value::Bool(true)),
        })
    }

    /// The occurrence at `at` after the move: as far from it on the calendar
    /// and the wall clock as the first occurrence moved, its day alone in an
    /// all-day series. `None` when out of range.
    pub fn key(&self, at: DateTime) -> Option<DateTime> {
        let to = at.checked_add(self.by).ok()?;
        Some(match self.date {
            true => to.date().to_datetime(Time::midnight()),
            false => to,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn moved(old: Value, new: Value, at: &str) -> String {
        let map = |v: Value| v.as_object().cloned().expect("object");
        SeriesMove::between(&map(old), &map(new))
            .and_then(|m| m.key(at.parse().expect("time")))
            .expect("in range")
            .to_string()
    }

    #[test]
    fn occurrences_move_by_wall_time() {
        let at = |s: &str| json!({ "start": s });
        // Across the DST change of 25 Oct 2026 an hour stays an hour on the clock.
        assert_eq!(
            moved(
                at("2026-10-19T09:00:00"),
                at("2026-10-20T10:30:00"),
                "2026-10-26T09:00:00"
            ),
            "2026-10-27T10:30:00"
        );
        assert_eq!(
            moved(
                json!({ "due": "2026-11-02T18:00:00" }),
                json!({ "due": "2026-11-01T17:00:00" }),
                "2026-11-09T18:00:00"
            ),
            "2026-11-08T17:00:00"
        );
        // An extra date at another hour is its day in an all-day series.
        assert_eq!(
            moved(
                at("2026-11-02T09:00:00"),
                json!({ "start": "2026-11-02T00:00:00", "showWithoutTime": true }),
                "2026-11-05T15:00:00"
            ),
            "2026-11-05T00:00:00"
        );
    }
}
