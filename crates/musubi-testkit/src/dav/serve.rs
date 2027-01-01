//! Requests of the fake DAV server: faults, credentials, and the methods on one
//! object.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request as AxRequest, State as AxState};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::props::propfind;
use super::report::report_;
use super::state::{Res, resolve, split_object};
use super::xml::{parse, pct_decode};
use super::{Collection, Cx, Fault, Host, Inner, Kind, Profile, Request, State};

pub(super) async fn handle(
    AxState((inner, host)): AxState<(Arc<Inner>, Host)>,
    req: AxRequest,
) -> Response {
    let write = matches!(*req.method(), Method::PUT | Method::DELETE);
    let resp = answer(Arc::clone(&inner), host, req).await;
    if write && resp.status().is_success() {
        inner.gate.answer().await;
    }
    resp
}

async fn answer(inner: Arc<Inner>, host: Host, req: AxRequest) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method.as_str().to_owned();
    let path = pct_decode(parts.uri.path());
    let path_q = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let headers = parts.headers;
    let body = match axum::body::to_bytes(body, 8 << 20).await {
        Ok(b) => b,
        Err(_) => return status(StatusCode::PAYLOAD_TOO_LARGE),
    };
    let xml_body = method == "PROPFIND" || method == "REPORT";
    let doc = if !xml_body || body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        match std::str::from_utf8(&body)
            .map_err(|e| e.to_string())
            .and_then(parse)
        {
            Ok(d) => Some(d),
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("unreadable XML: {e}")).into_response();
            }
        }
    };
    let report = (method == "REPORT")
        .then(|| doc.as_ref().map(|d| d.name.clone()))
        .flatten();
    let (latency, hold, fault) = {
        let mut s = inner.lock();
        s.requests.push(Request {
            host,
            method: method.clone(),
            path: path_q.clone(),
            depth: headers
                .get("depth")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            report: report.clone(),
            auth: headers.contains_key(header::AUTHORIZATION),
            if_match: header_str(&headers, header::IF_MATCH).map(str::to_owned),
            if_none_match: header_str(&headers, header::IF_NONE_MATCH).map(str::to_owned),
        });
        s.draws += 1;
        let (latency, jitter) = s
            .latencies
            .iter()
            .find(|(r, ..)| r.matches(&method, &path, report.as_deref()))
            .map_or((s.latency, s.jitter), |&(_, l, j)| (l, j));
        let latency = crate::google::jittered(latency, jitter, s.draws);
        let hold = match &mut s.hold_next {
            Some((r, n, release)) if *n > 0 && r.matches(&method, &path, report.as_deref()) => {
                *n -= 1;
                Some(release.subscribe())
            }
            _ => None,
        };
        (latency, hold, s.fault(&method, &path, report.as_deref()))
    };
    tokio::time::sleep(latency).await;
    if let Some(hold) = hold {
        inner.gate.wait(hold).await;
    }
    if (method == "PUT" || method == "DELETE") && !inner.gate.pass().await {
        return status(StatusCode::SERVICE_UNAVAILABLE);
    }
    let later = match strike(&inner, &path_q, fault).await {
        Ok(later) => later,
        Err(r) => return r,
    };
    if host == Host::Outside {
        return status(StatusCode::NOT_FOUND);
    }
    if path == "/.well-known/caldav" || path == "/.well-known/carddav" {
        let mut r = status(StatusCode::MOVED_PERMANENTLY);
        r.headers_mut()
            .insert(header::LOCATION, "/".parse().expect("valid"));
        return r;
    }
    let mut s = inner.lock();
    if !inner.authorized(&s, &headers) {
        let mut r = status(StatusCode::UNAUTHORIZED);
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, BASIC.parse().expect("valid"));
        return r;
    }
    let cx = Cx {
        inner: &inner,
        host,
    };
    match parts.method {
        Method::GET | Method::HEAD => get(&cx, &s, &path, parts.method == Method::HEAD),
        Method::OPTIONS => options(),
        _ if method == "PROPFIND" => {
            let depth = headers
                .get("depth")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("infinity");
            propfind(&cx, &s, &path, depth != "0", doc.as_ref())
        }
        _ if method == "REPORT" => match doc {
            Some(d) => {
                let depth = headers.get("depth").and_then(|v| v.to_str().ok());
                report_(
                    &cx,
                    &mut s,
                    &path,
                    depth,
                    &d,
                    later.truncate,
                    later.before_multiget,
                )
            }
            None => (StatusCode::BAD_REQUEST, "REPORT needs a body").into_response(),
        },
        Method::PUT | Method::DELETE => {
            if let Some((p, v)) = later.stale {
                s.edit(&path, &p, &v);
            }
            let r = if parts.method == Method::PUT {
                put(&cx, &mut s, &path, &headers, &body)
            } else {
                delete(&cx, &mut s, &path, &headers)
            };
            if let Some((p, v)) = later.rewrite.filter(|_| r.status().is_success()) {
                s.edit(&path, &p, &v);
            }
            drop(s);
            if later.lost {
                crate::served::lose_answer();
            }
            r
        }
        _ => status(StatusCode::METHOD_NOT_ALLOWED),
    }
}

