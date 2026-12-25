//! The fake Google as a conformance target.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jiff::Timestamp;
use musubi_model::capability::Fidelity;
use musubi_testkit::conformance::{Fault, Kind, Meeting, Object, Reply, Skip, Target};
use musubi_testkit::google::{self, Change, Endpoint, FakeGoogle};
use musubi_testkit::harness::{self, Api};
use serde_json::{Value, json};

use super::render::{address, day, timed};

/// A Google `dateTime` as a UTC `YYYYMMDDTHHMMSS`: with an offset, or
/// without one in a UTC `timeZone` (the scenarios use no other zone).
fn utc(at: &str, zone: Option<&str>) -> Result<String, String> {
    let ts = match at.parse::<Timestamp>() {
        Ok(ts) => ts,
        Err(_) if matches!(zone, Some("UTC" | "Etc/UTC" | "GMT")) => {
            let civil: jiff::civil::DateTime = at.parse().map_err(|e| format!("{at}: {e}"))?;
            civil
                .to_zoned(jiff::tz::TimeZone::UTC)
                .map_err(|e| format!("{at}: {e}"))?
                .timestamp()
        }
        Err(e) => return Err(format!("{at} in {zone:?}: {e}")),
    };
    Ok(ts.strftime("%Y%m%dT%H%M%S").to_string())
}

/// The fake Google: events, tasks and contacts; faults in Google's error
/// shape. Handles: `e\n<calendar>\n<id>`, `t\n<list>\n<id>`,
/// `c\n<resourceName>`.
pub struct GoogleTarget {
    pub g: FakeGoogle,
    pub tasks: String,
    /// The fake's logical clock starts at the real time of `started` and is
    /// moved on by `advanced` ([`GoogleTarget::catch_up`]).
    pub started: Instant,
    pub advanced: Duration,
}

impl GoogleTarget {
    pub async fn start() -> Self {
        // `updated` near the real clock: locating a task lists `updatedMin`
        // a minute before the send.
        let g = FakeGoogle::start(google::Config {
            epoch: Timestamp::now(),
            ..google::Config::default()
        })
        .await
        .expect("fake Google");
        let tasks = g.put_task_list("My Tasks");
        Self {
            g,
            tasks,
            started: Instant::now(),
            advanced: Duration::ZERO,
        }
    }
}

#[async_trait]
impl Target for GoogleTarget {
    fn name(&self) -> &str {
        "google"
    }

    fn kinds(&self) -> &[Kind] {
        &[Kind::Event, Kind::Task, Kind::Contact]
    }

    fn config(&self, listen: SocketAddr, data: &Path) -> Value {
        harness::config(listen, data, &self.g)
    }

    async fn connect(&mut self, api: &Api, admin: &str) -> Result<String, Skip> {
        Ok(api.connect(admin).await)
    }

