//! What a change of a series does to its changed and cancelled occurrences,
//! as measured on live Google (`docs/research/google-series-move.md`; the
//! names M1 to M10 and E1 to E4 are the cases there). The series is weekly
//! at 9:00 in Prague, five times: the second occurrence moved to 14:00, the
//! third cancelled, the fourth renamed.

use musubi_testkit::google::{FakeGoogle, Seed};
use serde_json::{Value, json};

use super::common::{Resp, get, write};
use super::{read_all, start};

const SERIES: &str = "weeklyseries";
const COUNT: &str = "RRULE:FREQ=WEEKLY;COUNT=5";
const UNTIL: &str = "RRULE:FREQ=WEEKLY;UNTIL=20270223T080000Z";

struct Fake {
    g: FakeGoogle,
    token: String,
}

impl Fake {
    async fn plain(rule: &str) -> Self {
        let empty = Seed {
            seed: 1,
            calendars: 0,
            events: 0,
        };
        let g = start(empty).await;
        let token = g.access_token();
        let mut series = times("2027-01-26", 9, "Europe/Prague");
        series["id"] = json!(SERIES);
        series["summary"] = json!("series");
        series["recurrence"] = json!([rule]);
        g.put_event("primary", series);
        Self { g, token }
    }

    async fn with_exceptions(rule: &str) -> Self {
        let f = Self::plain(rule).await;
        f.exceptions("T080000Z").await;
        f
    }

    /// Changes the second, third and fourth occurrence, whose ids end in `at`.
    async fn exceptions(&self, at: &str) {
        let moved = times("2027-02-02", 14, "Europe/Prague");
        let answers = [
            self.patch(&format!("20270202{at}"), None, moved).await,
            self.send("DELETE", &format!("20270209{at}"), None, None)
                .await,
            self.patch(
                &format!("20270216{at}"),
                None,
                json!({ "summary": "renamed" }),
            )
            .await,
        ];
        assert_eq!(answers.map(|r| r.status), [200, 204, 200]);
    }

    fn url(&self, occurrence: &str) -> String {
        let id = match occurrence {
            "" => SERIES.to_owned(),
            at => format!("{SERIES}_{at}"),
        };
        format!("{}/calendars/primary/events/{id}", self.g.calendar_api())
    }

    /// The event of the occurrence that ends in `at`, or the series for "".
    async fn get(&self, at: &str) -> Value {
        let r = get(&self.url(at), &self.token).await;
        assert_eq!(r.status, 200, "{at}: {}", r.json);
        r.json
    }

    async fn send(&self, method: &str, at: &str, etag: Option<&str>, body: Option<Value>) -> Resp {
        write(
            method,
            &self.url(at),
            &self.token,
            etag.unwrap_or("*"),
            body.as_ref(),
        )
        .await
    }

    async fn patch(&self, at: &str, etag: Option<&str>, body: Value) -> Resp {
        self.send("PATCH", at, etag, Some(body)).await
    }

    /// `<status> <start> <summary>` of an occurrence.
    async fn shows(&self, at: &str) -> String {
        let e = self.get(at).await;
        let text = |v: &Value| v.as_str().unwrap_or("-").to_owned();
        let start: jiff::Timestamp = text(&e["start"]["dateTime"]).parse().unwrap();
        format!("{} {start} {}", text(&e["status"]), text(&e["summary"]))
    }
}

/// Half an hour from `hour` on `day`.
fn times(day: &str, hour: u8, zone: &str) -> Value {
    let at =
        |minute| json!({ "dateTime": format!("{day}T{hour:02}:{minute}:00"), "timeZone": zone });
    json!({ "start": at("00"), "end": at("30") })
}

fn with_rule(mut patch: Value, rule: &str) -> Value {
    patch["recurrence"] = json!([rule]);
    patch
}

#[tokio::test]
async fn e1_every_occurrence_has_the_etag_of_the_series() {
    let f = Fake::with_exceptions(COUNT).await;
    let series = f.get("").await["etag"].clone();
    for day in ["0126", "0202", "0209", "0216", "0223"] {
        let e = f.get(&format!("2027{day}T080000Z")).await;
        assert_eq!(e["etag"], series, "{day}");
    }
}

#[tokio::test]
async fn e2_a_write_of_one_occurrence_changes_the_etag_of_all() {
    let f = Fake::plain(COUNT).await;
    let (_, token) = read_all(&f.g, &f.token, "primary", "").await;
    let before = f.get("").await["etag"].clone();
    let renamed = json!({ "summary": "renamed" });
    let r = f.patch("20270202T080000Z", before.as_str(), renamed).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_ne!(r.json["etag"], before);
    for at in ["", "20270126T080000Z", "20270209T080000Z"] {
        assert_eq!(f.get(at).await["etag"], r.json["etag"], "{at:?}");
    }
    let (items, _) = read_all(&f.g, &f.token, "primary", &format!("syncToken={token}")).await;
    let listed: Vec<_> = items.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(listed, [SERIES, &format!("{SERIES}_20270202T080000Z")]);
}

#[tokio::test]
async fn e3_e4_the_etag_from_before_is_refused_everywhere() {
    let f = Fake::plain(COUNT).await;
    let old = f.get("").await["etag"].clone();
    let old = old.as_str();
    let renamed = json!({ "summary": "renamed" });
    let first = f.patch("20270202T080000Z", old, renamed.clone()).await;
    assert_eq!(first.status, 200);
    let other = f.patch("20270209T080000Z", old, renamed.clone()).await;
    let deleted = f.send("DELETE", "20270216T080000Z", old, None).await;
    let series = f.patch("", old, renamed).await;
    let reason = |r: &Resp| r.json["error"]["errors"][0]["reason"].clone();
    assert_eq!([other.status, deleted.status, series.status], [412; 3]);
    assert_eq!(reason(&other), "failedPrecondition", "E3");
    assert_eq!(reason(&deleted), "conditionNotMet", "E3");
    assert_eq!(reason(&series), "failedPrecondition", "E4");
}