/// What a fault does to a request that is answered after all.
#[derive(Default)]
struct Later {
    truncate: Option<usize>,
    before_multiget: Option<Fault>,
    lost: bool,
    stale: Option<(String, String)>,
    rewrite: Option<(String, String)>,
}

/// Applies the scripted fault: the answer it gives itself (`Err`), or what it
/// leaves to the handler.
async fn strike(inner: &Inner, path_q: &str, fault: Option<Fault>) -> Result<Later, Response> {
    let mut later = Later::default();
    match fault {
        Some(Fault::Status {
            status: code,
            retry_after,
        }) => {
            let mut r = status(code_of(code));
            if let Some(s) = retry_after {
                r.headers_mut().insert(header::RETRY_AFTER, s.into());
            }
            if code == 401 {
                r.headers_mut()
                    .insert(header::WWW_AUTHENTICATE, BASIC.parse().expect("valid"));
            }
            return Err(r);
        }
        Some(Fault::InvalidSyncToken { status: code }) => {
            return Err(dav_error(code_of(code), "valid-sync-token"));
        }
        Some(Fault::Redirect { status: code, to }) => {
            let mut r = status(code_of(code));
            let location = format!("{}{path_q}", inner.bases[&to]);
            r.headers_mut()
                .insert(header::LOCATION, location.parse().expect("valid"));
            return Err(r);
        }
        Some(Fault::Garbage) => {
            return Err(xml(
                StatusCode::MULTI_STATUS,
                "<D:multistatus xmlns:D=\"DAV:\"><D:resp".into(),
            ));
        }
        Some(Fault::Delay(d)) => tokio::time::sleep(d).await,
        Some(Fault::Truncate(n)) => later.truncate = Some(n),
        Some(
            f @ (Fault::ChangeBeforeMultiget
            | Fault::DeleteBeforeMultiget
            | Fault::AnswerMember { .. }),
        ) => later.before_multiget = Some(f),
        Some(Fault::TimeoutAfterCommit) => later.lost = true,
        Some(Fault::StaleValidator { property, value }) => later.stale = Some((property, value)),
        Some(Fault::Rewrite { property, value }) => later.rewrite = Some((property, value)),
        None => {}
    }
    Ok(later)
}