    async fn put(
        &mut self,
        handle: Option<&str>,
        collection: Option<&str>,
        object: &Object,
        _refs: &BTreeMap<String, String>,
    ) -> Result<String, Skip> {
        self.catch_up();
        let old: Vec<&str> = handle.map(|h| h.split('\n').collect()).unwrap_or_default();
        match object {
            Object::Event {
                title,
                day: d,
                hour,
                minutes,
                all_day,
                unknown,
                organizer,
                attendees,
            } => {
                let (start, end) = if *all_day {
                    (
                        json!({ "date": day(*d).to_string() }),
                        json!({ "date": day(d + 1).to_string() }),
                    )
                } else {
                    let (at, to) = timed(*d, *hour, *minutes);
                    (
                        json!({ "dateTime": at.to_string(), "timeZone": "UTC" }),
                        json!({ "dateTime": to.to_string(), "timeZone": "UTC" }),
                    )
                };
                let mut ev = json!({ "summary": title, "start": start, "end": end });
                if let Some(u) = unknown {
                    ev["extendedProperties"] = json!({ "private": { "x-musubi-unknown": u } });
                }
                let me = self.g.primary();
                let organizer = organizer.as_deref().map(|o| address(o, &me));
                if let Some(o) = &organizer {
                    ev["organizer"] = json!({ "email": o, "self": *o == me });
                }
                if !attendees.is_empty() {
                    ev["attendees"] = attendees
                        .iter()
                        .map(|a| {
                            let email = address(&a.email, &me);
                            json!({
                                "email": email,
                                "responseStatus": a.status.google(),
                                "self": email == me,
                                "organizer": organizer.as_ref() == Some(&email),
                            })
                        })
                        .collect();
                }
                let cal = match old.as_slice() {
                    [_, c, id] => {
                        ev["id"] = json!(id);
                        (*c).to_owned()
                    }
                    _ => collection.map_or_else(|| self.g.primary(), str::to_owned),
                };
                let id = self.g.put_event(&cal, ev);
                Ok(format!("e\n{cal}\n{id}"))
            }
            Object::Task {
                title,
                due_day,
                done,
                unknown,
            } => {
                let mut t = json!({
                    "title": title,
                    "status": if *done { "completed" } else { "needsAction" },
                });
                if let Some(d) = due_day {
                    t["due"] = json!(format!("{}T00:00:00.000Z", day(*d)));
                }
                if let Some(u) = unknown {
                    t["x-musubi-unknown"] = json!(u);
                }
                let list = match old.as_slice() {
                    [_, l, id] => {
                        t["id"] = json!(id);
                        (*l).to_owned()
                    }
                    _ => collection.unwrap_or(&self.tasks).to_owned(),
                };
                let id = self.g.put_task(&list, t);
                Ok(format!("t\n{list}\n{id}"))
            }
            Object::Contact {
                name,
                email,
                unknown,
            } => {
                let mut p = json!({ "names": [{ "displayName": name, "givenName": name }] });
                if let Some(e) = email {
                    p["emailAddresses"] = json!([{ "value": e }]);
                }
                // The fake masks fields by `personFields`; client data is one of them.
                if let Some(u) = unknown {
                    p["clientData"] = json!([{ "key": "x-musubi-unknown", "value": u }]);
                }
                if let [_, rn] = old.as_slice() {
                    p["resourceName"] = json!(rn);
                }
                Ok(format!("c\n{}", self.g.put_contact(p)))
            }
            Object::Group { .. } => Err(Skip::because("google serves no contact groups")),
        }
    }

    async fn delete(&mut self, handle: &str) -> Result<(), Skip> {
        match handle.split('\n').collect::<Vec<_>>().as_slice() {
            ["e", cal, id] => self.g.delete_event(cal, id),
            ["t", list, id] => self.g.delete_task(list, id),
            ["c", rn] => self.g.delete_contact(rn),
            other => panic!("bad handle {other:?}"),
        }
        Ok(())
    }

    async fn expire_cursor(&mut self, collection: Option<&str>) -> Result<(), Skip> {
        let cals = collection.map_or_else(|| self.g.calendars(), |c| vec![c.to_owned()]);
        for calendar in cals {
            self.g.apply(&Change::ExpireSyncTokens { calendar });
        }
        if collection.is_none() {
            self.g.expire_people_sync_tokens();
        }
        Ok(())
    }

    async fn inject(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        match fault {
            Fault::RateLimited {
                status,
                retry_after,
            } => {
                let f = match status {
                    429 => google::Fault::rate_limited(*retry_after),
                    503 => google::Fault {
                        retry_after: *retry_after,
                        ..google::Fault::backend_error()
                    },
                    s => {
                        return Err(Skip::because(format!(
                            "google has no rate limit status {s}"
                        )));
                    }
                };
                self.g.fail(Endpoint::Any, f, times);
            }
            Fault::Slow { ms } => self.g.set_latency(Duration::from_millis(*ms)),
            Fault::Unauthorized => {
                self.g.revoke_refresh_token(&self.g.refresh_token());
                self.g.expire_access_tokens();
            }
            Fault::UnauthorizedKind { kind: Kind::Task } => {
                self.g.fail(
                    Endpoint::TaskLists,
                    google::Fault::scope_insufficient(),
                    u32::MAX,
                );
                self.g.fail(
                    Endpoint::TasksList,
                    google::Fault::scope_insufficient(),
                    u32::MAX,
                );
            }
            Fault::UnauthorizedKind {
                kind: Kind::Contact,
            } => self.g.fail(
                Endpoint::PeopleConnections,
                google::Fault::insufficient_permissions(),
                u32::MAX,
            ),
            Fault::UnauthorizedKind { kind } => {
                return Err(Skip::because(format!("google has no scope for {kind:?}")));
            }
            other => return self.inject_write(other, times),
        }
        Ok(())
    }

