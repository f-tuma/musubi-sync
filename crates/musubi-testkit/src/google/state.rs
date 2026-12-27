//! What the fake Google stores, and how a request enters it.

use std::collections::BTreeMap;
use std::sync::{Arc, MutexGuard};

use axum::body::Body;
use axum::extract::State as AxState;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::answer::{error, oauth_error, rpc_error};
use super::faults::{Endpoint, Quirk};
use super::instance::still_occurs;
use super::push::notice;
use super::{Calendar, Change, Ev, InFlight, Inner, State, Waiting, jittered, write};

impl Inner {
    /// Panics once the fake is broken ([`crate::served::Log::check`]).
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.served.check();
        // Every mutation completes under the lock; a panicking test leaves it consistent.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn now(&self, version: u64) -> Timestamp {
        logical(self.config.epoch, version)
    }

    pub(super) fn put_event(&self, calendar: &str, event: Value) -> String {
        let mut s = self.lock();
        let id = s.put(self.config.epoch, calendar, event);
        let cal = s.resolve(calendar);
        self.notify(&mut s, &cal);
        id
    }

    pub(super) fn delete_event(&self, calendar: &str, id: &str) {
        let mut s = self.lock();
        let cal = s.resolve(calendar);
        let epoch = self.config.epoch;
        let ev = s
            .calendars
            .get(&cal)
            .expect("unknown calendar")
            .events
            .get(id)
            .expect("unknown event");
        if is_cancelled(&ev.body) {
            return;
        }
        let mut body = ev.body.clone();
        body["status"] = json!("cancelled");
        s.put(epoch, &cal, body);
        self.notify(&mut s, &cal);
    }

    pub(super) fn apply(&self, change: &Change) {
        match change {
            Change::Put { calendar, event } => {
                self.put_event(calendar, event.clone());
            }
            Change::Delete { calendar, id } => self.delete_event(calendar, id),
            Change::ExpireSyncTokens { calendar } => {
                let mut s = self.lock();
                s.version += 1;
                let v = s.version;
                let cal = s.resolve(calendar);
                s.calendars
                    .get_mut(&cal)
                    .expect("unknown calendar")
                    .min_sync = v;
            }
            Change::AddCalendar { entry } => {
                let id = entry["id"].as_str().expect("calendar entry needs an id");
                let mut s = self.lock();
                let n = s.calendars.len();
                s.add_calendar(id, entry.clone(), n);
            }
            Change::RemoveCalendar { id } => {
                let mut s = self.lock();
                let cal = s.resolve(id);
                s.calendars.remove(&cal);
                s.channels.retain(|_, c| c.calendar != cal);
            }
        }
    }

    /// Queues an `exists` notification for every live channel on `cal`.
    pub(super) fn notify(&self, s: &mut State, cal: &str) {
        s.prune_channels();
        for (id, ch) in s.channels.iter_mut().filter(|(_, c)| c.calendar == cal) {
            ch.number += 1;
            let _ = self.notices.send(notice(id, ch, "exists"));
        }
    }

    /// Common prologue of every route: log, latency, scripted fault, auth.
    pub(super) async fn enter(
        &self,
        endpoint: Endpoint,
        req: String,
        headers: &HeaderMap,
    ) -> Result<(), Response> {
        let (latency, hold) = {
            let mut s = self.lock();
            s.requests.push(req);
            let hold = match &mut s.hold_next {
                Some((e, n, release)) if *n > 0 && e.covers(endpoint) => {
                    *n -= 1;
                    Some(release.subscribe())
                }
                _ => None,
            };
            s.draws += 1;
            let (latency, jitter) = s
                .latencies
                .iter()
                .find(|(e, ..)| e.covers(endpoint))
                .map_or((s.latency, s.jitter), |&(_, l, j)| (l, j));
            (jittered(latency, jitter, s.draws), hold)
        };
        let dropped = {
            let _counted = InFlight::enter(&self.gate);
            if !latency.is_zero() {
                tokio::time::sleep(latency).await;
            }
            if let Some(mut hold) = hold {
                let _waiting = Waiting::enter(&self.gate.waiting);
                // Nothing is sent: it ends when the sender is dropped.
                let _ = hold.changed().await;
            }
            // Only writes are held (and dropped), as the fake DAV's gate does.
            let write = Endpoint::AnyWrite.covers(endpoint);
            if write {
                let mut held = self.gate.held.subscribe();
                if *held.borrow() {
                    let _waiting = Waiting::enter(&self.gate.waiting);
                    // The sender lives in `self`.
                    held.wait_for(|h| !h).await.expect("gate alive");
                }
            }
            // Read while counted: `drop_held` waits for the count to reach 0.
            write && self.gate.dropping.load(std::sync::atomic::Ordering::SeqCst)
        };
        if dropped {
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "global",
                "backendError",
                "dropped while held",
            ));
        }
        let mut s = self.lock();
        if let Some(f) = s
            .faults
            .iter_mut()
            .find(|(e, _, n)| *n > 0 && e.covers(endpoint))
        {
            f.2 -= 1;
            let fault = f.1.clone();
            s.faults.retain(|(_, _, n)| *n > 0);
            let status =
                StatusCode::from_u16(fault.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp = match fault.rpc_status {
                _ if endpoint == Endpoint::Token => {
                    oauth_error(status, fault.reason, fault.message)
                }
                Some(_) => rpc_error(&fault),
                None => error(status, fault.domain, fault.reason, fault.message),
            };
            if let Some(secs) = fault.retry_after {
                resp.headers_mut().insert(
                    header::RETRY_AFTER,
                    secs.to_string().parse().expect("digits"),
                );
            }
            return Err(resp);
        }
        if endpoint == Endpoint::Token {
            return Ok(());
        }
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        match bearer {
            Some(t) if s.access_tokens.contains(t) => Ok(()),
            _ => Err(error(
                StatusCode::UNAUTHORIZED,
                "global",
                "authError",
                "Invalid Credentials",
            )),
        }
    }
}

