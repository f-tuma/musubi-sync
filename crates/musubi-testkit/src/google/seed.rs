//! The seeded calendars of the fake Google.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::state::b32hex;
use super::{Config, State};

/// splitmix64.
struct Rng(u64);

impl Rng {
    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

pub(super) fn seed(s: &mut State, config: &Config) {
    let mut rng = Rng(config.seed.seed);
    let zones = ["Europe/Prague", "America/New_York", "UTC"];
    s.primary = "fake.user@example.com".into();
    let primary = s.primary.clone();
    s.add_calendar(
        &primary,
        json!({ "summary": primary, "timeZone": zones[0], "primary": true }),
        0,
    );
    for n in 1..=config.seed.calendars as usize {
        let id = format!("{}@group.calendar.google.com", b32hex(rng.next()));
        let entry = json!({
            "summary": format!("Calendar {n}"),
            "timeZone": zones[n % zones.len()],
            "accessRole": if n % 2 == 0 { "reader" } else { "owner" },
        });
        s.add_calendar(&id, entry, n);
    }
    let epoch = config.epoch;
    let ids: Vec<String> = s.calendars.keys().cloned().collect();
    for cal in ids {
        for i in 0..config.seed.events {
            let quarter = i64::try_from(rng.below(60 * 24 * 4)).unwrap_or(0) - 30 * 24 * 4;
            let start = epoch + SignedDuration::from_mins(15 * quarter);
            let len =
                SignedDuration::from_mins(30 * (1 + i64::try_from(rng.below(6)).unwrap_or(0)));
            let summary = format!("Event {i} ({:04x})", rng.below(0x10000));
            match i % 10 {
                9 => seed_series(s, epoch, &cal, &summary, start, len),
                7 | 8 => {
                    let day = start.to_zoned(TimeZone::UTC).date();
                    let next = day.tomorrow().unwrap_or(day);
                    s.put(
                        epoch,
                        &cal,
                        json!({ "summary": summary, "start": { "date": day.to_string() }, "end": { "date": next.to_string() }, "transparency": "transparent" }),
                    );
                }
                n => {
                    // UTC, Prague and New York zones; every tenth is local time without an
                    // offset. `put` stores them in the calendar's offset, as Google does.
                    let zone = ["UTC", "Europe/Prague", "America/New_York"][i as usize % 3];
                    let tz = TimeZone::get(zone).expect("bundled tzdb");
                    let at = |t: Timestamp| {
                        let dt = if n == 6 {
                            t.to_zoned(tz.clone()).datetime().to_string()
                        } else {
                            t.display_with_offset(tz.to_offset(t)).to_string()
                        };
                        json!({ "dateTime": dt, "timeZone": zone })
                    };
                    s.put(
                        epoch,
                        &cal,
                        json!({ "summary": summary, "start": at(start), "end": at(start + len) }),
                    );
                }
            }
        }
    }
}

/// A weekly series of ten with the third instance moved and the fifth cancelled.
fn seed_series(
    s: &mut State,
    epoch: Timestamp,
    cal: &str,
    summary: &str,
    start: Timestamp,
    len: SignedDuration,
) {
    let dt = |t: Timestamp| json!({ "dateTime": t.to_string(), "timeZone": "UTC" });
    let id = s.put(
        epoch,
        cal,
        json!({ "summary": summary, "start": dt(start), "end": dt(start + len), "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=10"] }),
    );
    let week = SignedDuration::from_hours(24 * 7);
    let instance = |k: i32| start + week * k;
    let inst_id = |t: Timestamp| format!("{id}_{}", t.strftime("%Y%m%dT%H%M%SZ"));
    let moved = instance(2);
    let shifted = moved + SignedDuration::from_hours(1);
    s.put(
        epoch,
        cal,
        json!({ "id": inst_id(moved), "summary": summary, "recurringEventId": id, "originalStartTime": dt(moved), "start": dt(shifted), "end": dt(shifted + len) }),
    );
    let gone = instance(4);
    s.put(
        epoch,
        cal,
        json!({ "id": inst_id(gone), "status": "cancelled", "recurringEventId": id, "originalStartTime": dt(gone) }),
    );
}
