//! Calendar reads of the fake Google.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State as AxState};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::answer::{
    Params, St, bad_request, decode, encode, error, flag, invalid_page_token, max_results,
    not_found, ok, params, req_line,
};
use super::faults::{Endpoint, Quirk};
use super::instance::event_or_instance;
use super::state::{etag, is_cancelled, listed};
use super::{Calendar, DEFAULT_EVENTS_PAGE, Ev, Inner, MAX_EVENTS_PAGE};

#[derive(Serialize, Deserialize)]
struct SyncToken {
    cal: String,
    v: u64,
}

/// Where an `events.list` pass continues. Pages continue after the last id
/// served (keyset), so concurrent changes never shift a page.
#[derive(Serialize, Deserialize)]
struct PageToken {
    cal: String,
    /// `Some((since, until))` for a delta pass; `None` for a full or window read.
    delta: Option<(u64, u64)>,
    /// Version the read started at; its `nextSyncToken`.
    snapshot: u64,
    after: Option<String>,
    time_min: Option<Timestamp>,
    time_max: Option<Timestamp>,
    show_deleted: bool,
    /// Pages with items served so far in this pass.
    served: u32,
    /// The previous response of this pass was an empty page.
    empty: bool,
}

pub(super) async fn calendar_list(
    AxState(g): St,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
) -> Response {
    if let Err(r) = g
        .enter(Endpoint::CalendarList, req_line("GET", &uri), &h)
        .await
    {
        return r;
    }
    let p = match params(
        q,
        &[
            "maxResults",
            "pageToken",
            "showDeleted",
            "showHidden",
            "minAccessRole",
        ],
    ) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let size = match max_results(&p, 100, 250) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let s = g.lock();
    let start = match p.get("pageToken") {
        None => 0,
        Some(t) => match decode::<usize>(t) {
            Some(n) => n,
            None => return invalid_page_token(),
        },
    };
    let mut entries: Vec<&Calendar> = s.calendars.values().collect();
    entries.sort_by_key(|c| c.entry["id"] != s.primary.as_str());
    let items: Vec<Value> = entries
        .iter()
        .skip(start)
        .take(size)
        .map(|c| c.entry.clone())
        .collect();
    let mut body = json!({
        "kind": "calendar#calendarList",
        "etag": etag(s.version),
        "items": items,
    });
    if start + size < entries.len() {
        body["nextPageToken"] = json!(encode(&(start + size)));
    }
    ok(body)
}

pub(super) async fn events_list(
    AxState(g): St,
    Path(cal): Path<String>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
) -> Response {
    if let Err(r) = g
        .enter(Endpoint::EventsList, req_line("GET", &uri), &h)
        .await
    {
        return r;
    }
    events_list_inner(&g, &cal, q).unwrap_or_else(|r| r)
}

/// Where a read starts: the page token's place, the changes since the sync
/// token, or a full read.
fn read_position(
    p: &BTreeMap<String, String>,
    cal_id: &str,
    c: &Calendar,
    version: u64,
) -> Result<PageToken, Response> {
    let time = |k: &str| -> Result<Option<Timestamp>, Response> {
        p.get(k)
            .map(|v| v.parse().map_err(|_| bad_request(&format!("Invalid {k}"))))
            .transpose()
    };
    let gone = || {
        error(
            StatusCode::GONE,
            "global",
            "fullSyncRequired",
            "Sync token is no longer valid, a full sync is required.",
        )
    };
    Ok(match (p.get("pageToken"), p.get("syncToken")) {
        // Continuation: the token carries the query; other parameters are ignored.
        (Some(t), _) => {
            let pos: PageToken = decode(t)
                .filter(|t: &PageToken| t.cal == cal_id)
                .filter(|_| !c.quirks.contains(&Quirk::RejectPageTokens))
                .ok_or_else(invalid_page_token)?;
            let stale =
                |since| since < c.min_sync || c.quirks.contains(&Quirk::ExpireEverySyncToken);
            if pos.delta.is_some_and(|(since, _)| stale(since)) {
                return Err(gone());
            }
            pos
        }
        (None, Some(t)) => {
            if ["timeMin", "timeMax"].iter().any(|k| p.contains_key(*k)) {
                return Err(bad_request(
                    "syncToken cannot be combined with timeMin or timeMax",
                ));
            }
            let tok: SyncToken = decode(t)
                .filter(|t: &SyncToken| t.cal == cal_id && t.v >= c.min_sync)
                .filter(|_| !c.quirks.contains(&Quirk::ExpireEverySyncToken))
                .ok_or_else(gone)?;
            PageToken {
                cal: cal_id.to_owned(),
                delta: Some((tok.v, version)),
                snapshot: version,
                after: None,
                time_min: None,
                time_max: None,
                show_deleted: true,
                served: 0,
                empty: false,
            }
        }
        (None, None) => {
            let (time_min, time_max) = (time("timeMin")?, time("timeMax")?);
            if let (Some(a), Some(b)) = (time_min, time_max)
                && b <= a
            {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "calendar",
                    "timeRangeEmpty",
                    "The specified time range is empty.",
                ));
            }
            PageToken {
                cal: cal_id.to_owned(),
                delta: None,
                snapshot: version,
                after: None,
                time_min,
                time_max,
                show_deleted: flag(p, "showDeleted")?,
                served: 0,
                empty: false,
            }
        }
    })
}