/// Holds an answer while [`FakeGoogle::hold_answers`] is on, after its
/// handler ran.
pub(super) async fn hold_answer(
    AxState(g): AxState<Arc<Inner>>,
    req: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let resp = next.run(req).await;
    let mut held = g.gate.answers.subscribe();
    let write = resp.extensions().get::<write::Committed>().is_some();
    let _answering = write.then(|| Waiting::enter(&g.gate.answering));
    // The sender lives in `g`.
    held.wait_for(|h| !h).await.expect("gate alive");
    resp
}

/// How a series and its occurrences follow each other, as measured on live
/// Google (`docs/research/google-series-move.md`).
impl Calendar {
    /// A write of an occurrence gives its live series the same new etag, and
    /// a delta lists both (E2).
    fn occurrence_written(&mut self, series: &str, v: u64) {
        let live = |e: &&mut Ev| !is_cancelled(&e.body) && e.body.get("recurrence").is_some();
        let Some(m) = self.events.get_mut(series).filter(live) else {
            return;
        };
        m.version = v;
        m.body["etag"] = json!(etag(v));
        self.share_etag(series, v);
    }

    /// A write of a live series: a changed or cancelled occurrence stays one
    /// while its original start is an occurrence of the series (M4, M6, M7,
    /// M8); any other is dropped (M1, M3, M5, M9, M10): its id answers as
    /// `cancelled` with its last content and no longer names the series.
    fn series_written(&mut self, id: &str, old: Option<&Ev>, v: u64) {
        let new = self.events[id].body.clone();
        if is_cancelled(&new) || new.get("recurrence").is_none() {
            return;
        }
        let moved = old.is_some_and(|old| {
            ["start", "end", "recurrence"]
                .iter()
                .any(|k| old.body[k] != new[k])
        });
        let unlisted = self.quirks.contains(&Quirk::DroppedExceptionsUnlisted);
        if moved {
            let of_series = |e: &&mut Ev| e.body["recurringEventId"] == id;
            for e in self.events.values_mut().filter(of_series) {
                if still_occurs(&new, &e.body) {
                    continue;
                }
                if !unlisted {
                    e.version = v;
                }
                let o = e.body.as_object_mut().expect("an event");
                o.remove("recurringEventId");
                o.remove("originalStartTime");
                o.insert("status".into(), json!("cancelled"));
                o.insert("etag".into(), json!(etag(v)));
            }
        }
        self.share_etag(id, v);
    }

    /// Every occurrence has the etag of its series (E1).
    fn share_etag(&mut self, series: &str, v: u64) {
        for e in self.events.values_mut() {
            if e.body["recurringEventId"] == series {
                e.body["etag"] = json!(etag(v));
            }
        }
    }
}

impl State {
    /// Resolves the `primary` alias.
    pub(super) fn resolve(&self, cal: &str) -> String {
        if cal == "primary" {
            self.primary.clone()
        } else {
            cal.to_owned()
        }
    }

