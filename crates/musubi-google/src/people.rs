//! Google People (plan 6.3): one fixed [`EntityKind::Contact`] collection,
//! `people.connections.list` with a sync token, and [`PeopleCodec`].
//!
//! A full read requests a sync token; deltas read with it and see deleted
//! contacts as `metadata.deleted: true`. The token expires (7 days after the
//! full read that issued it), so roughly once a week the delta is rejected
//! and the engine starts a full read again.

use musubi_model::provider::{Access, BoxStream, FetchHint, Pass, RemoteCollection};
use musubi_model::{
    AccountCx, ChangePage, CollectionRef, Cursor, EntityKind, RemoteKey, RemoteObject, SyncError,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::provider::{
    GoogleProvider, body, error_for, excerpt, join, pages, permanent, raw_object,
};

mod codec;

pub use codec::PeopleCodec;
pub(crate) use codec::{FieldMetadata, NAME_FIELDS, SINGLES, chosen, decode, metadata, written};

/// The contacts collection: there is exactly one per account.
pub(crate) const COLLECTION: &str = "people/me/connections";
/// Largest `connections.list` page Google serves.
const MAX_PAGE: u32 = 1000;
/// Everything [`PeopleCodec`] reads, plus what stays in the raw layer only
/// (`memberships`, `clientData`). Part of the cursor, so a change here forces
/// a full read: Google accepts a token issued for other fields (T10), but a
/// delta would not fill a new field in for contacts that did not change.
pub(crate) const PERSON_FIELDS: &str = "addresses,biographies,birthdays,clientData,\
emailAddresses,memberships,metadata,names,nicknames,organizations,phoneNumbers,photos,urls";

/// What the engine stores as [`Cursor`] for the contacts (plan 3.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum PeopleCursor {
    /// A full read: mid-pass with `page`; `None` after a last page that
    /// brought no sync token, so the next pass reads everything again.
    Full {
        page: Option<String>,
        fields: String,
        /// `pageSize` of the pass while `page` is set: Google binds a page
        /// token to the parameters that issued it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u32>,
    },
    /// A delta from `token`; `page` while the delta spans several pages.
    Sync {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<String>,
        fields: String,
        /// As in `Full`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u32>,
    },
}

/// One `connections.list` request of a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Query {
    /// The sync token of a delta.
    token: Option<String>,
    page: Option<String>,
    /// `pageSize`, the same on every page of a pass.
    size: u32,
}

impl Query {
    fn pass(&self) -> Pass {
        if self.token.is_some() {
            Pass::Delta
        } else {
            Pass::Full
        }
    }

    /// Contacts have no window: every start without a cursor is a full read.
    /// `size` is the hint's page size; a pass resumed mid-way keeps its own.
    fn start(cursor: Option<Cursor>, size: u32) -> Result<Self, SyncError> {
        let parsed = match cursor {
            None => {
                return Ok(Query {
                    token: None,
                    page: None,
                    size,
                });
            }
            Some(c) => serde_json::from_slice(&c.0),
        };
        match parsed {
            Ok(PeopleCursor::Full {
                page,
                fields,
                size: stored,
            }) if fields == PERSON_FIELDS => Ok(Query {
                token: None,
                page,
                size: stored.unwrap_or(size),
            }),
            Ok(PeopleCursor::Sync {
                token,
                page,
                fields,
                size: stored,
            }) if fields == PERSON_FIELDS => Ok(Query {
                token: Some(token),
                page,
                size: stored.unwrap_or(size),
            }),
            Ok(_) => {
                tracing::info!("contacts cursor is for other personFields; full read");
                Err(SyncError::CursorExpired)
            }
            Err(e) => {
                tracing::warn!(error = %e, "unreadable contacts cursor; full read");
                Err(SyncError::CursorExpired)
            }
        }
    }

