//! Writes (docs/plan/phase3.md 5.2 and 5.3, checkpoint K6): `PUT` and
//! `DELETE` with ETag preconditions, and `locate` by `GET` of the object's
//! URL.
//!
//! - A create goes to `{collection}/{client key}.ics|.vcf`, so the same
//!   delivery always names the same resource and `locate` finds it again.
//!   `If-None-Match: *` only where the server keeps an existing object
//!   ([`WriteRules::caldav_create_star`], [`WriteRules::carddav_create_star`]).
//! - An update or delete names a key inside its collection; any other key
//!   fails before anything is sent.
//! - An update or delete carries `If-Match` with the stored ETag. Where that
//!   is not enforced (a synthetic validator: the server gave no ETag; iCloud
//!   CardDAV `DELETE`), the adapter `GET`s the object first and compares.
//! - A `PUT` answer carries no body we trust (iCloud rewrites foreign
//!   `VTIMEZONE`s, T14 4.2): every applied write asks the engine to refetch.
//! - Once a request is out, a lost answer (timeout, reset) and every `5xx`
//!   (`503` with `Retry-After` and `507` too) is [`ApplyOutcome::Uncertain`],
//!   never an error (K1, `musubi_model::write`): only `locate` can tell
//!   whether the write happened, and its `GET` backs off on its own.

use musubi_model::remote::{CollectionRef, MediaType};
use musubi_model::{
    AccountCx, ApplyOutcome, EntityKind, Located, Raw, Rejection, RemoteKey, RemoteObject,
    SyncError, Validator, WriteOp, WriteRequest,
};
use reqwest::Url;
use reqwest::header::ETAG;

use crate::DavProvider;
use crate::net::{Mode, NetError, Reply, Session};
use crate::profile::WriteRules;
use crate::state::State;
use crate::sync::body_validator;

/// Where a write goes.
pub(crate) struct Target {
    pub(crate) key: String,
    pub(crate) url: Url,
}

/// Media type, file extension and `Content-Type` of a writable kind.
fn format(kind: EntityKind) -> Result<(MediaType, &'static str, &'static str), SyncError> {
    match kind {
        EntityKind::Event | EntityKind::Task => {
            Ok((MediaType::Calendar, "ics", "text/calendar; charset=utf-8"))
        }
        EntityKind::Contact => Ok((MediaType::VCard, "vcf", "text/vcard; charset=utf-8")),
        k => Err(SyncError::Permanent(
            format!("DAV does not write {k:?}").into(),
        )),
    }
}

/// The key of the resource a create of `kind` makes in `collection` under
/// `client_key`: `<collection>/<client_key>.ics|.vcf`. `None` for a client
/// key that is no safe resource name or a kind DAV does not write.
pub fn created_key(
    collection: &CollectionRef,
    kind: EntityKind,
    client_key: &RemoteKey,
) -> Option<RemoteKey> {
    let name = &client_key.0;
    // The key becomes one path segment: nothing that could leave it.
    let safe = !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let (_, ext, _) = format(kind).ok()?;
    let dir = collection.0.trim_end_matches('/');
    safe.then(|| RemoteKey(format!("{dir}/{name}.{ext}")))
}

/// The object a request names: the new resource of a create, else its target.
fn target(st: &State, req: &WriteRequest) -> Result<Target, SyncError> {
    let (collection, key) = match &req.op {
        WriteOp::Create {
            collection,
            client_key,
            ..
        } => {
            format(req.kind)?;
            let key = created_key(collection, req.kind, client_key).ok_or_else(|| {
                SyncError::Permanent("client key is not a safe resource name".into())
            })?;
            (&collection.0, key.0)
        }
        WriteOp::Update { target, .. } | WriteOp::Delete { target, .. } => {
            (&target.collection.0, target.key.0.clone())
        }
        _ => return Err(SyncError::Permanent("unknown write operation".into())),
    };
    let col = st.col(collection)?;
    let url = col.url(&key)?;
    // Checked on the parsed URL, so `..` segments cannot leave the collection.
    let dir = format!("{}/", col.url(collection)?.path().trim_end_matches('/'));
    if !url.path().starts_with(&dir) || url.path().len() == dir.len() {
        return Err(SyncError::Permanent(
            "write key is not inside its collection".into(),
        ));
    }
    Ok(Target { key, url })
}