    /// Google forgets expired channels: their ids are free again.
    pub(super) fn prune_channels(&mut self) {
        let now = Timestamp::now();
        self.channels.retain(|_, c| c.expiration > now);
    }

    pub(super) fn calendar(&self, cal: &str) -> Option<&Calendar> {
        self.calendars.get(&self.resolve(cal))
    }

    pub(super) fn issue_access(&mut self) -> String {
        self.issued += 1;
        let t = format!("ya29.fake-access-{}", self.issued);
        self.access_tokens.insert(t.clone());
        t
    }

    pub(super) fn add_calendar(&mut self, id: &str, mut entry: Value, n: usize) {
        self.version += 1;
        let defaults = json!({
            "kind": "calendar#calendarListEntry",
            "etag": etag(self.version),
            "id": id,
            "summary": id,
            "timeZone": "UTC",
            "colorId": "14",
            "backgroundColor": "#9fe1e7",
            "foregroundColor": "#000000",
            "selected": true,
            "accessRole": "owner",
            "defaultReminders": [],
            "conferenceProperties": { "allowedConferenceSolutionTypes": ["hangoutsMeet"] },
        });
        merge_defaults(&mut entry, defaults);
        self.calendars.insert(
            id.to_owned(),
            Calendar {
                entry,
                events: BTreeMap::new(),
                min_sync: 0,
                quirks: Vec::new(),
                changed: self.version,
                resource_id: format!("fake-resource-{n}"),
            },
        );
    }

