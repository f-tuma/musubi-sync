//! Behaviour and response shapes of the fake DAV server (plan 8.2, K3): every
//! method, every `Fault` and `Quirk`, both profiles and the request counter.

#[path = "dav_server/discovery.rs"]
mod discovery;
#[path = "dav_server/faults.rs"]
mod faults;
#[path = "dav_server/read.rs"]
mod read;
#[path = "dav_server/write.rs"]
mod write;

use musubi_testkit::dav::{Config, El, FakeDav, Host, Kind, NS_DAV, Profile, parse};
use reqwest::header::HeaderMap;

const ALICE: Option<(&str, &str)> = Some(("alice", "secret"));

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn xml(&self) -> El {
        parse(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().expect("ascii"))
    }
}

async fn send(
    method: &str,
    url: &str,
    depth: Option<&str>,
    body: &str,
    auth: Option<(&str, &str)>,
) -> Resp {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let mut r = http
        .request(
            reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
            url,
        )
        .body(body.to_owned());
    if let Some((u, p)) = auth {
        r = r.basic_auth(u, Some(p));
    }
    if let Some(d) = depth {
        r = r.header("depth", d);
    }
    if !body.is_empty() {
        r = r.header("content-type", "application/xml; charset=utf-8");
    }
    let resp = r.send().await.expect("send");
    Resp {
        status: resp.status().as_u16(),
        headers: resp.headers().clone(),
        body: resp.text().await.expect("body"),
    }
}

const NS: &str = r#"xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CR="urn:ietf:params:xml:ns:carddav" xmlns:CS="http://calendarserver.org/ns/""#;

fn propfind(props: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:propfind {NS}><D:prop>{props}</D:prop></D:propfind>"#
    )
}

fn sync_collection(token: &str, limit: Option<usize>) -> String {
    let limit = limit.map_or(String::new(), |n| {
        format!("<D:limit><D:nresults>{n}</D:nresults></D:limit>")
    });
    format!(
        r#"<?xml version="1.0"?><D:sync-collection {NS}><D:sync-token>{token}</D:sync-token><D:sync-level>1</D:sync-level>{limit}<D:prop><D:getetag/></D:prop></D:sync-collection>"#
    )
}

fn multiget(root: &str, hrefs: &[&str], data: &str) -> String {
    let hrefs: String = hrefs
        .iter()
        .map(|h| format!("<D:href>{h}</D:href>"))
        .collect();
    format!(
        r#"<?xml version="1.0"?><{root} {NS}><D:prop><D:getetag/><{data}/></D:prop>{hrefs}</{root}>"#
    )
}

async fn pf(dav: &FakeDav, host: Host, path: &str, depth: &str, props: &str) -> El {
    let r = send(
        "PROPFIND",
        &format!("{}{path}", dav.url(host)),
        Some(depth),
        &propfind(props),
        ALICE,
    )
    .await;
    assert_eq!(r.status, 207, "{}", r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/xml; charset=utf-8")
    );
    r.xml()
}

/// A `REPORT` with the Depth clients send: 0 for sync-collection (RFC 6578), else 1.
async fn report(dav: &FakeDav, path: &str, body: &str) -> Resp {
    let depth = if body.contains("sync-collection") {
        "0"
    } else {
        "1"
    };
    send(
        "REPORT",
        &format!("{}{path}", dav.url(Host::Caldav)),
        Some(depth),
        body,
        ALICE,
    )
    .await
}

/// The `D:response` for `href`.
fn resp<'a>(ms: &'a El, href: &str) -> &'a El {
    assert!(ms.is(NS_DAV, "multistatus"), "{ms:?}");
    ms.all(NS_DAV, "response")
        .find(|r| r.kid(NS_DAV, "href").is_some_and(|h| h.text == href))
        .unwrap_or_else(|| panic!("no response for {href}: {ms:?}"))
}

fn hrefs(ms: &El) -> Vec<String> {
    ms.all(NS_DAV, "response")
        .map(|r| r.kid(NS_DAV, "href").expect("href").text.clone())
        .collect()
}

/// A property in the response's `200` propstat.
fn found<'a>(r: &'a El, ns: &str, name: &str) -> Option<&'a El> {
    r.all(NS_DAV, "propstat")
        .filter(|p| {
            p.kid(NS_DAV, "status")
                .is_some_and(|s| s.text == "HTTP/1.1 200 OK")
        })
        .find_map(|p| p.kid(NS_DAV, "prop")?.kid(ns, name))
}

/// The property is in the response's `404` propstat.
fn missing(r: &El, ns: &str, name: &str) -> bool {
    r.all(NS_DAV, "propstat")
        .filter(|p| {
            p.kid(NS_DAV, "status")
                .is_some_and(|s| s.text == "HTTP/1.1 404 Not Found")
        })
        .any(|p| {
            p.kid(NS_DAV, "prop")
                .and_then(|p| p.kid(ns, name))
                .is_some()
        })
}

fn status_of(r: &El) -> Option<&str> {
    r.kid(NS_DAV, "status").map(|s| s.text.as_str())
}

fn href_in<'a>(r: &'a El, ns: &str, name: &str) -> &'a str {
    &found(r, ns, name)
        .and_then(|p| p.kid(NS_DAV, "href"))
        .unwrap_or_else(|| panic!("no {name} href: {r:?}"))
        .text
}

fn token(ms: &El) -> String {
    ms.kid(NS_DAV, "sync-token")
        .expect("sync-token")
        .text
        .clone()
}

fn error_condition(r: &Resp) -> String {
    let e = r.xml();
    assert!(e.is(NS_DAV, "error"), "{}", r.body);
    assert_eq!(
        r.header("content-type"),
        Some("application/xml; charset=utf-8")
    );
    let kid = e.kids.first().expect("condition");
    assert_eq!(kid.ns, NS_DAV);
    kid.name.clone()
}

fn ics(uid: &str, comp: &str, start: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//test//EN\r\nBEGIN:{comp}\r\nUID:{uid}\r\n\
         DTSTAMP:20261101T000000Z\r\nDTSTART:{start}\r\nSUMMARY:{uid}\r\nEND:{comp}\r\nEND:VCALENDAR\r\n"
    )
}

fn vcard(version: &str, name: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:{version}\r\nUID:{name}\r\nFN:{name}\r\nEND:VCARD\r\n")
}

async fn start(profile: Profile, split: bool) -> FakeDav {
    FakeDav::start(Config {
        profile,
        split,
        ..Config::default()
    })
    .await
    .expect("start")
}

async fn generic() -> (FakeDav, String) {
    let dav = start(Profile::Generic, false).await;
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT", "VTODO"]), "work", "Work & play");
    (dav, cal)
}
