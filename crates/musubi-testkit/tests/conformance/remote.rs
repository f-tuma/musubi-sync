//! The provider side of the write scenarios (plan, chapter 8): the new
//! faults per target, and reading what a provider holds without the node
//! ([`Target::find`], [`Target::remote`]).

use std::path::PathBuf;
use std::time::Duration;

use musubi_testkit::conformance::{Fault, Field, Kind, Skip};
use musubi_testkit::dav::{self, Req};
use musubi_testkit::google::{self, Endpoint};
use musubi_testkit::radicale;
use serde_json::{Value, json};

use super::dav_target::DavTarget;
use super::google_target::GoogleTarget;
use super::radicale_target::RadicaleTarget;

/// The iCalendar or vCard property a [`Field`] of `kind` is.
fn property(kind: Kind, field: Field) -> Result<&'static str, Skip> {
    match (kind, field) {
        (Kind::Contact | Kind::Group, Field::Label) => Ok("FN"),
        (Kind::Contact | Kind::Group, Field::Note) => Ok("NOTE"),
        (_, Field::Label) => Ok("SUMMARY"),
        (_, Field::Note) => Ok("DESCRIPTION"),
        (_, Field::Reply) => Err(Skip::because(
            "a reply is a parameter of one ATTENDEE line, not a property to set",
        )),
    }
}

/// The label property of `kind` in `body` equals `label` (unfolded lines,
/// parameters ignored, the value unescaped).
fn labelled(body: &str, kind: Kind, label: &str) -> bool {
    let Ok(name) = property(kind, Field::Label) else {
        return false;
    };
    body.replace("\r\n ", "").lines().any(|l| {
        l.strip_prefix(name)
            .filter(|r| r.starts_with(':') || r.starts_with(';'))
            .and_then(|r| r.split_once(':'))
            .is_some_and(|(_, v)| unescape(v) == label)
    })
}

/// A TEXT value without its escapes (RFC 5545 3.3.11, RFC 6350 3.4).
fn unescape(v: &str) -> String {
    let mut out = String::new();
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(e) => out.push(e),
            None => out.push('\\'),
        }
    }
    out
}

/// `PUT` plus `DELETE` among labelled requests.
fn writes(count: impl Fn(&str) -> usize) -> usize {
    count("PUT") + count("DELETE")
}

impl GoogleTarget {
    /// Moves the fake's clock to the real time, so what is written next has
    /// an `updated` as Google gives it: locating a task lists by
    /// `updatedMin` a minute before the send.
    pub(super) fn catch_up(&mut self) {
        let behind = self.started.elapsed().saturating_sub(self.advanced);
        self.g.advance(behind);
        self.advanced += behind;
    }

    pub(super) fn inject_write(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        self.catch_up();
        let g = &self.g;
        match fault {
            Fault::Latency { ms, jitter_ms } => {
                g.set_latency(Duration::from_millis(*ms));
                g.set_jitter(Duration::from_millis(*jitter_ms));
            }
            Fault::TimeoutAfterCommit => g.lose_answers(Endpoint::AnyWrite, times),
            Fault::StaleValidator { kind, field, value } => {
                let (endpoint, change) = match (kind, field) {
                    (Kind::Event, Field::Label) => {
                        (Endpoint::EventsPatch, json!({ "summary": value }))
                    }
                    (Kind::Event, Field::Note) => {
                        (Endpoint::EventsPatch, json!({ "description": value }))
                    }
                    (Kind::Event, Field::Reply) => (Endpoint::EventsPatch, self.own_reply(value)?),
                    (Kind::Task, Field::Label) => (Endpoint::TasksPatch, json!({ "title": value })),
                    (Kind::Task, Field::Note) => (Endpoint::TasksPatch, json!({ "notes": value })),
                    (Kind::Contact, Field::Label) => (
                        Endpoint::PeopleUpdate,
                        json!({ "names": [{ "displayName": value, "givenName": value }] }),
                    ),
                    (Kind::Contact, Field::Note) => (
                        Endpoint::PeopleUpdate,
                        json!({ "biographies": [{ "value": value, "contentType": "TEXT_PLAIN" }] }),
                    ),
                    (Kind::Group, _) => {
                        return Err(Skip::because("google serves no contact groups"));
                    }
                    (_, Field::Reply) => {
                        return Err(Skip::because("only events have attendees"));
                    }
                };
                g.stale_validators(endpoint, change, times);
            }
            Fault::Rejected { status: 400 } => g.fail(
                Endpoint::AnyWrite,
                google::Fault {
                    status: 400,
                    domain: "global",
                    reason: "invalid",
                    rpc_status: Some("INVALID_ARGUMENT"),
                    message: "Invalid value.",
                    retry_after: None,
                    legacy: None,
                },
                times,
            ),
            Fault::Rejected { status: 403 } => {
                g.fail(Endpoint::AnyWrite, google::Fault::forbidden(), times);
            }
            Fault::MissingWriteScope => {
                g.fail(
                    Endpoint::AnyWrite,
                    google::Fault::scope_insufficient(),
                    u32::MAX,
                );
            }
            Fault::RemoteIdTaken => g.occupy_ids(times),
            other => return Err(Skip::because(format!("google cannot inject {other:?}"))),
        }
        Ok(())
    }