fn synthetic(v: &Validator) -> bool {
    v.0.starts_with("musubi:")
}

fn etag(r: &Reply) -> Option<Validator> {
    r.headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|v| Validator(v.to_owned()))
}

/// Sends a write. `None`: the request may have reached the server and its
/// answer is lost.
async fn send(
    s: &Session<'_>,
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: Option<(&str, Vec<u8>)>,
) -> Result<Option<Reply>, SyncError> {
    match s.request(method, url, headers, body).await {
        Ok(r) => Ok(Some(r)),
        // Connect, DNS and TLS failures happen before anything is sent.
        Err(NetError::Http(e)) if !e.is_connect() => {
            tracing::warn!(method, error = %e, "DAV write answer lost");
            Ok(None)
        }
        // The answer started, so the server has the request.
        Err(NetError::TooLarge) => Ok(None),
        Err(e) => Err(e.into_sync()),
    }
}

/// The object as the server holds it now; `None` when it is gone.
pub(crate) async fn current(
    s: &Session<'_>,
    t: &Target,
    kind: EntityKind,
) -> Result<Option<RemoteObject>, SyncError> {
    let r = s
        .request("GET", &t.url, &[], None)
        .await
        .map_err(NetError::into_sync)?;
    match r.status {
        404 | 410 => Ok(None),
        200 => {
            let (media_type, ..) = format(kind)?;
            let raw = Raw {
                media_type,
                body: r.body.clone(),
            };
            let kind = musubi_ical::kind_of(&raw).unwrap_or(kind);
            let validator = etag(&r).unwrap_or_else(|| body_validator(&raw));
            Ok(Some(RemoteObject::new(
                RemoteKey(t.key.clone()),
                kind,
                validator,
                raw,
            )))
        }
        _ => Err(r.error(s.cx.clock.now())),
    }
}

/// Applied, with the key and the body as sent; the engine refetches the
/// stored body, which the server may have rewritten, and compares `etag`
/// with the validator it finds.
fn applied(t: &Target, kind: EntityKind, raw: &Raw, etag: Option<Validator>) -> ApplyOutcome {
    let v = etag.clone().unwrap_or_else(|| body_validator(raw));
    let mut out = ApplyOutcome::applied(RemoteObject::new(
        RemoteKey(t.key.clone()),
        kind,
        v,
        raw.clone(),
    ));
    if let ApplyOutcome::Applied {
        validator, refetch, ..
    } = &mut out
    {
        *validator = etag;
        *refetch = true;
    }
    out
}

/// The outcome of an answer every operation reads the same way.
///
/// Unlike reads ([`Reply::error`]), a `5xx` is never an error here: a gateway
/// may answer `503` after the backend stored the write.
fn common(s: &Session<'_>, method: &str, r: &Reply) -> Result<ApplyOutcome, SyncError> {
    match r.status {
        401 | 429 => Err(r.error(s.cx.clock.now())),
        500..=599 => Ok(ApplyOutcome::Uncertain),
        c => Ok(ApplyOutcome::rejected(Rejection::Other(format!(
            "DAV {method} answered {c}"
        )))),
    }
}

/// When `If-Match` would not be enforced: compares the current validator
/// with `expected` first. `Some` is the conflict to return instead of writing.
///
/// With a synthetic validator the comparison is of `body_validator` over the
/// `GET` body against the one over the listed `calendar-data`; a server that
/// serialises the two differently gives one false conflict, after which the
/// engine stores the `GET` body it got back and the next attempt matches.
// shortcut: a change between this GET and the write is overwritten (risk R5), upgrade when the server enforces If-Match.
async fn precheck(
    s: &Session<'_>,
    t: &Target,
    kind: EntityKind,
    expected: &Validator,
) -> Result<Option<ApplyOutcome>, SyncError> {
    Ok(match current(s, t, kind).await? {
        Some(o) if &o.validator == expected => None,
        now => Some(ApplyOutcome::conflict(now)),
    })
}

