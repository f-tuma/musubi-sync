//! `REPORT`: sync-collection, calendar-query and multiget.

use std::fmt::Write as _;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::props::props_of;
use super::range::{bound, component, overlaps};
use super::serve::{dav_error, status, xml};
use super::state::{Res, resolve, split_object};
use super::xml::{El, href_path, multistatus_open, response, status_response};
use super::{
    Cx, Fault, Kind, NS_CALDAV, NS_CARDDAV, NS_DAV, Obj, Profile, SYNC_TOKEN_PREFIX, State,
};

pub(super) fn report_(
    cx: &Cx<'_>,
    s: &mut State,
    path: &str,
    depth: Option<&str>,
    doc: &El,
    truncate: Option<usize>,
    before: Option<Fault>,
) -> Response {
    let col = match resolve(cx.inner, s, path) {
        Some(Res::Collection(c)) => c,
        Some(_) => return dav_error(StatusCode::FORBIDDEN, "supported-report"),
        None => return status(StatusCode::NOT_FOUND),
    };
    let kind = s.collections[&col].kind;
    let props: Vec<(String, String)> = doc
        .kid(NS_DAV, "prop")
        .map(|p| {
            p.kids
                .iter()
                .map(|k| (k.ns.clone(), k.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    match (doc.ns.as_str(), doc.name.as_str(), kind) {
        (NS_DAV, "sync-collection", _) if s.collections[&col].syncs() => {
            // RFC 6578 3.2: Depth 0 only (REPORT defaults to 0), sync-level required.
            if depth.is_some_and(|d| d != "0") || doc.kid(NS_DAV, "sync-level").is_none() {
                return (
                    StatusCode::BAD_REQUEST,
                    "sync-collection needs Depth: 0 and DAV:sync-level",
                )
                    .into_response();
            }
            sync_collection(cx, s, &col, doc, &props, truncate)
        }
        (NS_CALDAV, "calendar-query", Kind::Calendar(_)) => {
            calendar_query(cx, s, &col, doc, &props)
        }
        (NS_CALDAV, "calendar-multiget", Kind::Calendar(_))
        | (NS_CARDDAV, "addressbook-multiget", Kind::AddressBook) => {
            multiget(cx, s, &col, doc, &props, before)
        }
        _ => dav_error(StatusCode::FORBIDDEN, "supported-report"),
    }
}

fn sync_collection(
    cx: &Cx<'_>,
    s: &State,
    col: &str,
    doc: &El,
    props: &[(String, String)],
    truncate: Option<usize>,
) -> Response {
    let c = &s.collections[col];
    // T11: iCloud answers a bad token with 412 on CardDAV, and lists the
    // collection itself in an initial read (CardDAV without the slash).
    let icloud = cx.inner.config.profile == Profile::Icloud;
    let card = c.kind == Kind::AddressBook;
    let token = doc.kid(NS_DAV, "sync-token").map_or("", |t| t.text.trim());
    let since = if token.is_empty() {
        None
    } else {
        let n = token
            .strip_prefix(SYNC_TOKEN_PREFIX)
            .and_then(|t| t.strip_prefix(col))
            .and_then(|n| n.parse::<u64>().ok());
        match n {
            Some(n) if n >= c.min_sync && n <= s.version => Some(n),
            _ if icloud && card => {
                return dav_error(StatusCode::PRECONDITION_FAILED, "valid-sync-token");
            }
            _ => return dav_error(StatusCode::FORBIDDEN, "valid-sync-token"),
        }
    };
    let limit = doc
        .kid(NS_DAV, "limit")
        .and_then(|l| l.kid(NS_DAV, "nresults"))
        .and_then(|n| n.text.trim().parse::<usize>().ok());
    let limit = match (truncate, limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    // An initial read lists live members only; a delta lists every change since the token.
    let mut changed: Vec<(&String, &Obj)> = c
        .objects
        .iter()
        .filter(|(_, o)| match since {
            None => o.body.is_some(),
            Some(n) => o.version > n,
        })
        .collect();
    changed.sort_by_key(|(_, o)| o.version);
    let truncated = limit.is_some_and(|l| changed.len() > l);
    if let Some(l) = limit {
        changed.truncate(l);
    }
    let new_token = if truncated {
        changed
            .last()
            .map_or(since.unwrap_or(c.min_sync), |(_, o)| o.version)
    } else {
        s.version
    };
    let mut out = multistatus_open();
    if icloud && since.is_none() {
        let href = if card { col.trim_end_matches('/') } else { col };
        let etag = format!("<D:getetag>\"ctag-{}\"</D:getetag>", c.changed);
        response(&mut out, href, &etag, "");
    }
    for (name, o) in changed {
        let href = format!("{col}{name}");
        if o.body.is_some() {
            let (found, missing) =
                props_of(cx, s, &Res::Object(col.to_owned(), name.clone()), props);
            response(&mut out, &href, &found, &missing);
        } else {
            status_response(&mut out, &href, "404 Not Found");
        }
    }
    if truncated {
        status_response(&mut out, col, "507 Insufficient Storage");
    }
    let _ = writeln!(
        out,
        "<D:sync-token>{SYNC_TOKEN_PREFIX}{col}{new_token}</D:sync-token>"
    );
    out.push_str("</D:multistatus>\n");
    xml(StatusCode::MULTI_STATUS, out)
}

fn calendar_query(
    cx: &Cx<'_>,
    s: &State,
    col: &str,
    doc: &El,
    props: &[(String, String)],
) -> Response {
    // filter > comp-filter VCALENDAR > comp-filter VEVENT|VTODO > time-range?
    let inner_filter = doc
        .kid(NS_CALDAV, "filter")
        .and_then(|f| f.kid(NS_CALDAV, "comp-filter"))
        .and_then(|f| f.kid(NS_CALDAV, "comp-filter"));
    let comp = inner_filter.and_then(|f| f.attr("name"));
    let range = match inner_filter.and_then(|f| f.kid(NS_CALDAV, "time-range")) {
        None => None,
        Some(r) => {
            let at = |a| match r.attr(a) {
                None => Ok(None),
                Some(v) => bound(v).map(Some).ok_or(v),
            };
            match (at("start"), at("end")) {
                (Ok(start), Ok(end)) => Some((start, end)),
                (Err(v), _) | (_, Err(v)) => {
                    let why = format!("time-range bound {v:?} is not a UTC date-time");
                    return (StatusCode::BAD_REQUEST, why).into_response();
                }
            }
        }
    };
    let mut out = multistatus_open();
    for (name, o) in &s.collections[col].objects {
        let Some(body) = &o.body else { continue };
        let ok = match comp {
            None => true,
            Some(comp) => match &range {
                None => component(body, comp).is_some(),
                Some((start, end)) => component(body, comp)
                    .is_some_and(|lines| overlaps(&lines, start.as_ref(), end.as_ref())),
            },
        };
        if ok {
            let (found, missing) =
                props_of(cx, s, &Res::Object(col.to_owned(), name.clone()), props);
            response(&mut out, &format!("{col}{name}"), &found, &missing);
        }
    }
    out.push_str("</D:multistatus>\n");
    xml(StatusCode::MULTI_STATUS, out)
}

fn multiget(
    cx: &Cx<'_>,
    s: &mut State,
    col: &str,
    doc: &El,
    props: &[(String, String)],
    before: Option<Fault>,
) -> Response {
    let hrefs: Vec<String> = doc
        .kids
        .iter()
        .filter(|k| k.is(NS_DAV, "href"))
        .map(|k| href_path(k.text.trim()))
        .collect();
    // T11: iCloud fails a whole addressbook-multiget that names the collection.
    if cx.inner.config.profile == Profile::Icloud
        && s.collections[col].kind == Kind::AddressBook
        && hrefs
            .iter()
            .any(|h| h.trim_end_matches('/') == col.trim_end_matches('/'))
    {
        return status(StatusCode::BAD_REQUEST);
    }
    for h in &hrefs {
        let (c, name) = split_object(h);
        if c != col {
            continue;
        }
        match &before {
            Some(Fault::ChangeBeforeMultiget) => s.touch(col, name),
            Some(Fault::DeleteBeforeMultiget)
                if s.collections[col]
                    .objects
                    .get(name)
                    .is_some_and(|o| o.body.is_some()) =>
            {
                s.tombstone(col, name);
            }
            _ => {}
        }
    }
    let mut out = multistatus_open();
    for h in &hrefs {
        let (c, name) = split_object(h);
        if let Some(Fault::AnswerMember { name: n, status }) = &before
            && n == name
        {
            if let Some(code) = status {
                status_response(&mut out, h, &format!("{code} Scripted"));
            }
            continue;
        }
        let live = c == col
            && s.collections[col]
                .objects
                .get(name)
                .is_some_and(|o| o.body.is_some());
        if live {
            let (found, missing) =
                props_of(cx, s, &Res::Object(col.to_owned(), name.to_owned()), props);
            response(&mut out, h, &found, &missing);
        } else {
            status_response(&mut out, h, "404 Not Found");
        }
    }
    out.push_str("</D:multistatus>\n");
    let mut r = xml(StatusCode::MULTI_STATUS, out);
    r.extensions_mut().insert(crate::served::Names(hrefs));
    r
}