    /// The change that sets the own attendee's reply to `value` in the one
    /// live event the account is invited to: the whole `attendees` list, as
    /// a patch replaces it.
    fn own_reply(&self, value: &str) -> Result<Value, Skip> {
        let me = self.g.primary();
        let own = |a: &Value| a["email"].as_str() == Some(me.as_str());
        let mut invited = self
            .live(Kind::Event)
            .into_iter()
            .filter(|(_, v)| v["attendees"].as_array().is_some_and(|l| l.iter().any(own)));
        let (Some((_, ev)), None) = (invited.next(), invited.next()) else {
            return Err(Skip::because(
                "a reply is injected only with exactly one event the account is invited to",
            ));
        };
        let mut attendees = ev["attendees"].as_array().cloned().unwrap_or_default();
        for a in attendees.iter_mut().filter(|a| own(a)) {
            a["responseStatus"] = json!(value);
        }
        Ok(json!({ "attendees": attendees }))
    }

    pub(super) fn home_of(&self, kind: Kind) -> Result<String, Skip> {
        match kind {
            Kind::Event => Ok(self.g.primary()),
            Kind::Task => Ok(format!("tasks/{}", self.tasks)),
            Kind::Contact => Ok("people/me/connections".into()),
            Kind::Group => Err(Skip::because("google serves no contact groups")),
        }
    }

    /// Live objects with their handles.
    fn live(&self, kind: Kind) -> Vec<(String, Value)> {
        match kind {
            Kind::Event => self
                .g
                .calendars()
                .into_iter()
                .flat_map(|c| {
                    self.g
                        .snapshot(&c)
                        .into_iter()
                        .map(move |(id, e)| (format!("e\n{c}\n{id}"), e))
                })
                .filter(|(_, e)| e["status"] != "cancelled")
                .collect(),
            Kind::Task => self
                .g
                .tasks(&self.tasks)
                .into_iter()
                .filter(|t| t["deleted"] != true)
                .map(|t| {
                    (
                        format!(
                            "t\n{}\n{}",
                            self.tasks,
                            t["id"].as_str().unwrap_or_default()
                        ),
                        t,
                    )
                })
                .collect(),
            Kind::Contact => self
                .g
                .contacts()
                .into_iter()
                .map(|p| {
                    (
                        format!("c\n{}", p["resourceName"].as_str().unwrap_or_default()),
                        p,
                    )
                })
                .collect(),
            Kind::Group => Vec::new(),
        }
    }

    pub(super) fn find_objects(&self, kind: Kind, label: &str) -> Vec<String> {
        self.live(kind)
            .into_iter()
            .filter(|(_, v)| {
                [&v["summary"], &v["title"], &v["names"][0]["displayName"]]
                    .iter()
                    .any(|l| l.as_str() == Some(label))
            })
            .map(|(h, _)| h)
            .collect()
    }

    pub(super) fn remote_body(&self, handle: &str) -> Option<String> {
        let kind = match handle.split('\n').next() {
            Some("e") => Kind::Event,
            Some("t") => Kind::Task,
            _ => Kind::Contact,
        };
        self.live(kind)
            .into_iter()
            .find(|(h, _)| h == handle)
            .map(|(_, v)| v.to_string())
    }

    /// `WRITE`: inserts, patches and deletes, not sign-ins or watches.
    pub(super) fn writes(&self) -> usize {
        self.g
            .requests()
            .iter()
            .filter(|r| {
                r.starts_with("PATCH ")
                    || r.starts_with("DELETE ")
                    || r.starts_with("POST ")
                        && !r.contains("/token")
                        && !r.contains("/watch")
                        && !r.contains("/stop")
            })
            .count()
    }
}

impl DavTarget {
    pub(super) fn inject_write(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        let d = &self.d;
        match fault {
            Fault::Latency { ms, jitter_ms } => {
                d.set_latency(Duration::from_millis(*ms));
                d.set_jitter(Duration::from_millis(*jitter_ms));
            }
            Fault::TimeoutAfterCommit => d.fail(Req::Any, dav::Fault::TimeoutAfterCommit, times),
            Fault::StaleValidator { kind, field, value } => d.fail(
                Req::Any,
                dav::Fault::StaleValidator {
                    property: property(*kind, *field)?.into(),
                    value: value.clone(),
                },
                times,
            ),
            Fault::Rewrite { kind, field, value } => d.fail(
                Req::Any,
                dav::Fault::Rewrite {
                    property: property(*kind, *field)?.into(),
                    value: value.clone(),
                },
                times,
            ),
            Fault::Rejected { status } => d.fail(
                Req::Method("PUT"),
                dav::Fault::Status {
                    status: *status,
                    retry_after: None,
                },
                times,
            ),
            other => return Err(Skip::because(format!("DAV cannot inject {other:?}"))),
        }
        Ok(())
    }