pub(crate) async fn apply(
    p: &DavProvider,
    cx: &AccountCx,
    req: &WriteRequest,
) -> Result<ApplyOutcome, SyncError> {
    let st = State::of(cx, p.net.profile)?;
    let s = Session::new(&p.net, cx, &st.origins, Mode::Run)?;
    let rules: WriteRules = p.net.profile.write();
    let t = target(&st, req)?;
    let (_, _, content_type) = format(req.kind)?;
    match &req.op {
        WriteOp::Create { body, .. } => {
            let starred = if req.kind == EntityKind::Contact {
                rules.carddav_create_star
            } else {
                rules.caldav_create_star
            };
            let star = [("If-None-Match", "*")];
            let headers: &[_] = if starred { &star } else { &[] };
            let sent = Some((content_type, body.body.clone()));
            let Some(r) = send(&s, "PUT", &t.url, headers, sent).await? else {
                return Ok(ApplyOutcome::Uncertain);
            };
            match r.status {
                200..=299 => Ok(applied(&t, req.kind, body, etag(&r))),
                412 => Ok(ApplyOutcome::key_taken(None)),
                // iCloud CardDAV refuses `If-None-Match: *` on an existing
                // card with `403` (T14 3.2); any other `403` is a rejection.
                403 if starred => match current(&s, &t, req.kind).await? {
                    Some(now) => Ok(ApplyOutcome::key_taken(Some(now))),
                    None => common(&s, "PUT", &r),
                },
                // The collection is gone (RFC 4918 9.7.1: 409 for a missing parent).
                404 | 409 => Err(SyncError::Rediscover),
                _ => common(&s, "PUT", &r),
            }
        }
        WriteOp::Update { base, body, .. } => {
            let tag = if synthetic(&base.validator) {
                if let Some(c) = precheck(&s, &t, req.kind, &base.validator).await? {
                    return Ok(c);
                }
                None
            } else {
                Some(("If-Match", base.validator.0.as_str()))
            };
            let headers: Vec<_> = tag.into_iter().collect();
            let sent = Some((content_type, body.body.clone()));
            let Some(r) = send(&s, "PUT", &t.url, &headers, sent).await? else {
                return Ok(ApplyOutcome::Uncertain);
            };
            match r.status {
                200..=299 => Ok(applied(&t, req.kind, body, etag(&r))),
                404 | 412 => Ok(ApplyOutcome::conflict(None)),
                _ => common(&s, "PUT", &r),
            }
        }
        WriteOp::Delete { validator, .. } => {
            let unenforced = synthetic(validator)
                || (req.kind == EntityKind::Contact && !rules.carddav_delete_conditional);
            if unenforced && let Some(c) = precheck(&s, &t, req.kind, validator).await? {
                return Ok(c);
            }
            let tag = (!synthetic(validator)).then_some(("If-Match", validator.0.as_str()));
            let headers: Vec<_> = tag.into_iter().collect();
            let Some(r) = send(&s, "DELETE", &t.url, &headers, None).await? else {
                return Ok(ApplyOutcome::Uncertain);
            };
            match r.status {
                200..=299 => Ok(ApplyOutcome::deleted()),
                404 | 412 => Ok(ApplyOutcome::conflict(None)),
                _ => common(&s, "DELETE", &r),
            }
        }
        _ => Err(SyncError::Permanent("unknown write operation".into())),
    }
}

/// `GET` of the object the request names. The engine compares what it finds
/// with what it sent by UID and projection, not bytes: the server may have
/// rewritten the body.
pub(crate) async fn locate(
    p: &DavProvider,
    cx: &AccountCx,
    req: &WriteRequest,
) -> Result<Located, SyncError> {
    let st = State::of(cx, p.net.profile)?;
    let s = Session::new(&p.net, cx, &st.origins, Mode::Run)?;
    let t = target(&st, req)?;
    Ok(match current(&s, &t, req.kind).await? {
        Some(o) => Located::found(o),
        None => Located::Absent,
    })
}
