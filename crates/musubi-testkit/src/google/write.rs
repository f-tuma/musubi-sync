//! Writes (docs/plan/phase3.md K5): Calendar `events.insert`, `patch` and
//! `delete`; Tasks `tasks.insert`, `patch` and `delete`; People
//! `createContact`, `updateContact` and `deleteContact`. Preconditions and
//! error bodies follow the live answers T13 recorded
//! (`musubi-google/tests/fixtures/live/t13/`, FIDELITY.md "Writes").
//!
//! `patch` applies a JSON Merge Patch (RFC 7386) as Google does. Every
//! write commits before [`FakeGoogle::lose_answers`] can drop its answer or
//! [`FakeGoogle::garble_answers`] can spoil it.

use axum::body::Bytes;
use axum::extract::{Path, Query, State as AxState};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::people::{self, masked, person_fields};
use super::tasks;
use super::{
    Endpoint, FakeGoogle, Params, St, State, bad_request, error, event_or_instance, is_cancelled,
    not_found, ok, params, req_line, when,
};

impl FakeGoogle {
    /// Makes the next `times` writes to `endpoint` commit and then drop the
    /// connection without an answer (a timeout after the server stored it).
    pub fn lose_answers(&self, endpoint: Endpoint, times: u32) {
        self.inner
            .lock()
            .lost
            .push((endpoint, Spoil::Dropped, times));
    }

    /// Makes the next `times` writes to `endpoint` commit and then answer
    /// `200` with a body that is not JSON (a proxy mangling the answer).
    pub fn garble_answers(&self, endpoint: Endpoint, times: u32) {
        self.inner
            .lock()
            .lost
            .push((endpoint, Spoil::Garbled, times));
    }

    /// Makes the next `times` conditional writes to `endpoint` (`patch`,
    /// `delete`, `updateContact`) find their resource changed by `change`
    /// (a JSON Merge Patch, applied as a new version) just before the
    /// precondition check: a concurrent edit, so the client's validator is
    /// stale and the write answers Google's `412` (People: `400
    /// FAILED_PRECONDITION`).
    pub fn stale_validators(&self, endpoint: Endpoint, change: Value, times: u32) {
        self.inner.lock().stale.push((endpoint, change, times));
    }

    /// Makes the next `times` `events.insert` with a client `id` find that
    /// id taken by another event (`409 duplicate`), as when an id collides.
    pub fn occupy_ids(&self, times: u32) {
        self.inner.lock().occupied += times;
    }
}

/// Marks the answer of a write that was handled, for [`FakeGoogle::answering`].
#[derive(Clone)]
pub(super) struct Committed;

/// How the answer of a committed write is spoiled.
#[derive(Clone, Copy)]
pub(super) enum Spoil {
    /// No answer at all.
    Dropped,
    /// `200` with a body that is not JSON.
    Garbled,
}

impl State {
    /// How this answer is to be spoiled, if at all; counts it down.
    fn spoil(&mut self, endpoint: Endpoint) -> Option<Spoil> {
        let hit = self
            .lost
            .iter_mut()
            .find(|(e, _, n)| *n > 0 && e.covers(endpoint))?;
        hit.2 -= 1;
        let spoil = hit.1;
        self.lost.retain(|(_, _, n)| *n > 0);
        Some(spoil)
    }

    /// The concurrent change this write is to find, if any; counts it down.
    fn stale_change(&mut self, endpoint: Endpoint) -> Option<Value> {
        let hit = self
            .stale
            .iter_mut()
            .find(|(e, _, n)| *n > 0 && e.covers(endpoint))?;
        hit.2 -= 1;
        let change = hit.1.clone();
        self.stale.retain(|(_, _, n)| *n > 0);
        Some(change)
    }
}

/// Ends the connection task without an answer; the panic hook is skipped.
fn drop_answer() -> ! {
    std::panic::resume_unwind(Box::new("answer lost after commit"))
}

/// Answers `resp` unless the answer is to be spoiled.
fn finish(
    mut s: std::sync::MutexGuard<'_, State>,
    endpoint: Endpoint,
    mut resp: Response,
) -> Response {
    match s.spoil(endpoint) {
        None => {
            resp.extensions_mut().insert(Committed);
            resp
        }
        Some(Spoil::Garbled) => (StatusCode::OK, "<html>garbled</html>").into_response(),
        Some(Spoil::Dropped) => {
            drop(s);
            drop_answer()
        }
    }
}