    pub(super) fn find_objects(&self, kind: Kind, label: &str) -> Vec<String> {
        self.d
            .objects(&self.defaults[&kind])
            .into_iter()
            .filter(|p| self.d.body(p).is_some_and(|b| labelled(&b, kind, label)))
            .collect()
    }

    /// `WRITE` (`PUT` and `DELETE`), `IF *` (a request with `If-Match: *`
    /// or `If-None-Match: *`), else a method or report label.
    pub(super) fn count(&self, label: &str) -> usize {
        match label {
            "WRITE" => writes(|l| self.d.count(l)),
            "IF *" => self
                .d
                .requests()
                .iter()
                .filter(|r| {
                    r.if_match.as_deref() == Some("*") || r.if_none_match.as_deref() == Some("*")
                })
                .count(),
            l => self.d.count(l),
        }
    }
}

impl RadicaleTarget {
    pub(super) fn inject_write(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        let mut f = self.faults.lock().expect("faults");
        match fault {
            Fault::StaleValidator { kind, field, value } => {
                f.stale = Some((property(*kind, *field)?.to_owned(), value.clone(), times));
            }
            Fault::Rejected { status } => f.rejected = Some((*status, times)),
            other => return Err(Skip::because(format!("Radicale cannot inject {other:?}"))),
        }
        Ok(())
    }

    pub(super) fn home_of(&self, kind: Kind) -> String {
        match kind {
            Kind::Event | Kind::Task => self.r.calendar(),
            Kind::Contact | Kind::Group => self.r.addressbook(),
        }
    }

    /// Radicale's file of each object of the collection.
    fn files(&self, collection: &str) -> Vec<PathBuf> {
        let dir = self
            .r
            .dir()
            .join("collections/collection-root")
            .join(collection.trim_matches('/'));
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| {
                p.is_file()
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        files.sort();
        files
    }

    pub(super) fn find_objects(&self, kind: Kind, label: &str) -> Vec<String> {
        self.files(&self.home_of(kind))
            .into_iter()
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|b| labelled(&b, kind, label)))
            .map(|p| p.display().to_string())
            .collect()
    }

    pub(super) fn remote_body(handle: &str) -> Option<String> {
        std::fs::read_to_string(handle).ok()
    }

    pub(super) fn count(&self, label: &str) -> usize {
        let log = self.log.lock().expect("log");
        let n = |l: &str| log.iter().filter(|x| *x == l).count();
        match label {
            "WRITE" => writes(n),
            l => n(l),
        }
    }
}

/// Faults the proxy in front of Radicale plays: Radicale itself has none.
#[derive(Default)]
pub(super) struct ProxyFaults {
    /// The next writes find `property` set to the value first (a direct
    /// `GET` and `PUT` at Radicale), as many times as the count says.
    pub(super) stale: Option<(String, String, u32)>,
    /// The next `PUT`s are refused with this status by the proxy.
    pub(super) rejected: Option<(u16, u32)>,
}

impl ProxyFaults {
    /// The fault for this request, if any; counts it down.
    pub(super) fn take(&mut self, method: &str) -> (Option<(String, String)>, Option<u16>) {
        let write = method == "PUT" || method == "DELETE";
        let stale = match &mut self.stale {
            Some((p, v, n)) if write && *n > 0 => {
                *n -= 1;
                Some((p.clone(), v.clone()))
            }
            _ => None,
        };
        let rejected = match &mut self.rejected {
            Some((s, n)) if method == "PUT" && *n > 0 => {
                *n -= 1;
                Some(*s)
            }
            _ => None,
        };
        (stale, rejected)
    }
}

/// Sets `property` of the object at `url` at Radicale, as another client
/// would: `GET`, then `PUT` of the edited body with the same credentials.
pub(super) async fn edit_upstream(
    http: &reqwest::Client,
    url: &str,
    auth: Option<&reqwest::header::HeaderValue>,
    property: &str,
    value: &str,
) {
    let with_auth = |r: reqwest::RequestBuilder| match auth {
        Some(a) => r.header(reqwest::header::AUTHORIZATION, a.clone()),
        None => r.basic_auth(radicale::USER, Some(radicale::PASSWORD)),
    };
    let got = with_auth(http.get(url))
        .send()
        .await
        .expect("GET at Radicale");
    if !got.status().is_success() {
        return;
    }
    let kind = got.headers().get(reqwest::header::CONTENT_TYPE).cloned();
    let body = got.text().await.expect("body");
    let edited = dav::set_property(&body, property, value);
    let mut put = with_auth(http.put(url)).body(edited);
    if let Some(k) = kind {
        put = put.header(reqwest::header::CONTENT_TYPE, k);
    }
    let put = put.send().await.expect("PUT at Radicale");
    assert!(
        put.status().is_success(),
        "edit at Radicale: {}",
        put.status()
    );
}