    /// The cursor of a pass that continues at `page`.
    fn cursor(&self, page: String) -> PeopleCursor {
        let (page, fields, size) = (Some(page), PERSON_FIELDS.to_owned(), Some(self.size));
        match &self.token {
            Some(token) => PeopleCursor::Sync {
                token: token.clone(),
                page,
                fields,
                size,
            },
            None => PeopleCursor::Full { page, fields, size },
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionsPage {
    #[serde(default)]
    connections: Vec<Box<RawValue>>,
    next_page_token: Option<String>,
    next_sync_token: Option<String>,
}

/// The fields of a person the transport itself needs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonMeta {
    resource_name: String,
    etag: Option<String>,
    #[serde(default)]
    metadata: DeletedMeta,
}

#[derive(Deserialize, Default)]
struct DeletedMeta {
    #[serde(default)]
    deleted: bool,
}

fn person_meta(raw: &RawValue) -> Result<PersonMeta, SyncError> {
    serde_json::from_str(raw.get()).map_err(|e| permanent(format!("person: {e}")))
}

/// Turns one `connections.list` response into a page and the next request.
fn build_page(q: &Query, body: &[u8]) -> Result<(ChangePage, Option<Query>), SyncError> {
    let resp: ConnectionsPage = serde_json::from_slice(body)
        .map_err(|e| permanent(format!("people.connections.list: {e}")))?;
    let pass = q.pass();
    let mut upserts = Vec::new();
    let mut removals = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Each key at most once per page; the last occurrence wins.
    for raw in resp.connections.iter().rev() {
        let meta = person_meta(raw)?;
        if !seen.insert(meta.resource_name.clone()) {
            continue;
        }
        match (meta.metadata.deleted, pass) {
            // A full read lists live contacts only; absence deletes.
            (true, Pass::Full) => {}
            (true, _) => removals.push(RemoteKey(meta.resource_name)),
            (false, _) => upserts.push(raw_object(
                raw,
                &meta.resource_name,
                EntityKind::Contact,
                meta.etag.as_deref(),
            )),
        }
    }
    upserts.reverse();
    removals.reverse();
    let (cursor, next) = match resp.next_page_token {
        Some(page) => (
            q.cursor(page.clone()),
            Some(Query {
                page: Some(page),
                ..q.clone()
            }),
        ),
        None => {
            let cursor = match resp.next_sync_token {
                Some(token) => PeopleCursor::Sync {
                    token,
                    page: None,
                    fields: PERSON_FIELDS.to_owned(),
                    size: None,
                },
                None => {
                    tracing::warn!(
                        ?pass,
                        "connections.list: last page without a sync token; next pass reads everything"
                    );
                    PeopleCursor::Full {
                        page: None,
                        fields: PERSON_FIELDS.to_owned(),
                        size: None,
                    }
                }
            };
            (cursor, None)
        }
    };
    let cursor = Cursor(serde_json::to_vec(&cursor).unwrap_or_default());
    let mut page = ChangePage::new(pass, Some(cursor), next.is_none());
    page.upserts = upserts;
    page.removals = removals;
    Ok((page, next))
}

impl GoogleProvider {
    fn connections_url(&self) -> reqwest::Url {
        join(&self.config.people_base, &["people", "me", "connections"])
    }

    /// Discovery: one `connections.list` with `pageSize=1` proves the scope,
    /// then the fixed contacts collection is found. A missing scope is
    /// [`SyncError::MissingScope`].
    pub(crate) async fn people_probe(
        &self,
        cx: &AccountCx,
        found: &mut Vec<RemoteCollection>,
    ) -> Result<(), SyncError> {
        let mut url = self.connections_url();
        url.query_pairs_mut()
            .append_pair("pageSize", "1")
            .append_pair("personFields", "metadata");
        self.call(cx, self.http.get(url), Some(EntityKind::Contact))
            .await?;
        let mut contacts = RemoteCollection::new(
            CollectionRef(COLLECTION.to_owned()),
            EntityKind::Contact,
            "Kontakty",
            Access::Owner,
        );
        // The API reads the signed-in person's own contacts only.
        contacts.owned = Some(true);
        found.push(contacts);
        Ok(())
    }

    pub(crate) fn people_changes<'a>(
        &'a self,
        cx: &'a AccountCx,
        cursor: Option<Cursor>,
        hint: FetchHint,
    ) -> BoxStream<'a, Result<ChangePage, SyncError>> {
        let size = hint.page_size.map_or(MAX_PAGE, |n| n.get().min(MAX_PAGE));
        pages(Query::start(cursor, size), move |q| self.people_page(cx, q))
    }