/// A resource a conditional write targets.
enum Resource<'a> {
    /// Calendar and event id.
    Event(&'a str, &'a str),
    /// Task list and task id.
    Task(&'a str, &'a str),
    /// `people/…`.
    Contact(&'a str),
}

/// Applies the concurrent change a [`FakeGoogle::stale_validators`] fault
/// scripted for this write, if any, as a new version of the resource.
fn concurrent(s: &mut State, epoch: jiff::Timestamp, endpoint: Endpoint, r: Resource<'_>) {
    let Some(change) = s.stale_change(endpoint) else {
        return;
    };
    match r {
        Resource::Event(cal, id) => {
            if let Some(ev) = s.calendar(cal).and_then(|c| c.events.get(id)) {
                let mut body = ev.body.clone();
                merge(&mut body, &change);
                s.put(epoch, cal, body);
            }
        }
        Resource::Task(list, id) => {
            if let Some(t) = tasks::task(s, list, id) {
                let mut body = t.clone();
                merge(&mut body, &change);
                tasks::put_task(s, epoch, list, body);
            }
        }
        Resource::Contact(name) => {
            if let Some(p) = people::contact(s, name) {
                let mut body = p.clone();
                merge(&mut body, &change);
                people::put_contact(s, epoch, body);
            }
        }
    }
}

/// T13: a stale `If-Match` on `patch` (Calendar and Tasks alike).
fn stale_patch() -> Response {
    let body = json!({ "error": {
        "code": 412,
        "message": "Precondition check failed.",
        "errors": [{ "message": "Precondition check failed.", "domain": "global", "reason": "failedPrecondition" }],
        "status": "FAILED_PRECONDITION",
    }});
    (StatusCode::PRECONDITION_FAILED, axum::Json(body)).into_response()
}

/// T13: a stale `If-Match` on `delete` (Calendar and Tasks alike): no `status`.
fn stale_delete() -> Response {
    let body = json!({ "error": {
        "errors": [{
            "domain": "global",
            "reason": "conditionNotMet",
            "message": "Precondition Failed",
            "locationType": "header",
            "location": "If-Match",
        }],
        "code": 412,
        "message": "Precondition Failed",
    }});
    (StatusCode::PRECONDITION_FAILED, axum::Json(body)).into_response()
}

/// People's `google.rpc.Status` without details (T13 has no reasons).
fn rpc(status: StatusCode, name: &str, message: &str) -> Response {
    let body = json!({ "error": { "code": status.as_u16(), "message": message, "status": name }});
    (status, axum::Json(body)).into_response()
}

/// `If-Match` matches `etag`, or is absent.
fn matches(h: &HeaderMap, etag: &Value) -> bool {
    match h.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
        None | Some("*") => true,
        Some(v) => etag.as_str() == Some(v),
    }
}

/// RFC 7386: objects merge, `null` removes, anything else replaces.
fn merge(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    let t = target.as_object_mut().expect("an object");
    for (k, v) in p {
        if v.is_null() {
            t.remove(k);
        } else {
            merge(t.entry(k.clone()).or_insert(Value::Null), v);
        }
    }
}

fn object(body: &[u8]) -> Result<Value, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(bad_request("Parse Error")),
    }
}

/// `sendUpdates` as Google accepts it; `true` for `none`.
fn send_updates(q: Vec<(String, String)>) -> Result<bool, Response> {
    let p = params(q, &["sendUpdates"])?;
    match p.get("sendUpdates").map(String::as_str) {
        None | Some("all" | "externalOnly") => Ok(false),
        Some("none") => Ok(true),
        Some(_) => Err(bad_request("Invalid sendUpdates value")),
    }
}

/// Refuses a silent write of an event with attendees. Google accepts it;
/// the fake does not, because musubi never writes one (plan 5.5).
fn not_silent(none: bool, event: &Value) -> Result<(), Response> {
    let attendees = event["attendees"].as_array().is_some_and(|a| !a.is_empty());
    if none && attendees {
        return Err(bad_request(
            "sendUpdates=none on an event with attendees (fake guard, plan 5.5)",
        ));
    }
    Ok(())
}

// --------------------------------------------------------------- Calendar

