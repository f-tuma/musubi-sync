//! What the fake DAV server stores, and which resource a path names.

use std::collections::BTreeMap;
use std::sync::MutexGuard;

use axum::http::{HeaderMap, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::{Collection, Fault, Host, Inner, Kind, Obj, Profile, State, faults};

impl State {
    fn bump(&mut self) -> u64 {
        self.version += 1;
        self.version
    }

    pub(super) fn add(&mut self, path: String, kind: Kind, name: &str) {
        let v = self.bump();
        self.collections.insert(
            path,
            Collection {
                kind,
                name: name.to_owned(),
                quirks: Vec::new(),
                objects: BTreeMap::new(),
                min_sync: 0,
                changed: v,
            },
        );
    }

    pub(super) fn store(&mut self, col: &str, name: &str, body: String) {
        let v = self.bump();
        let c = self.collections.get_mut(col).expect("collection");
        c.objects.insert(
            name.to_owned(),
            Obj {
                body: Some(body),
                version: v,
            },
        );
        c.changed = v;
    }

    pub(super) fn tombstone(&mut self, col: &str, name: &str) {
        let v = self.bump();
        let c = self.collections.get_mut(col).expect("collection");
        c.objects.insert(
            name.to_owned(),
            Obj {
                body: None,
                version: v,
            },
        );
        c.changed = v;
    }

    /// Sets `property` of a live object to `value` as a new version.
    pub(super) fn edit(&mut self, path: &str, property: &str, value: &str) {
        let (col, name) = split_object(path);
        let body = self
            .collections
            .get(col)
            .and_then(|c| c.objects.get(name)?.body.clone());
        if let Some(b) = body {
            self.store(col, name, faults::set_property(&b, property, value));
        }
    }

    pub(super) fn touch(&mut self, col: &str, name: &str) {
        let v = self.bump();
        let c = self.collections.get_mut(col).expect("collection");
        if let Some(o) = c.objects.get_mut(name).filter(|o| o.body.is_some()) {
            o.version = v;
            c.changed = v;
        }
    }

    /// The first fault matching the request, consumed.
    pub(super) fn fault(
        &mut self,
        method: &str,
        path: &str,
        report: Option<&str>,
    ) -> Option<Fault> {
        let (col, name) = split_object(path);
        let exists = self
            .collections
            .get(col)
            .and_then(|c| c.objects.get(name))
            .is_some_and(|o| o.body.is_some());
        let i = self.faults.iter().position(|(req, fault, times)| {
            let hit = req.matches(method, path, report);
            let applies = match fault {
                Fault::Truncate(_) | Fault::InvalidSyncToken { .. } => {
                    report == Some("sync-collection")
                }
                Fault::ChangeBeforeMultiget
                | Fault::DeleteBeforeMultiget
                | Fault::AnswerMember { .. } => report.is_some_and(|r| r.ends_with("-multiget")),
                Fault::TimeoutAfterCommit => method == "PUT" || method == "DELETE",
                Fault::StaleValidator { .. } => (method == "PUT" || method == "DELETE") && exists,
                Fault::Rewrite { .. } => method == "PUT",
                _ => true,
            };
            *times > 0 && hit && applies
        })?;
        let (_, fault, times) = &mut self.faults[i];
        *times -= 1;
        Some(fault.clone())
    }
}

impl Inner {
    /// Panics once the fake is broken ([`crate::served::Log::check`]).
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.served.check();
        // Every mutation completes under the lock; a panicking test leaves it consistent.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn split(&self) -> bool {
        self.config.split || self.config.profile == Profile::Icloud
    }

    pub(super) fn principal(&self) -> String {
        format!("/principals/{}/", self.config.user)
    }

    pub(super) fn home(&self, calendars: bool) -> String {
        let kind = if calendars {
            "calendars"
        } else {
            "addressbooks"
        };
        format!("/{kind}/{}/", self.config.user)
    }

    /// Home set href as served by the principal on `host`: a path, or an
    /// absolute URL on the partition host (profile `icloud`).
    pub(super) fn home_href(&self, calendars: bool) -> String {
        let path = self.home(calendars);
        if self.config.profile != Profile::Icloud {
            return path;
        }
        let host = if calendars {
            Host::CaldavPartition
        } else {
            Host::CarddavPartition
        };
        format!("{}{path}", self.bases[&host])
    }

    pub(super) fn authorized(&self, s: &State, headers: &HeaderMap) -> bool {
        let Some(v) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let Some(b64) = v.strip_prefix("Basic ") else {
            return false;
        };
        let Ok(raw) = STANDARD.decode(b64.trim()) else {
            return false;
        };
        raw == format!("{}:{}", self.config.user, s.password).as_bytes()
    }
}

/// One resource of the tree.
#[derive(Clone)]
pub(super) enum Res {
    Root,
    Principal,
    Home(bool),
    Collection(String),
    Object(String, String),
}

pub(super) fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

pub(super) fn split_object(path: &str) -> (&str, &str) {
    let i = path.rfind('/').map_or(0, |i| i + 1);
    path.split_at(i)
}

pub(super) fn resolve(inner: &Inner, s: &State, path: &str) -> Option<Res> {
    if path == "/" {
        return Some(Res::Root);
    }
    if same_path(path, &inner.principal()) {
        return Some(Res::Principal);
    }
    for cal in [true, false] {
        if same_path(path, &inner.home(cal)) {
            return Some(Res::Home(cal));
        }
    }
    let as_col = format!("{}/", path.trim_end_matches('/'));
    if s.collections.contains_key(&as_col) {
        return Some(Res::Collection(as_col));
    }
    let (col, name) = split_object(path);
    let c = s.collections.get(col)?;
    c.objects.get(name)?.body.as_ref()?;
    Some(Res::Object(col.to_owned(), name.to_owned()))
}