    /// One `connections.list` request.
    async fn people_page(
        &self,
        cx: &AccountCx,
        q: Query,
    ) -> Result<(ChangePage, Option<Query>), SyncError> {
        let mut url = self.connections_url();
        {
            // Every page repeats every parameter of the first request.
            let mut p = url.query_pairs_mut();
            p.append_pair("personFields", PERSON_FIELDS);
            p.append_pair("pageSize", &q.size.to_string());
            p.append_pair("requestSyncToken", "true");
            if let Some(token) = &q.token {
                p.append_pair("syncToken", token);
            }
            if let Some(page) = &q.page {
                p.append_pair("pageToken", page);
            }
        }
        let resp = self.send(cx, self.http.get(url)).await?;
        let status = resp.status();
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::GONE) {
            let body = resp.bytes().await.unwrap_or_default();
            // An invalid token is `400 INVALID_ARGUMENT` without ErrorInfo
            // (T10); an expired one is `400 FAILED_PRECONDITION` with
            // `EXPIRED_SYNC_TOKEN` (K10). Whatever Google says about a token or page
            // token, the pass restarts as a full read, which carries neither,
            // so this cannot loop.
            if q.token.is_some() || q.page.is_some() {
                tracing::info!(body = %excerpt(&body), pass = ?q.pass(), "contacts token rejected; full read");
                return Err(SyncError::CursorExpired);
            }
            return Err(permanent(format!("HTTP {status}: {}", excerpt(&body))));
        }
        if !status.is_success() {
            return Err(error_for(resp, cx.clock.now(), Some(EntityKind::Contact)).await);
        }
        build_page(&q, &body(resp).await?)
    }

    /// `people.get`; `None` for a contact that is gone or deleted.
    pub(crate) async fn fetch_person(
        &self,
        cx: &AccountCx,
        key: &RemoteKey,
    ) -> Result<Option<RemoteObject>, SyncError> {
        let id = key
            .0
            .strip_prefix("people/")
            .ok_or_else(|| permanent(format!("not a person resource name: {}", key.0)))?;
        let mut url = join(&self.config.people_base, &["people", id]);
        url.query_pairs_mut()
            .append_pair("personFields", PERSON_FIELDS);
        let resp = self.send(cx, self.http.get(url)).await?;
        match resp.status() {
            StatusCode::NOT_FOUND | StatusCode::GONE => return Ok(None),
            s if !s.is_success() => {
                return Err(error_for(resp, cx.clock.now(), Some(EntityKind::Contact)).await);
            }
            _ => {}
        }
        let body = body(resp).await?;
        let raw: Box<RawValue> =
            serde_json::from_slice(&body).map_err(|e| permanent(format!("people.get: {e}")))?;
        let meta = person_meta(&raw)?;
        Ok((!meta.metadata.deleted).then(|| {
            raw_object(
                &raw,
                &meta.resource_name,
                EntityKind::Contact,
                meta.etag.as_deref(),
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(page: &ChangePage) -> PeopleCursor {
        serde_json::from_slice(&page.cursor.as_ref().unwrap().0).unwrap()
    }

    #[test]
    fn full_read_ends_in_a_sync_cursor_and_skips_deleted() {
        let full = Query::start(None, 7).unwrap();
        let body = br#"{"connections":[
            {"resourceName":"people/c1","etag":"%E1"},
            {"resourceName":"people/c2","metadata":{"deleted":true}}
        ],"nextPageToken":"p2"}"#;
        let (page, next) = build_page(&full, body).unwrap();
        assert_eq!(
            (page.pass, page.last, page.upserts.len()),
            (Pass::Full, false, 1)
        );
        assert!(page.removals.is_empty());
        // A resumed pass keeps its page size whatever the new hint says.
        assert_eq!(
            Query::start(page.cursor.clone(), 50).unwrap(),
            next.clone().unwrap()
        );
        let (page, next) =
            build_page(&next.unwrap(), br#"{"nextSyncToken":"s1","totalPeople":1}"#).unwrap();
        assert!(page.last && next.is_none());
        let delta = Query::start(page.cursor, 50).unwrap();
        assert_eq!(
            delta,
            Query {
                token: Some("s1".into()),
                page: None,
                size: 50,
            }
        );
        let body = br#"{"connections":[{"resourceName":"people/c2","metadata":{"deleted":true}}],
            "nextSyncToken":"s2"}"#;
        let (page, _) = build_page(&delta, body).unwrap();
        assert_eq!(page.pass, Pass::Delta);
        assert_eq!(page.removals, [RemoteKey("people/c2".into())]);
        assert!(matches!(cursor(&page), PeopleCursor::Sync { token, .. } if token == "s2"));
    }

    /// T10's recorded deltas: a created contact is an upsert, a tombstone
    /// with only `resourceName`, `etag` and `metadata` is a removal, and a
    /// delta without changes has neither `connections` nor totals.
    #[test]
    fn recorded_deltas_upsert_created_and_remove_the_tombstone() {
        let delta = Query {
            token: Some("t".into()),
            page: None,
            size: 100,
        };
        let created = include_bytes!("../tests/fixtures/live/t10/people.delta.created.json");
        let (page, _) = build_page(&delta, created).unwrap();
        assert_eq!(page.upserts[0].key.0, "people/c1975428914001392424");
        assert!(page.upserts.len() == 1 && page.removals.is_empty());
        let deleted = include_bytes!("../tests/fixtures/live/t10/people.delta.deleted.json");
        let (page, _) = build_page(&delta, deleted).unwrap();
        assert!(page.upserts.is_empty());
        assert_eq!(
            page.removals,
            [RemoteKey("people/c1975428914001392424".into())]
        );
        // The body of `people.delta.other_fields.json`.
        let (page, next) = build_page(&delta, br#"{"nextSyncToken":"REDACTED"}"#).unwrap();
        assert!(page.last && next.is_none());
        assert!(page.upserts.is_empty() && page.removals.is_empty());
        assert!(matches!(cursor(&page), PeopleCursor::Sync { token, .. } if token == "REDACTED"));
    }

    #[test]
    fn other_person_fields_expire_the_cursor() {
        let c = PeopleCursor::Sync {
            token: "s".into(),
            page: None,
            fields: "names".into(),
            size: None,
        };
        let c = Cursor(serde_json::to_vec(&c).unwrap());
        assert!(matches!(
            Query::start(Some(c), 100),
            Err(SyncError::CursorExpired)
        ));
    }
}