pub(super) async fn events_insert(
    AxState(g): St,
    Path(cal): Path<String>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::EventsInsert;
    if let Err(r) = g.enter(e, req_line("POST", &uri), &h).await {
        return r;
    }
    let none = match send_updates(q) {
        Ok(none) => none,
        Err(r) => return r,
    };
    let event = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = not_silent(none, &event) {
        return r;
    }
    if when(&event["start"]).is_none() || when(&event["end"]).is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            "global",
            "required",
            "Missing end time.",
        );
    }
    let mut s = g.lock();
    let Some(c) = s.calendar(&cal) else {
        return not_found();
    };
    if let Some(id) = event["id"].as_str() {
        let valid = (5..=1024).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'v').contains(&b));
        // Live Google refuses a client id next to any `iCalUID` (K11 8.1).
        if !valid || event.get("iCalUID").is_some() {
            return error(
                StatusCode::BAD_REQUEST,
                "global",
                "invalid",
                "Invalid resource id value.",
            );
        }
        // A deleted event keeps its id (T13).
        let taken = c.events.contains_key(id);
        if !taken && s.occupied > 0 {
            s.occupied -= 1;
            let squatter = json!({ "id": id, "summary": "Occupied", "start": event["start"], "end": event["end"] });
            s.put(g.config.epoch, &cal, squatter);
            let msg = "The requested identifier already exists.";
            return error(StatusCode::CONFLICT, "global", "duplicate", msg);
        }
        if taken {
            let msg = "The requested identifier already exists.";
            return error(StatusCode::CONFLICT, "global", "duplicate", msg);
        }
    }
    let id = s.put(g.config.epoch, &cal, event);
    let cal = s.resolve(&cal);
    g.notify(&mut s, &cal);
    let stored = s.calendars[&cal].events[&id].body.clone();
    finish(s, e, ok(stored))
}

pub(super) async fn events_patch(
    AxState(g): St,
    Path((cal, id)): Path<(String, String)>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::EventsPatch;
    if let Err(r) = g.enter(e, req_line("PATCH", &uri), &h).await {
        return r;
    }
    let none = match send_updates(q) {
        Ok(none) => none,
        Err(r) => return r,
    };
    let patch = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut s = g.lock();
    concurrent(&mut s, g.config.epoch, e, Resource::Event(&cal, &id));
    // An unchanged instance of a series becomes an event of its own.
    let Some(mut event) = s.calendar(&cal).and_then(|c| event_or_instance(c, &id)) else {
        return not_found();
    };
    if !matches(&h, &event["etag"]) {
        return stale_patch();
    }
    let when_before = (event["start"].clone(), event["end"].clone());
    merge(&mut event, &patch);
    event["id"] = json!(id);
    if (event["start"].clone(), event["end"].clone()) != when_before {
        reset_replies(&mut event);
    }
    if !is_cancelled(&event) && when(&event["start"]).is_none() {
        return bad_request("Invalid start time.");
    }
    if let Err(r) = not_silent(none, &event) {
        return r;
    }
    s.put(g.config.epoch, &cal, event);
    let cal = s.resolve(&cal);
    g.notify(&mut s, &cal);
    let stored = s.calendars[&cal].events[&id].body.clone();
    finish(s, e, ok(stored))
}

/// A moved meeting asks every attendee again: Google sets each reply but
/// the organizer's to `needsAction`, the organizer's earlier writes of
/// replies included (docs/research/phase3/live-t9.md).
fn reset_replies(event: &mut Value) {
    for a in event["attendees"].as_array_mut().into_iter().flatten() {
        if a["organizer"] != true {
            a["responseStatus"] = json!("needsAction");
        }
    }
}

pub(super) async fn events_delete(
    AxState(g): St,
    Path((cal, id)): Path<(String, String)>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
) -> Response {
    let e = Endpoint::EventsDelete;
    if let Err(r) = g.enter(e, req_line("DELETE", &uri), &h).await {
        return r;
    }
    let none = match send_updates(q) {
        Ok(none) => none,
        Err(r) => return r,
    };
    let mut s = g.lock();
    concurrent(&mut s, g.config.epoch, e, Resource::Event(&cal, &id));
    let Some(ev) = s.calendar(&cal).and_then(|c| c.events.get(&id)) else {
        return not_found();
    };
    if is_cancelled(&ev.body) {
        return error(
            StatusCode::GONE,
            "global",
            "deleted",
            "Resource has been deleted",
        );
    }
    if !matches(&h, &ev.body["etag"]) {
        return stale_delete();
    }
    if let Err(r) = not_silent(none, &ev.body) {
        return r;
    }
    let mut tombstone = ev.body.clone();
    tombstone["status"] = json!("cancelled");
    s.put(g.config.epoch, &cal, tombstone);
    let cal = s.resolve(&cal);
    g.notify(&mut s, &cal);
    finish(s, e, StatusCode::NO_CONTENT.into_response())
}