    async fn reconnect(&mut self, api: &Api, admin: &str) -> Result<(), Skip> {
        // The user consents again: the sign-in hands out a new refresh token
        // and the node puts it on the existing account.
        self.g.grant_refresh_token("1//fake-refresh-again");
        api.connect(admin).await;
        Ok(())
    }

    async fn add_collection(&mut self, name: &str, kinds: &[Kind]) -> Result<String, Skip> {
        if kinds.contains(&Kind::Event) {
            self.g.apply(&Change::AddCalendar {
                entry: json!({ "id": name, "summary": name }),
            });
            Ok(name.to_owned())
        } else if kinds.contains(&Kind::Task) {
            Ok(self.g.put_task_list(name))
        } else {
            Err(Skip::because("google has no contact collections to add"))
        }
    }

    async fn remove_collection(&mut self, handle: &str) -> Result<(), Skip> {
        if !self.g.calendars().iter().any(|c| c == handle) {
            return Err(Skip::because("the fake Google removes only calendars"));
        }
        self.g.apply(&Change::RemoveCalendar {
            id: handle.to_owned(),
        });
        Ok(())
    }

    fn requests(&self, label: &str) -> Result<usize, Skip> {
        if label == "WRITE" {
            return Ok(self.writes());
        }
        Ok(self
            .g
            .requests()
            .iter()
            .filter(|r| r.starts_with(label))
            .count())
    }

    async fn remote(&mut self, handle: &str) -> Result<Option<String>, Skip> {
        Ok(self.remote_body(handle))
    }

    fn exceptions_apart(&self) -> bool {
        true
    }

    /// Google keeps an exception as the instance `{series id}_{start}`;
    /// the series itself then has no other exception and no `EXDATE`/`RDATE`.
    async fn occurrence(&mut self, handle: &str, start: &str) -> Result<Option<String>, Skip> {
        let Some(("e", rest)) = handle.split_once('\n') else {
            return Ok(None);
        };
        let Some((cal, series)) = rest.split_once('\n') else {
            return Ok(None);
        };
        let events = self.g.snapshot(cal);
        let id = format!("{series}_{start}");
        let others = events
            .iter()
            .any(|(k, e)| *k != id && e["recurringEventId"] == series);
        let dates = events.get(series).is_some_and(|e| {
            let lines = e["recurrence"].as_array().into_iter().flatten();
            lines
                .filter_map(Value::as_str)
                .any(|l| !l.starts_with("RRULE"))
        });
        Ok(events
            .get(&id)
            .filter(|e| {
                e["recurringEventId"] == series && events.contains_key(series) && !others && !dates
            })
            .map(Value::to_string))
    }

    async fn find(&mut self, kind: Kind, label: &str) -> Result<Vec<String>, Skip> {
        Ok(self.find_objects(kind, label))
    }

    async fn hold(&mut self) -> Result<(), Skip> {
        self.g.hold();
        Ok(())
    }

    async fn release(&mut self) -> Result<(), Skip> {
        self.g.release();
        Ok(())
    }

    fn fidelity(&self, kind: Kind) -> Result<BTreeMap<String, Fidelity>, Skip> {
        super::fidelity::table(kind, musubi_google::fidelity)
    }

    fn decode(&self, kind: Kind, body: &str) -> Result<Result<Value, String>, Skip> {
        super::fidelity::google_decode(kind, body)
    }

    fn home(&self, kind: Kind) -> Result<String, Skip> {
        self.home_of(kind)
    }

    /// The primary calendar's id, the account's address.
    fn me(&self) -> String {
        self.g.primary()
    }

    fn meeting(&self, body: &str) -> Result<Meeting, String> {
        let v: Value = serde_json::from_str(body).map_err(|e| format!("{e}: {body}"))?;
        let start = match v["start"]["dateTime"].as_str() {
            None => None,
            Some(at) => Some(utc(at, v["start"]["timeZone"].as_str())?),
        };
        let mut attendees = BTreeMap::new();
        for a in v["attendees"].as_array().into_iter().flatten() {
            let email = a["email"].as_str().ok_or_else(|| format!("attendee {a}"))?;
            let status = a["responseStatus"].as_str().unwrap_or("needsAction");
            let reply = Reply::parse(status).ok_or_else(|| format!("attendee {a}"))?;
            attendees.insert(email.to_ascii_lowercase(), reply);
        }
        Ok(Meeting { start, attendees })
    }
}