    /// Stamps and stores an event; returns its id.
    pub(super) fn put(&mut self, epoch: Timestamp, calendar: &str, mut event: Value) -> String {
        assert!(event.is_object(), "event must be a JSON object");
        let cal_id = self.resolve(calendar);
        self.version += 1;
        let v = self.version;
        let primary = self.primary.clone();
        let cal = self.calendars.get_mut(&cal_id).expect("unknown calendar");
        let cal_zone = cal.entry["timeZone"]
            .as_str()
            .and_then(|z| TimeZone::get(z).ok())
            .unwrap_or(TimeZone::UTC);
        let id = match event["id"].as_str() {
            Some(id) => id.to_owned(),
            None => b32hex(v.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        };
        let old = cal.events.get(&id);
        let created = old
            .and_then(|e| e.body.get("created").cloned())
            .unwrap_or_else(|| json!(logical(epoch, v).to_string()));
        let mut span = event_span(&event);
        if is_cancelled(&event) {
            // Google keeps only identity for deleted events and cancelled instances.
            span = span.or_else(|| old.and_then(|e| e.span));
            let mut t = json!({ "kind": "calendar#event", "etag": etag(v), "id": id, "status": "cancelled" });
            for k in ["recurringEventId", "originalStartTime"] {
                if let Some(x) = event.get(k) {
                    t[k] = x.clone();
                }
            }
            event = t;
        } else {
            assert!(
                when(&event["start"]).is_some(),
                "event {id}: start needs a date, a dateTime with an offset, or a dateTime \
                 with a known timeZone; got {}",
                event["start"]
            );
            let uid = event["recurringEventId"].as_str().unwrap_or(&id).to_owned();
            event["kind"] = json!("calendar#event");
            event["etag"] = json!(etag(v));
            event["id"] = json!(id);
            event["created"] = created;
            event["updated"] = json!(logical(epoch, v).to_string());
            merge_defaults(
                &mut event,
                json!({
                    "status": "confirmed",
                    "htmlLink": format!("https://www.google.com/calendar/event?eid={id}"),
                    "iCalUID": format!("{uid}@google.com"),
                    "sequence": 0,
                    "creator": { "email": primary, "self": true },
                    "organizer": { "email": primary, "self": true },
                    "reminders": { "useDefault": true },
                    "eventType": "default",
                }),
            );
        }
        live_times(&mut event, &cal_zone);
        // A deleted series cancels its changed occurrences, which deltas then
        // report as cancelled instances (seen on live Google).
        let exceptions: Vec<Value> =
            match is_cancelled(&event) && event.get("recurringEventId").is_none() {
                true => cal
                    .events
                    .values()
                    .filter(|e| e.body["recurringEventId"] == id.as_str() && !is_cancelled(&e.body))
                    .map(|e| {
                        let mut body = e.body.clone();
                        body["status"] = json!("cancelled");
                        body
                    })
                    .collect(),
                false => Vec::new(),
            };
        let series = event["recurringEventId"].as_str().map(str::to_owned);
        let old = cal.events.insert(
            id.clone(),
            Ev {
                body: event,
                version: v,
                span,
            },
        );
        cal.changed = v;
        match series {
            Some(series) => cal.occurrence_written(&series, v),
            None => cal.series_written(&id, old.as_ref(), v),
        }
        for body in exceptions {
            self.put(epoch, &cal_id, body);
        }
        id
    }
}

/// Times as live Google returns them (K8): every `dateTime` with the
/// calendar zone's offset, whatever its `timeZone` says, and
/// `originalStartTime` with a `timeZone`.
fn live_times(event: &mut Value, cal_zone: &TimeZone) {
    for k in ["start", "end", "originalStartTime"] {
        let Some(t) = event.get_mut(k) else { continue };
        if t.get("dateTime").is_none() {
            continue;
        }
        if let Some(at) = when(t) {
            t["dateTime"] = json!(at.display_with_offset(cal_zone.to_offset(at)).to_string());
        }
    }
    let zone = event["start"]["timeZone"].as_str().map(str::to_owned);
    if let Some(t) = event.get_mut("originalStartTime")
        && t.get("dateTime").is_some()
        && t.get("timeZone").is_none()
    {
        let name = zone.unwrap_or_else(|| cal_zone.iana_name().unwrap_or("UTC").to_owned());
        t["timeZone"] = json!(name);
    }
}

/// What a list or a delta says of an event: only the identity of a deleted
/// one. `events.get` still has the last content of a dropped occurrence (M1).
pub(super) fn listed(body: &Value) -> Value {
    let mut body = body.clone();
    if is_cancelled(&body) {
        let keep = [
            "kind",
            "etag",
            "id",
            "status",
            "recurringEventId",
            "originalStartTime",
        ];
        let o = body.as_object_mut().expect("an event");
        o.retain(|k, _| keep.contains(&k.as_str()));
    }
    body
}

pub(super) fn is_cancelled(body: &Value) -> bool {
    body["status"] == "cancelled"
}

/// Adds the fields of `defaults` that `v` lacks.
pub(super) fn merge_defaults(v: &mut Value, defaults: Value) {
    if let (Some(v), Value::Object(d)) = (v.as_object_mut(), defaults) {
        for (k, x) in d {
            v.entry(k).or_insert(x);
        }
    }
}

pub(super) fn logical(epoch: Timestamp, version: u64) -> Timestamp {
    epoch + SignedDuration::from_millis(i64::try_from(version).unwrap_or(i64::MAX))
}

/// Google's etag shape: a quoted decimal number.
pub(super) fn etag(version: u64) -> String {
    format!("\"{}\"", 3_500_000_000_000_000u64 + version)
}

/// Lowercase base32hex (RFC 4648), as Google event ids use.
pub(super) fn b32hex(mut n: u64) -> String {
    const A: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    let mut s = Vec::with_capacity(13);
    for _ in 0..13 {
        s.push(A[(n & 31) as usize]);
        n >>= 5;
    }
    String::from_utf8(s).expect("ascii")
}

/// The instant of an event time (`start`, `end`, `originalStartTime`). A
/// `dateTime` without an offset is local time in its `timeZone`; a `date` is
/// read as UTC midnight (a documented deviation).
pub(super) fn when(v: &Value) -> Option<Timestamp> {
    if let Some(s) = v["dateTime"].as_str() {
        if let Ok(t) = s.parse() {
            return Some(t);
        }
        let local: jiff::civil::DateTime = s.parse().ok()?;
        let tz = TimeZone::get(v["timeZone"].as_str()?).ok()?;
        return local.to_zoned(tz).ok().map(|z| z.timestamp());
    }
    let d: Date = v["date"].as_str()?.parse().ok()?;
    d.to_zoned(TimeZone::UTC).ok().map(|z| z.timestamp())
}

/// `start`/`end` of an event as an interval; a series is unbounded. A
/// cancelled instance spans one second at its `originalStartTime`.
fn event_span(body: &Value) -> Option<(Timestamp, Option<Timestamp>)> {
    if let Some(start) = when(&body["start"]) {
        let end = if body.get("recurrence").is_some() {
            None
        } else {
            Some(when(&body["end"]).unwrap_or(start))
        };
        return Some((start, end));
    }
    let t = when(&body["originalStartTime"])?;
    Some((t, Some(t + SignedDuration::from_secs(1))))
}