// ------------------------------------------------------------------ Tasks

pub(super) async fn tasks_insert(
    AxState(g): St,
    Path(list): Path<String>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::TasksInsert;
    if let Err(r) = g.enter(e, req_line("POST", &uri), &h).await {
        return r;
    }
    if let Err(r) = params(q, &[]) {
        return r;
    }
    let mut task = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Live `tasks.insert` ignores a client id (T10).
    if let Some(t) = task.as_object_mut() {
        t.remove("id");
    }
    let mut s = g.lock();
    if !s.task_lists.contains_key(&list) {
        return not_found();
    }
    let id = tasks::put_task(&mut s, g.config.epoch, &list, task);
    let stored = tasks::task(&s, &list, &id).cloned().unwrap_or_default();
    finish(s, e, ok(stored))
}

pub(super) async fn tasks_patch(
    AxState(g): St,
    Path((list, id)): Path<(String, String)>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::TasksPatch;
    if let Err(r) = g.enter(e, req_line("PATCH", &uri), &h).await {
        return r;
    }
    if let Err(r) = params(q, &[]) {
        return r;
    }
    let patch = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut s = g.lock();
    concurrent(&mut s, g.config.epoch, e, Resource::Task(&list, &id));
    let Some(old) = tasks::task(&s, &list, &id).filter(|t| t["deleted"] != true) else {
        return not_found();
    };
    if !matches(&h, &old["etag"]) {
        return stale_patch();
    }
    let mut task = old.clone();
    merge(&mut task, &patch);
    task["id"] = json!(id);
    if task
        .get("due")
        .and_then(Value::as_str)
        .is_some_and(|d| d.parse::<jiff::Timestamp>().is_err())
    {
        return bad_request("Invalid value for: due");
    }
    tasks::put_task(&mut s, g.config.epoch, &list, task);
    let stored = tasks::task(&s, &list, &id).cloned().unwrap_or_default();
    finish(s, e, ok(stored))
}

pub(super) async fn tasks_delete(
    AxState(g): St,
    Path((list, id)): Path<(String, String)>,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
) -> Response {
    let e = Endpoint::TasksDelete;
    if let Err(r) = g.enter(e, req_line("DELETE", &uri), &h).await {
        return r;
    }
    if let Err(r) = params(q, &[]) {
        return r;
    }
    let mut s = g.lock();
    concurrent(&mut s, g.config.epoch, e, Resource::Task(&list, &id));
    let Some(old) = tasks::task(&s, &list, &id).filter(|t| t["deleted"] != true) else {
        return not_found();
    };
    if !matches(&h, &old["etag"]) {
        return stale_delete();
    }
    tasks::delete_task(&mut s, g.config.epoch, &list, &id);
    finish(s, e, StatusCode::NO_CONTENT.into_response())
}

// ----------------------------------------------------------------- People

/// Output-only fields a client body may carry; the server sets them.
const PERSON_OUTPUT: &[&str] = &["resourceName", "etag", "metadata"];

pub(super) async fn create_contact(
    AxState(g): St,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::PeopleCreate;
    if let Err(r) = g.enter(e, req_line("POST", &uri), &h).await {
        return r;
    }
    let p = match params(q, &["personFields"]) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let mut person = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(o) = person.as_object_mut() {
        o.retain(|k, _| !PERSON_OUTPUT.contains(&k.as_str()));
    }
    let mut s = g.lock();
    let name = people::put_contact(&mut s, g.config.epoch, person);
    let stored = people::contact(&s, &name).cloned().unwrap_or_default();
    // Without `personFields` the answer has every field (T13 sends all).
    let resp = match person_fields(&p) {
        Ok(f) => masked(&stored, &f),
        Err(_) => stored,
    };
    finish(s, e, ok(resp))
}