/// The answer to `OPTIONS`.
fn options() -> Response {
    let mut r = status(StatusCode::OK);
    let h = r.headers_mut();
    h.insert(
        "dav",
        "1, 2, 3, calendar-access, addressbook"
            .parse()
            .expect("valid"),
    );
    h.insert(
        header::ALLOW,
        "OPTIONS, GET, HEAD, PROPFIND, REPORT, PUT, DELETE"
            .parse()
            .expect("valid"),
    );
    r
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `If-Match` / `If-None-Match` of a write as the profile treats them: the
/// error answer, or `None` to go ahead.
fn precondition(
    profile: Profile,
    card: bool,
    method: &Method,
    headers: &HeaderMap,
    current: Option<&str>,
    exists: bool,
) -> Option<Response> {
    let if_match = header_str(headers, header::IF_MATCH);
    let if_none = header_str(headers, header::IF_NONE_MATCH);
    let matches = |m: &str| if m == "*" { exists } else { current == Some(m) };
    let failed = || Some(status(StatusCode::PRECONDITION_FAILED));
    match (profile, card) {
        (Profile::Generic, _) => {
            if if_none == Some("*") && exists || if_match.is_some_and(|m| !matches(m)) {
                return failed();
            }
        }
        // Stars mean nothing on iCloud CalDAV (K13b 4.2).
        (Profile::Icloud, false) => {
            if if_match.is_some_and(|m| m != "*" && !matches(m)) {
                return failed();
            }
        }
        // iCloud CardDAV `DELETE` ignores `If-Match` (T14 3.2).
        (Profile::Icloud, true) if *method == Method::DELETE => {}
        (Profile::Icloud, true) => {
            if if_none == Some("*") && exists {
                return Some((StatusCode::FORBIDDEN, "Forbidden").into_response());
            }
            match if_match {
                Some("*") if exists => return failed(),
                Some("*") => return Some(status(StatusCode::NOT_FOUND)),
                Some(m) if !matches(m) => {
                    return Some(
                        (StatusCode::PRECONDITION_FAILED, "Persist Error").into_response(),
                    );
                }
                _ => {}
            }
        }
    }
    None
}

fn put(cx: &Cx<'_>, s: &mut State, path: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    let profile = cx.inner.config.profile;
    let (col, name) = split_object(path);
    let Some(c) = s.collections.get(col) else {
        // RFC 4918 9.7.1: the parent collection is missing.
        return status(StatusCode::CONFLICT);
    };
    if name.is_empty() {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }
    let card = match c.kind {
        Kind::Calendar(_) => false,
        Kind::AddressBook => true,
        _ => return status(StatusCode::FORBIDDEN),
    };
    let begin = if card {
        "BEGIN:VCARD"
    } else {
        "BEGIN:VCALENDAR"
    };
    let Some(text) = std::str::from_utf8(body).ok().filter(|t| t.contains(begin)) else {
        return status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    };
    let existing = c.objects.get(name).filter(|o| o.body.is_some());
    let exists = existing.is_some();
    let current = existing.and_then(|o| c.etag(o));
    if let Some(r) = precondition(
        profile,
        card,
        &Method::PUT,
        headers,
        current.as_deref(),
        exists,
    ) {
        return r;
    }
    let stored = if profile == Profile::Icloud && !card {
        icloud_timezones(text)
    } else {
        text.to_owned()
    };
    s.store(col, name, stored);
    let c = &s.collections[col];
    let tag = c.etag(&c.objects[name]);
    let mut r = match (exists, profile == Profile::Icloud && card) {
        (true, _) => status(StatusCode::NO_CONTENT),
        (false, true) => (StatusCode::CREATED, "Created").into_response(),
        (false, false) => status(StatusCode::CREATED),
    };
    if let Some(e) = tag {
        r.headers_mut()
            .insert(header::ETAG, e.parse().expect("valid"));
    }
    r
}

fn delete(cx: &Cx<'_>, s: &mut State, path: &str, headers: &HeaderMap) -> Response {
    let profile = cx.inner.config.profile;
    let (col, name) = split_object(path);
    let Some(c) = s.collections.get(col).filter(|_| !name.is_empty()) else {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    };
    let card = c.kind == Kind::AddressBook;
    let existing = c.objects.get(name).filter(|o| o.body.is_some());
    let exists = existing.is_some();
    let current = existing.and_then(|o| c.etag(o));
    if let Some(r) = precondition(
        profile,
        card,
        &Method::DELETE,
        headers,
        current.as_deref(),
        exists,
    ) {
        return r;
    }
    if exists {
        s.tombstone(col, name);
    } else if !(profile == Profile::Icloud && card) {
        return status(StatusCode::NOT_FOUND);
    }
    status(StatusCode::NO_CONTENT)
}

/// iCloud's rewrite of a stored calendar (T14 4.2): every `VTIMEZONE`
/// without `X-LIC-LOCATION` becomes a longer one with it (an extra
/// historical `STANDARD` at the zone's first `TZOFFSETFROM`), moved to the
/// end. Anything else stays byte for
/// byte; a body without such a `VTIMEZONE` is unchanged.
fn icloud_timezones(body: &str) -> String {
    let mut kept = Vec::new();
    let mut moved = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in body.lines() {
        match &mut block {
            Some(b) => {
                b.push(line);
                if line == "END:VTIMEZONE" {
                    let b = block.take().expect("open block");
                    if b.iter().any(|l| l.starts_with("X-LIC-LOCATION")) {
                        kept.extend(b.into_iter().map(str::to_owned));
                    } else {
                        moved.push(b);
                    }
                }
            }
            None if line == "BEGIN:VTIMEZONE" => block = Some(vec![line]),
            None => kept.push(line.to_owned()),
        }
    }
    if moved.is_empty() {
        return body.to_owned();
    }
    let end = kept
        .iter()
        .rposition(|l| l == "END:VCALENDAR")
        .unwrap_or(kept.len());
    let mut zones = Vec::new();
    for b in moved {
        let offset = b
            .iter()
            .find_map(|l| l.strip_prefix("TZOFFSETFROM:"))
            .unwrap_or("+0000")
            .to_owned();
        for l in b {
            zones.push(l.to_owned());
            if let Some(id) = l.strip_prefix("TZID:") {
                zones.push(format!("X-LIC-LOCATION:{id}"));
                zones.extend([
                    "BEGIN:STANDARD".to_owned(),
                    "DTSTART:18500101T000000".to_owned(),
                    format!("TZOFFSETFROM:{offset}"),
                    format!("TZOFFSETTO:{offset}"),
                    "TZNAME:LMT".to_owned(),
                    "END:STANDARD".to_owned(),
                ]);
            }
        }
    }
    kept.splice(end..end, zones);
    let mut out = kept.join("\r\n");
    out.push_str("\r\n");
    out
}

const BASIC: &str = "Basic realm=\"musubi-fake-dav\"";

fn code_of(code: u16) -> StatusCode {
    StatusCode::from_u16(code).expect("valid status")
}

pub(super) fn status(code: StatusCode) -> Response {
    (code, Body::empty()).into_response()
}

pub(super) fn xml(code: StatusCode, body: String) -> Response {
    let mut r = (code, body).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/xml; charset=utf-8".parse().expect("valid"),
    );
    r
}

/// `<D:error><D:{condition}/></D:error>` (RFC 4918, 16).
pub(super) fn dav_error(code: StatusCode, condition: &str) -> Response {
    xml(
        code,
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:{condition}/></D:error>"
        ),
    )
}

fn get(cx: &Cx<'_>, s: &State, path: &str, head: bool) -> Response {
    let Some(Res::Object(col, name)) = resolve(cx.inner, s, path) else {
        return status(if resolve(cx.inner, s, path).is_some() {
            StatusCode::METHOD_NOT_ALLOWED
        } else {
            StatusCode::NOT_FOUND
        });
    };
    let c = &s.collections[&col];
    let o = &c.objects[&name];
    let body = if head {
        String::new()
    } else {
        o.body.clone().unwrap_or_default()
    };
    let mut r = (StatusCode::OK, body).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        content_type(c).parse().expect("valid"),
    );
    if let Some(e) = c.etag(o) {
        h.insert(header::ETAG, e.parse().expect("valid"));
    }
    r
}

pub(super) fn content_type(c: &Collection) -> &'static str {
    if c.kind == Kind::AddressBook {
        "text/vcard; charset=utf-8"
    } else {
        "text/calendar; charset=utf-8"
    }
}
