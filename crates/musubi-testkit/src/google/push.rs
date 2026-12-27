//! Push channels of the fake Google: watch, stop and the webhooks it sends.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State as AxState};
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::answer::{St, bad_request, error, not_found, ok, req_line};
use super::faults::{Endpoint, Quirk};
use super::{Channel, Delivery, Inner, Notice};

pub(super) fn notice(id: &str, ch: &Channel, state: &'static str) -> Notice {
    let mut headers = vec![
        ("x-goog-channel-id", id.to_owned()),
        ("x-goog-message-number", ch.number.to_string()),
        ("x-goog-resource-id", ch.resource_id.clone()),
        ("x-goog-resource-state", state.to_owned()),
        (
            "x-goog-resource-uri",
            format!(
                "https://www.googleapis.com/calendar/v3/calendars/{}/events?alt=json",
                ch.calendar
            ),
        ),
        (
            "x-goog-channel-expiration",
            jiff::fmt::rfc2822::DateTimePrinter::new()
                .timestamp_to_rfc9110_string(&ch.expiration)
                .unwrap_or_default(),
        ),
    ];
    if let Some(t) = &ch.token {
        headers.push(("x-goog-channel-token", t.clone()));
    }
    Notice {
        channel: id.to_owned(),
        address: ch.address.clone(),
        headers,
        state,
        number: ch.number,
    }
}

/// Sends notifications one at a time, in queue order.
pub(super) async fn deliver(inner: Arc<Inner>, mut rx: mpsc::UnboundedReceiver<Notice>) {
    while let Some(n) = rx.recv().await {
        let result = tokio::time::timeout(Duration::from_secs(5), post_empty(&n))
            .await
            .unwrap_or_else(|_| Err("timeout".into()));
        inner.lock().deliveries.push(Delivery {
            channel: n.channel,
            state: n.state.to_owned(),
            number: n.number,
            result,
        });
    }
}

/// `POST` with an empty body over plain HTTP/1.1.
async fn post_empty(n: &Notice) -> Result<u16, String> {
    if n.address.scheme_str() != Some("http") {
        return Err("the fake delivers only to http:// callbacks".into());
    }
    let authority = n
        .address
        .authority()
        .ok_or("callback without host")?
        .clone();
    // Hermetic: never reach a host outside this machine, whatever a test registers.
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !loopback {
        return Err(format!(
            "the fake delivers only to loopback callbacks, not {host}"
        ));
    }
    let port = authority.port_u16().unwrap_or(80);
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let path = n.address.path_and_query().map_or("/", |p| p.as_str());
    let mut req = Request::post(path)
        .header(header::HOST, authority.as_str())
        .header(header::CONTENT_LENGTH, "0");
    for (k, v) in &n.headers {
        req = req.header(*k, v);
    }
    let req = req.body(Body::empty()).map_err(|e| e.to_string())?;
    let resp = send.send_request(req).await.map_err(|e| e.to_string())?;
    Ok(resp.status().as_u16())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WatchRequest {
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    address: Option<String>,
    token: Option<String>,
    /// Milliseconds since the epoch; Google sends it as a string.
    expiration: Option<Value>,
    params: Option<BTreeMap<String, String>>,
}

pub(super) async fn watch(
    AxState(g): St,
    Path(cal): Path<String>,
    uri: Uri,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = g.enter(Endpoint::Watch, req_line("POST", &uri), &h).await {
        return r;
    }
    let Ok(w) = serde_json::from_slice::<WatchRequest>(&body) else {
        return bad_request("Parse Error");
    };
    let (Some(id), Some(address)) = (w.id, w.address) else {
        return error(StatusCode::BAD_REQUEST, "global", "required", "Required");
    };
    if !matches!(w.kind.as_deref(), Some("web_hook" | "webhook")) {
        return bad_request("Invalid channel type");
    }
    let Ok(address) = address.parse::<Uri>() else {
        return bad_request("Invalid address");
    };
    let requested = match w.expiration.as_ref().map(millis) {
        None => None,
        Some(Some(t)) => Some(t),
        Some(None) => return bad_request("Invalid expiration"),
    };
    let ttl = match w.params.as_ref().and_then(|p| p.get("ttl")) {
        None => g.config.default_watch_ttl,
        Some(v) => match v.parse() {
            Ok(secs) => Duration::from_secs(secs),
            Err(_) => return bad_request("Invalid ttl"),
        },
    };
    let now = Timestamp::now();
    let cap = |d: Duration| now + SignedDuration::try_from(d).unwrap_or(SignedDuration::MAX);
    let mut expiration = cap(ttl.min(g.config.max_watch_ttl));
    if let Some(t) = requested {
        expiration = expiration.min(t);
    }
    let mut s = g.lock();
    s.prune_channels();
    let cal_id = s.resolve(&cal);
    let Some(c) = s.calendars.get(&cal_id) else {
        return not_found();
    };
    if c.quirks.contains(&Quirk::RefuseWatch) {
        return error(
            StatusCode::BAD_REQUEST,
            "push",
            "pushNotSupportedForRequestedResource",
            "Push notifications are not supported by this resource.",
        );
    }
    if s.channels.contains_key(&id) {
        return bad_request("Channel id not unique");
    }
    let ch = Channel {
        calendar: cal_id.clone(),
        address,
        token: w.token.clone(),
        resource_id: c.resource_id.clone(),
        expiration,
        number: 1,
    };
    let mut resp = json!({
        "kind": "api#channel",
        "id": id,
        "resourceId": ch.resource_id,
        "resourceUri": format!("https://www.googleapis.com/calendar/v3/calendars/{cal_id}/events?alt=json"),
        "expiration": expiration.as_millisecond().to_string(),
    });
    if let Some(t) = &w.token {
        resp["token"] = json!(t);
    }
    let _ = g.notices.send(notice(&id, &ch, "sync"));
    s.channels.insert(id, ch);
    ok(resp)
}

fn millis(v: &Value) -> Option<Timestamp> {
    let ms = match v {
        Value::String(s) => s.parse().ok()?,
        v => v.as_i64()?,
    };
    Timestamp::from_millisecond(ms).ok()
}

pub(super) async fn stop(
    AxState(g): St,
    uri: Uri,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = g.enter(Endpoint::Stop, req_line("POST", &uri), &h).await {
        return r;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad_request("Parse Error");
    };
    let (Some(id), Some(res)) = (v["id"].as_str(), v["resourceId"].as_str()) else {
        return error(StatusCode::BAD_REQUEST, "global", "required", "Required");
    };
    let mut s = g.lock();
    s.prune_channels();
    if s.channels.get(id).is_none_or(|c| c.resource_id != res) {
        return error(
            StatusCode::NOT_FOUND,
            "global",
            "notFound",
            &format!("Channel '{id}' not found for project 'fake'"),
        );
    }
    s.channels.remove(id);
    StatusCode::NO_CONTENT.into_response()
}