/// `PATCH people/{id}:updateContact` and `DELETE people/{id}:deleteContact`
/// share the route of `people.get`.
pub(super) async fn person_write(
    g: St,
    Path(id): Path<String>,
    method: axum::http::Method,
    uri: Uri,
    h: HeaderMap,
    q: Params,
    body: Bytes,
) -> Response {
    match (method.as_str(), id.split_once(':')) {
        ("PATCH", Some((id, "updateContact"))) => update_contact(g, id, uri, h, q, body).await,
        ("DELETE", Some((id, "deleteContact"))) => delete_contact(g, id, uri, h, q).await,
        _ => not_found(),
    }
}

/// The fields `people.updateContact` takes at most one entry of.
const SINGLETONS: [&str; 4] = ["biographies", "birthdays", "genders", "names"];

/// The entry is of the contact source, as one without a source is taken.
fn of_contact(entry: &Value) -> bool {
    let source = &entry["metadata"]["source"]["type"];
    source.as_str().is_none_or(|t| t == "CONTACT")
}

async fn update_contact(
    AxState(g): St,
    id: &str,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
    body: Bytes,
) -> Response {
    let e = Endpoint::PeopleUpdate;
    if let Err(r) = g.enter(e, req_line("PATCH", &uri), &h).await {
        return r;
    }
    let p = match params(q, &["updatePersonFields", "personFields"]) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(update) = p.get("updatePersonFields").filter(|f| !f.is_empty()) else {
        let msg = "updatePersonFields mask is required. Please specify one or more valid paths.";
        return rpc(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", msg);
    };
    let patch = match object(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = format!("people/{id}");
    let mut s = g.lock();
    concurrent(&mut s, g.config.epoch, e, Resource::Contact(&name));
    let Some(old) = people::contact(&s, &name) else {
        return rpc(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Requested entity was not found.",
        );
    };
    // T13: no etag is INVALID_ARGUMENT, a stale one FAILED_PRECONDITION.
    match patch["etag"].as_str() {
        None => {
            let msg = "Request must set person.etag or person.metadata.sources.etag for the source that is being updated.";
            return rpc(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", msg);
        }
        Some(t) if old["etag"].as_str() != Some(t) => {
            let msg = "Request person.etag is different than the current person.etag. Clear local cache and get the latest person.";
            return rpc(StatusCode::BAD_REQUEST, "FAILED_PRECONDITION", msg);
        }
        Some(_) => {}
    }
    let mut person = old.clone();
    for f in update.split(',') {
        let sent = patch[f].as_array().cloned().unwrap_or_default();
        if SINGLETONS.contains(&f) && sent.len() > 1 {
            let msg = format!("person.{f} is a singleton for contact sources.");
            return rpc(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", &msg);
        }
        // Data of other sources in the request is ignored, in the person kept.
        let kept = old[f].as_array().cloned().unwrap_or_default();
        let all: Vec<Value> = sent
            .into_iter()
            .filter(of_contact)
            .chain(kept.into_iter().filter(|e| !of_contact(e)))
            .collect();
        if !all.is_empty() {
            person[f] = all.into();
        } else if let Some(o) = person.as_object_mut() {
            o.remove(f);
        }
    }
    people::put_contact(&mut s, g.config.epoch, person);
    let stored = people::contact(&s, &name).cloned().unwrap_or_default();
    let resp = match person_fields(&p) {
        Ok(f) => masked(&stored, &f),
        Err(_) => stored,
    };
    finish(s, e, ok(resp))
}

async fn delete_contact(
    AxState(g): St,
    id: &str,
    uri: Uri,
    h: HeaderMap,
    Query(q): Params,
) -> Response {
    let e = Endpoint::PeopleDelete;
    if let Err(r) = g.enter(e, req_line("DELETE", &uri), &h).await {
        return r;
    }
    if let Err(r) = params(q, &[]) {
        return r;
    }
    let name = format!("people/{id}");
    let mut s = g.lock();
    if people::contact(&s, &name).is_none() {
        let msg = "generic::NOT_FOUND: Contact person resources are not found.";
        return rpc(StatusCode::NOT_FOUND, "NOT_FOUND", msg);
    }
    people::delete_contact(&mut s, &name);
    finish(s, e, ok(json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_follows_rfc_7386() {
        let mut t = json!({ "a": 1, "s": { "date": "x", "k": 1 }, "l": [1] });
        merge(
            &mut t,
            &json!({ "a": null, "s": { "date": null, "dateTime": "y" }, "l": [2] }),
        );
        assert_eq!(t, json!({ "s": { "k": 1, "dateTime": "y" }, "l": [2] }));
    }
}