/// Every exception is dropped, the occurrences are plain ones at `at`, and
/// the old ids answer as cancelled with their last content.
async fn all_dropped(rule: &str, patch: Value, plain: [&str; 4], case: &str) {
    let f = Fake::with_exceptions(rule).await;
    let r = f.patch("", None, patch).await;
    assert_eq!(r.status, 200, "{case}: {}", r.json);
    for at in plain {
        let e = f.get(at).await;
        assert_eq!(e["status"], "confirmed", "{case} {at}");
        assert_eq!(e["summary"], "series", "{case} {at}");
        assert_eq!(e["start"], e["originalStartTime"], "{case} {at}");
        assert_eq!(e["etag"], r.json["etag"], "{case} {at}");
    }
    for (day, summary) in [("02", "series"), ("16", "renamed")] {
        let e = f.get(&format!("202702{day}T080000Z")).await;
        assert_eq!(e["status"], "cancelled", "{case} {day}");
        assert_eq!(e["summary"], summary, "{case} {day}");
        assert_eq!(e["etag"], r.json["etag"], "{case} {day}");
        for gone in ["recurringEventId", "originalStartTime"] {
            assert!(e.get(gone).is_none(), "{case} {day} {gone}");
        }
    }
}

#[tokio::test]
async fn m1_m3_m5_m9_m10_a_moved_start_drops_every_exception() {
    let hour = times("2027-01-26", 10, "Europe/Prague");
    let nine = |day: &str| format!("2027{day}T090000Z");
    let hours = ["0126", "0202", "0209", "0216"].map(nine);
    let hours = hours.each_ref().map(String::as_str);
    all_dropped(COUNT, hour.clone(), hours, "M1").await;
    let day = times("2027-01-27", 9, "Europe/Prague");
    let days = [
        "20270127T080000Z",
        "20270203T080000Z",
        "20270210T080000Z",
        "20270217T080000Z",
    ];
    all_dropped(COUNT, day, days, "M3").await;
    let zone = times("2027-01-26", 9, "America/New_York");
    let zones = [
        "20270126T140000Z",
        "20270202T140000Z",
        "20270209T140000Z",
        "20270216T140000Z",
    ];
    all_dropped(COUNT, zone, zones, "M5").await;
    all_dropped(UNTIL, hour.clone(), hours, "M9").await;
    let along = with_rule(hour, "RRULE:FREQ=WEEKLY;UNTIL=20270223T090000Z");
    all_dropped(UNTIL, along, hours, "M10").await;
}

#[tokio::test]
async fn m2_the_exceptions_hold_again_under_the_new_ids() {
    let f = Fake::with_exceptions(COUNT).await;
    let moved = times("2027-01-26", 10, "Europe/Prague");
    assert_eq!(f.patch("", None, moved).await.status, 200);
    f.exceptions("T090000Z").await;
    let e = f.shows("20270202T090000Z").await;
    assert_eq!(e, "confirmed 2027-02-02T13:00:00Z series");
    assert_eq!(f.get("20270209T090000Z").await["status"], "cancelled");
    let e = f.shows("20270216T090000Z").await;
    assert_eq!(e, "confirmed 2027-02-16T09:00:00Z renamed");
}

#[tokio::test]
async fn m4_another_rule_keeps_the_exceptions_whose_original_start_stays() {
    let f = Fake::with_exceptions(COUNT).await;
    let rule = with_rule(json!({}), "RRULE:FREQ=WEEKLY;INTERVAL=2;COUNT=5");
    assert_eq!(f.patch("", None, rule).await.status, 200);
    let kept = f.get("20270209T080000Z").await;
    assert_eq!(kept["status"], "cancelled");
    assert!(kept.get("originalStartTime").is_some(), "{kept}");
    for day in ["02", "16"] {
        let e = f.get(&format!("202702{day}T080000Z")).await;
        assert_eq!(e["status"], "cancelled", "{day}");
        assert!(e.get("originalStartTime").is_none(), "{day}");
    }
    let e = f.shows("20270323T080000Z").await;
    assert_eq!(e, "confirmed 2027-03-23T08:00:00Z series");
}

#[tokio::test]
async fn m6_m7_m8_another_end_of_the_rule_keeps_every_exception() {
    for (case, before, after) in [
        ("M6", COUNT, "RRULE:FREQ=WEEKLY;COUNT=4"),
        ("M7", COUNT, "RRULE:FREQ=WEEKLY;COUNT=8"),
        ("M8", UNTIL, "RRULE:FREQ=WEEKLY;UNTIL=20270223"),
    ] {
        let f = Fake::with_exceptions(before).await;
        let r = f.patch("", None, with_rule(json!({}), after)).await;
        assert_eq!(r.status, 200, "{case}");
        let e = f.shows("20270202T080000Z").await;
        assert_eq!(e, "confirmed 2027-02-02T13:00:00Z series", "{case}");
        let cancelled = f.get("20270209T080000Z").await;
        assert_eq!(cancelled["status"], "cancelled", "{case}");
        assert_eq!(cancelled["recurringEventId"], SERIES, "{case}");
        assert_eq!(cancelled["etag"], r.json["etag"], "{case}");
        let e = f.shows("20270216T080000Z").await;
        assert_eq!(e, "confirmed 2027-02-16T08:00:00Z renamed", "{case}");
    }
}