fn events_list_inner(g: &Inner, cal: &str, q: Vec<(String, String)>) -> Result<Response, Response> {
    let p = params(
        q,
        &[
            "maxResults",
            "pageToken",
            "syncToken",
            "timeMin",
            "timeMax",
            "showDeleted",
            "singleEvents",
        ],
    )?;
    if flag(&p, "singleEvents")? {
        return Err(bad_request(
            "singleEvents=true is not supported by the fake",
        ));
    }
    let size = max_results(&p, DEFAULT_EVENTS_PAGE, MAX_EVENTS_PAGE)?
        .min(g.config.max_page_size.max(1) as usize);
    let s = g.lock();
    let cal_id = s.resolve(cal);
    let c = s.calendar(&cal_id).ok_or_else(not_found)?;
    let pos = read_position(&p, &cal_id, c, s.version)?;
    let mut body = json!({
        "kind": "calendar#events",
        "etag": etag(c.changed),
        "summary": c.entry["summary"],
        "description": "",
        "updated": g.now(c.changed).to_string(),
        "timeZone": c.entry["timeZone"],
        "accessRole": c.entry["accessRole"],
        "defaultReminders": c.entry["defaultReminders"],
        "items": [],
    });
    let every = g.config.empty_page_every;
    let empty_now = !pos.empty
        && if pos.served == 0 {
            g.config.empty_first_page
        } else {
            every > 0 && pos.served.is_multiple_of(every)
        };
    if empty_now {
        body["nextPageToken"] = json!(encode(&PageToken { empty: true, ..pos }));
        return Ok(ok(body));
    }
    let after = pos
        .after
        .as_deref()
        .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
    let mut rest = c
        .events
        .range::<str, _>((after, std::ops::Bound::Unbounded))
        .filter(|(_, e)| match pos.delta {
            // A key changed again after `until` drops out; the next delta from `until` has it.
            Some((since, until)) => e.version > since && e.version <= until,
            None => {
                // Cancelled instances of a live series are listed even without showDeleted.
                let visible = pos.show_deleted
                    || !is_cancelled(&e.body)
                    || e.body["recurringEventId"]
                        .as_str()
                        .and_then(|m| c.events.get(m))
                        .is_some_and(|m| !is_cancelled(&m.body));
                visible && overlaps(e.span, pos.time_min, pos.time_max)
            }
        });
    let page: Vec<(&String, &Ev)> = rest.by_ref().take(size).collect();
    let more = rest.next().is_some();
    body["items"] = page.iter().map(|(_, e)| listed(&e.body)).collect();
    if more {
        let next = PageToken {
            after: page.last().map(|(id, _)| (*id).clone()),
            served: pos.served + 1,
            empty: false,
            ..pos
        };
        body["nextPageToken"] = json!(encode(&next));
    } else if !c.quirks.contains(&Quirk::NoSyncToken) {
        let v = pos.delta.map_or(pos.snapshot, |(_, until)| until);
        body["nextSyncToken"] = json!(encode(&SyncToken { cal: cal_id, v }));
    }
    Ok(ok(body))
}

/// Google: `timeMin` bounds the end (exclusive), `timeMax` the start (exclusive).
fn overlaps(
    span: Option<(Timestamp, Option<Timestamp>)>,
    min: Option<Timestamp>,
    max: Option<Timestamp>,
) -> bool {
    if min.is_none() && max.is_none() {
        return true;
    }
    let Some((start, end)) = span else {
        return false;
    };
    min.is_none_or(|m| end.is_none_or(|e| e > m)) && max.is_none_or(|m| start < m)
}

pub(super) async fn events_get(
    AxState(g): St,
    Path((cal, id)): Path<(String, String)>,
    uri: Uri,
    h: HeaderMap,
) -> Response {
    if let Err(r) = g
        .enter(Endpoint::EventsGet, req_line("GET", &uri), &h)
        .await
    {
        return r;
    }
    let s = g.lock();
    match s.calendar(&cal).and_then(|c| event_or_instance(c, &id)) {
        Some(e) => ok(e),
        None => not_found(),
    }
}
