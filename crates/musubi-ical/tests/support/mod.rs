//! Test support: the offsets a VTIMEZONE gives, read without the IANA name.

use musubi_ical::IcalCodec;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::{CalendarEvent, Event, Raw};

fn event_of(body: String) -> CalendarEvent {
    let raw = Raw {
        media_type: MediaType::Calendar,
        body: body.into_bytes(),
    };
    match <IcalCodec as Codec<Event>>::decode(&raw) {
        Decoded::Canonical(i) => i,
        other => panic!("{other:?}"),
    }
}

/// The offset the VTIMEZONE of `zone` in `text` gives at a time. Every
/// observance's onset is read here; from the last one on, yearly rules go
/// through the decoder under a renamed TZID (as a POSIX string, from the
/// observances with an RRULE), so it reads the rules, not the IANA name.
pub fn zone_offsets(text: &str, zone: &str) -> Box<dyn Fn(jiff::Timestamp) -> jiff::tz::Offset> {
    let offset = |v: &str| {
        let d =
            |r: std::ops::Range<usize>| v.get(r).map_or(0, |n| n.parse::<i32>().expect("offset"));
        let secs =
            (d(1..3) * 3600 + d(3..5) * 60 + d(5..7)) * if v.starts_with('-') { -1 } else { 1 };
        jiff::tz::Offset::from_seconds(secs).expect("offset")
    };
    let mut onsets = Vec::new();
    let (mut start, mut from) = (None, None);
    let (mut yearly, mut block, mut rule) = (Vec::new(), Vec::new(), false);
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        if line == "BEGIN:STANDARD" || line == "BEGIN:DAYLIGHT" || !block.is_empty() {
            block.push(line);
            rule |= line.starts_with("RRULE:");
            if line == "END:STANDARD" || line == "END:DAYLIGHT" {
                if rule {
                    yearly.append(&mut block);
                }
                (block, rule) = (Vec::new(), false);
            }
        }
        if let Some(v) = line
            .strip_prefix("DTSTART:")
            .filter(|_| from.is_none() && start.is_none())
        {
            start = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", v).ok();
        } else if let Some(v) = line.strip_prefix("TZOFFSETFROM:") {
            from = Some(offset(v));
        } else if let (Some(v), Some(s), Some(f)) = (line.strip_prefix("TZOFFSETTO:"), start, from)
        {
            onsets.push((f.to_timestamp(s).expect("onset"), offset(v)));
            (start, from) = (None, None);
        }
    }
    onsets.sort_by_key(|o| o.0);
    let rules = (!yearly.is_empty()).then(|| {
        let a = ["BEGIN:STANDARD", "BEGIN:DAYLIGHT"]
            .iter()
            .filter_map(|k| text.find(k))
            .min()
            .expect("an observance");
        let b = text.find("END:VTIMEZONE").expect("end");
        let only = format!("{}{}\r\n{}", &text[..a], yearly.join("\r\n"), &text[b..]);
        let item = event_of(only.replace(zone, "Musubi Renamed"));
        assert_eq!(item.time_zone.as_deref(), Some("/Musubi Renamed"), "{only}");
        jiff::tz::TimeZone::posix(&item.time_zones["/Musubi Renamed"]).expect("posix")
    });
    let last = onsets.last().expect("an onset").0;
    Box::new(move |t| match &rules {
        Some(r) if t >= last => r.to_offset(t),
        _ => {
            onsets
                .iter()
                .rev()
                .find(|o| o.0 <= t)
                .expect("an onset before")
                .1
        }
    })
}
