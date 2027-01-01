//! The write side of the runner (plan, chapter 8): [`Step::Write`] through
//! `POST /v1/mutations` and the write conditions of [`Expect`].

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use musubi_testkit::conformance::{Action, Expect, Kind, ME, Object, Reply, Step, Write};
use serde_json::{Map, Value, json};

use super::render::{address, day, timed};
use super::{Run, Stop};

impl Run<'_> {
    /// Posts one [`Write`] (or `repeat` of them) and records what it binds.
    pub(super) async fn write(&mut self, w: &Write) -> Result<(), Stop> {
        let Some(n) = w.repeat else {
            return self.post(w, w.patch.clone()).await;
        };
        let title = w
            .patch
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| Stop::Fail("`repeat` needs a patch with a `title`".into()))?;
        for i in 1..=n {
            let mut patch = w.patch.clone();
            patch.insert("title".into(), json!(format!("{title} {i}")));
            self.post(w, patch).await?;
        }
        Ok(())
    }

    async fn post(&mut self, w: &Write, patch: Map<String, Value>) -> Result<(), Stop> {
        let fail = |m: String| Stop::Fail(m);
        let r = &w.reference;
        let patch = fill(patch, &self.target.me()).map_err(fail)?;
        let mut body = match w.action {
            Action::Create => {
                let object = w
                    .object
                    .as_ref()
                    .ok_or_else(|| fail(format!("create {r} needs an object")))?;
                let home = self.target.home(object.kind())?;
                let collection = self.collection_of(&home).await.map_err(fail)?;
                // The same per ref: a repeated create is the same request.
                let uid = format!("{r}@conformance.musubi.test");
                let mut p = canonical(object, &uid).map_err(fail)?;
                p.extend(patch.clone());
                json!({ "op": "create", "kind": object.kind().api(), "collection": collection, "patch": p })
            }
            Action::Update | Action::Delete => {
                let id = self.entity_of(r).await.map_err(fail)?;
                let e = self
                    .get(&format!("/v1/entities/{id}"))
                    .await
                    .map_err(fail)?;
                let op = if w.action == Action::Update {
                    "update"
                } else {
                    "delete"
                };
                let patch = match w.occurrence {
                    Some(d) => {
                        let hour = match self.live.get(r) {
                            Some(Object::Event { hour, .. }) => *hour,
                            _ => return Err(fail(format!("{r} is no live event"))),
                        };
                        let at = format!("{}T{hour:02}:00:00", day(d));
                        let mut p = Map::new();
                        p.insert("recurrenceOverrides".into(), json!({ at: patch }));
                        p
                    }
                    None => patch.clone(),
                };
                json!({ "op": op, "kind": e["kind"], "entity": id, "base_rev": e["rev"], "patch": patch })
            }
        };
        if let Some(p) = body.get_mut("patch").and_then(Value::as_object_mut) {
            p.retain(|_, v| !v.is_null() || w.action != Action::Create);
        }
        let key = w.key.clone().unwrap_or_else(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            format!("{r}-{nanos}")
        });
        let (status, v) = self
            .api
            .call_with(
                "POST",
                "/v1/mutations",
                Some(&self.admin),
                Some(body),
                &[("idempotency-key", &key)],
            )
            .await
            .map_err(|e| fail(format!("POST /v1/mutations: {e}")))?;
        let ok = (200..300).contains(&status);
        if let Some(want) = &w.error
            && (w.status.is_none() || v["error"] != want.as_str())
        {
            return Err(fail(format!(
                "POST /v1/mutations: {status} {v}, want error {want} (with a status)"
            )));
        }
        match w.status {
            Some(want) if want != status => {
                return Err(fail(format!(
                    "POST /v1/mutations: {status} {v}, want {want}"
                )));
            }
            None if !ok => return Err(fail(format!("POST /v1/mutations: {status} {v}"))),
            _ if !ok => return Ok(()),
            _ => {}
        }
        let mutation = v["mutation"]
            .as_str()
            .ok_or_else(|| fail(format!("no mutation id in {v}")))?
            .to_owned();
        if let Some(k) = &w.key
            && let Some(old) = self.keys.insert(k.clone(), mutation.clone())
            && old != mutation
        {
            return Err(fail(format!(
                "key {k} gave mutation {mutation}, before {old}"
            )));
        }
        self.mutations.insert(r.clone(), mutation);
        match w.action {
            Action::Create => {
                let entity = v["entity"]
                    .as_str()
                    .ok_or("no entity id")
                    .map_err(|e| fail(e.into()))?;
                self.entities.insert(r.clone(), entity.to_owned());
                let object = w.object.clone().expect("checked above");
                self.labels.insert(r.clone(), object.label().to_owned());
                self.live.insert(r.clone(), object);
            }
            Action::Update if w.occurrence.is_none() => {
                if let Some(label) = label_of(&patch) {
                    self.relabel(r, &label);
                }
            }
            Action::Update => {
                if let (Some(d), Some(label)) = (w.occurrence, label_of(&patch))
                    && self.target.exceptions_apart()
                    && let Some(mut o) = self.live.get(r).cloned()
                {
                    *o.label_mut() = label;
                    self.live.insert(format!("{r}@{d}"), o);
                }
            }
            Action::Delete => {
                self.live.remove(r);
            }
        }
        Ok(())
    }

    /// The entity id of a ref: the one its `create` gave, or for a ref put
    /// at the provider the live entity with its label, once ingested (polled
    /// like an `expect`, 20 s).
    async fn entity_of(&mut self, reference: &str) -> Result<String, String> {
        if let Some(id) = self.entities.get(reference) {
            return Ok(id.clone());
        }
        let label = self
            .labels
            .get(reference)
            .ok_or_else(|| format!("no ref {reference}"))?
            .clone();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let j = self.journal().await?;
            let ents = self.entities(&j).await?;
            let mut found = ents.iter().filter(|(_, (_, l))| *l == label);
            match (found.next(), found.next()) {
                (Some((id, _)), None) => {
                    self.entities.insert(reference.to_owned(), id.clone());
                    return Ok(id.clone());
                }
                (Some(_), Some(_)) => return Err(format!("two entities labelled {label:?}")),
                (None, _) if Instant::now() > deadline => {
                    return Err(format!("no entity labelled {label:?}"));
                }
                (None, _) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// Sets the expected label of a ref.
    pub(super) fn relabel(&mut self, reference: &str, label: &str) {
        self.labels.insert(reference.to_owned(), label.to_owned());
        if let Some(o) = self.live.get_mut(reference) {
            *o.label_mut() = label.to_owned();
        }
    }

    /// The node's collection id whose remote reference ends with `home`,
    /// once discovery has found it (polled like an `expect`, 20 s).
    pub(super) async fn collection_of(&self, home: &str) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let cols = self.get("/v1/collections").await?;
            let found = cols["collections"]
                .as_array()
                .ok_or("collections")?
                .iter()
                .find(|c| {
                    c["gone"] != true
                        && c["remote"]["remote"]
                            .as_str()
                            .is_some_and(|r| r.ends_with(home))
                })
                .and_then(|c| c["id"].as_str());
            if let Some(id) = found {
                return Ok(id.to_owned());
            }
            if Instant::now() > deadline {
                return Err(format!("no collection {home} in {cols}"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The write conditions of `e`.
    pub(super) async fn check_writes(&mut self, e: &Expect) -> Result<(), String> {
        for (r, want) in &e.mutations {
            let m = self
                .mutations
                .get(r)
                .ok_or_else(|| format!("no mutation of {r}"))?;
            let v = self.get(&format!("/v1/mutations/{m}")).await?;
            let state = v["state"].as_str().unwrap_or_default();
            let reasons: Vec<&str> = v["deliveries"]
                .as_array()
                .map(|d| {
                    d.iter()
                        .filter(|d| d["state"] == state)
                        .filter_map(|d| d["reason"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            let reason_ok = want.reason.as_deref().is_none_or(|w| reasons.contains(&w));
            if state != want.state || !reason_ok {
                return Err(format!("mutation of {r}: {v}, want {want:?}"));
            }
            if let Some(n) = want.candidates {
                let mut got: Vec<&str> = v["deliveries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d["candidates"].as_array())
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let label = self
                    .labels
                    .get(r)
                    .ok_or_else(|| format!("no ref {r}"))?
                    .clone();
                let kind = self.kind_of(r)?;
                let handles = self.target.find(kind, &label).await.map_err(|s| s.0)?;
                // A handle ends with the object's id.
                let mut at: Vec<&str> = handles
                    .iter()
                    .filter_map(|h| h.rsplit('\n').next())
                    .collect();
                got.sort_unstable();
                at.sort_unstable();
                if got.len() != n || got != at {
                    return Err(format!(
                        "candidates of {r}: {got:?}, at the provider {at:?}, want {n}"
                    ));
                }
            }
        }
        for (r, n) in &e.conflicts {
            let id = self.entity_of(r).await?;
            let v = self.get(&format!("/v1/conflicts?entity={id}")).await?;
            let got = v["conflicts"].as_array().map_or(0, Vec::len);
            if got != *n {
                return Err(format!("{got} conflicts of {r}, want {n}: {v}"));
            }
        }
        for rc in &e.remote {
            let r = &rc.reference;
            let label = self
                .labels
                .get(r)
                .ok_or_else(|| format!("no ref {r}"))?
                .clone();
            let kind = self.kind_of(r)?;
            let handles = self.target.find(kind, &label).await.map_err(|s| s.0)?;
            if handles.len() != rc.count {
                return Err(format!(
                    "{} {kind:?} {label:?} at the provider, want {}: {handles:?}",
                    handles.len(),
                    rc.count
                ));
            }
            let start = match rc.occurrence {
                Some(d) => match self.live.get(r) {
                    Some(Object::Event { hour, .. }) => {
                        Some(format!("{}T{hour:02}0000Z", day(d).strftime("%Y%m%d")))
                    }
                    _ => return Err(format!("{r} is no live event")),
                },
                None => None,
            };
            for h in &handles {
                let body = match &start {
                    Some(at) => self
                        .target
                        .occurrence(h, at)
                        .await
                        .map_err(|s| s.0)?
                        .ok_or_else(|| format!("{h} has no exception at {at} alone"))?,
                    None => self
                        .target
                        .remote(h)
                        .await
                        .map_err(|s| s.0)?
                        .ok_or_else(|| format!("{h} vanished"))?,
                };
                if let Some(t) = rc.contains.iter().find(|t| !body.contains(t.as_str())) {
                    return Err(format!("{h} lacks {t:?}: {body}"));
                }
                if let Some(t) = rc.lacks.iter().find(|t| body.contains(t.as_str())) {
                    return Err(format!("{h} has {t:?}: {body}"));
                }
                if rc.start.is_none() && rc.attendees.is_none() {
                    continue;
                }
                let m = self
                    .target
                    .meeting(&body)
                    .map_err(|e| format!("{h}: {e}"))?;
                if let Some(at) = rc.start {
                    let (want, _) = timed(at.day, at.hour, 0);
                    let want = want.strftime("%Y%m%dT%H%M%S").to_string();
                    if m.start.as_deref() != Some(want.as_str()) {
                        return Err(format!("{h} starts at {:?}, want {want}: {body}", m.start));
                    }
                }
                if let Some(want) = &rc.attendees {
                    let me = self.target.me();
                    let want: BTreeMap<String, Reply> = want
                        .iter()
                        .map(|(a, s)| (address(a, &me).to_ascii_lowercase(), *s))
                        .collect();
                    if m.attendees != want {
                        return Err(format!(
                            "{h} has attendees {:?}, want {want:?}: {body}",
                            m.attendees
                        ));
                    }
                }
            }
        }
        for (l, max) in &e.max_requests {
            let now = self.target.requests(l).map_err(|s| s.0)?;
            let then = self.marked.get(l).copied().unwrap_or(0);
            if now - then > *max {
                return Err(format!("{} {l} request(s), want at most {max}", now - then));
            }
        }
        if let Some(n) = e.held {
            let got = self.target.requests("WRITE").map_err(|s| s.0)? - self.hold_mark;
            if got < n {
                return Err(format!("{got} held at the provider, want {n}"));
            }
        }
        Ok(())
    }

    fn kind_of(&self, reference: &str) -> Result<Kind, String> {
        self.kinds
            .get(reference)
            .copied()
            .ok_or_else(|| format!("unknown kind of {reference}"))
    }
}

/// The kind of every ref a scenario binds (`put` and `create`).
pub(super) fn ref_kinds(steps: &[Step]) -> std::collections::BTreeMap<String, Kind> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::Put {
                reference, object, ..
            }
            | Step::Write(Write {
                reference,
                object: Some(object),
                ..
            }) => Some((reference.clone(), object.kind())),
            _ => None,
        })
        .collect()
}

/// The new label a patch sets: `title`, `name/full` or `name.full`.
fn label_of(patch: &Map<String, Value>) -> Option<String> {
    patch
        .get("title")
        .or_else(|| patch.get("name/full"))
        .or_else(|| patch.get("name").and_then(|n| n.get("full")))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A patch with `{me}` as `me` and `{day:N}` as the date `N` days from
/// today, in its keys and string values.
fn fill(patch: Map<String, Value>, me: &str) -> Result<Map<String, Value>, String> {
    fn text(s: &str, me: &str) -> Result<String, String> {
        let mut out = s.replace(ME, me);
        while let Some(i) = out.find("{day:") {
            let end = out[i..]
                .find('}')
                .ok_or_else(|| format!("unclosed {{day:}} in {s:?}"))?;
            let n: i64 = out[i + 5..i + end]
                .parse()
                .map_err(|e| format!("{{day:}} in {s:?}: {e}"))?;
            out.replace_range(i..=i + end, &day(n).to_string());
        }
        Ok(out)
    }
    fn value(v: Value, me: &str) -> Result<Value, String> {
        Ok(match v {
            Value::String(s) => Value::String(text(&s, me)?),
            Value::Array(a) => Value::Array(
                a.into_iter()
                    .map(|v| value(v, me))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(o) => Value::Object(fill(o, me)?),
            other => other,
        })
    }
    patch
        .into_iter()
        .map(|(k, v)| Ok((text(&k, me)?, value(v, me)?)))
        .collect()
}

/// An object as the canonical patch of a create.
fn canonical(object: &Object, uid: &str) -> Result<Map<String, Value>, String> {
    let v = match object {
        Object::Event {
            organizer,
            attendees,
            ..
        } if organizer.is_some() || !attendees.is_empty() => {
            return Err("a create takes no organizer or attendees; put the meeting".into());
        }
        Object::Event {
            unknown: Some(_), ..
        }
        | Object::Task {
            unknown: Some(_), ..
        }
        | Object::Contact {
            unknown: Some(_), ..
        } => return Err("the write API does not take unknown fields".into()),
        Object::Event {
            title,
            day: d,
            all_day: true,
            ..
        } => json!({
            "uid": uid, "title": title, "start": format!("{}T00:00:00", day(*d)),
            "showWithoutTime": true, "duration": "P1D",
        }),
        Object::Event {
            title,
            day: d,
            hour,
            minutes,
            ..
        } => json!({
            "uid": uid, "title": title, "start": format!("{}T{hour:02}:00:00", day(*d)),
            "timeZone": "Etc/UTC", "duration": duration(*minutes),
        }),
        Object::Task {
            title,
            due_day,
            done,
            ..
        } => {
            let mut t = json!({
                "uid": uid, "title": title, "showWithoutTime": true,
                "progress": if *done { "completed" } else { "needs-action" },
            });
            if let Some(d) = due_day {
                t["due"] = json!(format!("{}T00:00:00", day(*d)));
            }
            t
        }
        Object::Contact { name, email, .. } => {
            let mut c = json!({ "uid": uid, "name": { "full": name } });
            if let Some(e) = email {
                c["emails"] = json!([{ "address": e }]);
            }
            c
        }
        Object::Group { .. } => return Err("the write API does not create groups".into()),
    };
    Ok(v.as_object().cloned().unwrap_or_default())
}

/// `minutes` as an ISO 8601 duration in hours and minutes, as providers
/// give it back (`PT1H30M`, not `PT90M`).
fn duration(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("PT{m}M"),
        (h, 0) => format!("PT{h}H"),
        (h, m) => format!("PT{h}H{m}M"),
    }
}

#[test]
fn a_patch_names_the_own_address_and_days() {
    let patch = json!({
        "participants/{me}/participationStatus": "accepted",
        "start": "{day:2}T14:00:00",
        "participants/b@x.test": { "email": "b@x.test", "note": "{me}" },
    });
    let got = fill(patch.as_object().cloned().unwrap_or_default(), "me@x.test").expect("fill");
    let want = json!({
        "participants/me@x.test/participationStatus": "accepted",
        "start": format!("{}T14:00:00", day(2)),
        "participants/b@x.test": { "email": "b@x.test", "note": "me@x.test" },
    });
    assert_eq!(Value::Object(got), want);
    let open = json!({ "start": "{day:2" });
    assert!(fill(open.as_object().cloned().unwrap_or_default(), "m").is_err());
}

#[test]
fn durations_come_in_hours_and_minutes() {
    assert_eq!(duration(90), "PT1H30M");
    assert_eq!(duration(60), "PT1H");
    assert_eq!(duration(15), "PT15M");
}
