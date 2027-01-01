//! Radicale behind a counting proxy as a conformance target.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::IntoResponse;
use musubi_model::capability::Fidelity;
use musubi_testkit::conformance::{Fault, Kind, Object, Skip, Target};
use musubi_testkit::dav::{self};
use musubi_testkit::google::{self, FakeGoogle};
use musubi_testkit::harness::{self, Api};
use musubi_testkit::radicale::{self, Radicale};
use serde_json::{Value, json};

use super::dav_target::connect_dav;
use super::remote;
use super::render::{ext, member_uids, render, split_path, uid};

/// Radicale (chapter 8.3) behind a counting reverse proxy in this process,
/// so `no_requests` sees what the node sent. Radicale has one calendar for
/// events and tasks and one address book. It cannot inject faults.
pub struct RadicaleTarget {
    pub r: Radicale,
    pub g: FakeGoogle,
    pub proxy: String,
    pub log: Arc<Mutex<Vec<String>>>,
    pub faults: Arc<Mutex<remote::ProxyFaults>>,
    /// The proxy holds `PUT` and `DELETE` while this is true.
    pub held: Arc<tokio::sync::watch::Sender<bool>>,
    pub serve: tokio::task::JoinHandle<()>,
    pub password: String,
    pub account: Option<String>,
    pub next: u64,
}

impl Drop for RadicaleTarget {
    fn drop(&mut self) {
        self.serve.abort();
    }
}

#[derive(Clone)]
struct Proxy {
    upstream: String,
    http: reqwest::Client,
    log: Arc<Mutex<Vec<String>>>,
    faults: Arc<Mutex<remote::ProxyFaults>>,
    held: Arc<tokio::sync::watch::Sender<bool>>,
}

/// Forwards one request to Radicale and logs its label (`METHOD`, or
/// `REPORT <root element>`). Writes wait while held and play the injected
/// faults ([`remote::ProxyFaults`]).
async fn forward(
    axum::extract::State(p): axum::extract::State<Proxy>,
    req: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::header;
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    let report = (parts.method.as_str() == "REPORT")
        .then(|| dav::parse(std::str::from_utf8(&body).unwrap_or_default()).ok())
        .flatten();
    let label = match report {
        Some(el) => format!("REPORT {}", el.name),
        None => parts.method.to_string(),
    };
    p.log.lock().expect("log").push(label);
    let path = parts.uri.path_and_query().map_or("/", |q| q.as_str());
    let method = parts.method.as_str();
    if method == "PUT" || method == "DELETE" {
        // The sender lives in the target, which outlives its proxy.
        let mut held = p.held.subscribe();
        held.wait_for(|h| !h).await.expect("hold alive");
    }
    let (stale, rejected) = p.faults.lock().expect("faults").take(method);
    if let Some(s) = rejected {
        let status = axum::http::StatusCode::from_u16(s).expect("status");
        return status.into_response();
    }
    if let Some((property, value)) = stale {
        let url = format!("{}{path}", p.upstream);
        let auth = parts.headers.get(header::AUTHORIZATION);
        remote::edit_upstream(&p.http, &url, auth, &property, &value).await;
    }
    let mut headers = parts.headers.clone();
    headers.remove(header::HOST);
    headers.remove(header::CONTENT_LENGTH);
    let sent = p
        .http
        .request(parts.method, format!("{}{path}", p.upstream))
        .headers(headers)
        .body(body)
        .send()
        .await;
    let Ok(resp) = sent else {
        return axum::http::StatusCode::BAD_GATEWAY.into_response();
    };
    let status = resp.status();
    let mut headers = resp.headers().clone();
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::CONTENT_LENGTH);
    let bytes = resp.bytes().await.unwrap_or_default();
    let mut out = axum::response::Response::new(axum::body::Body::from(bytes));
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

impl RadicaleTarget {
    pub async fn start() -> Self {
        let r = Radicale::start().await;
        let log = Arc::new(Mutex::new(Vec::new()));
        let faults = Arc::new(Mutex::new(remote::ProxyFaults::default()));
        let held = Arc::new(tokio::sync::watch::Sender::new(false));
        let proxy = Proxy {
            faults: faults.clone(),
            held: held.clone(),
            upstream: r.url().trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("client"),
            log: log.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = axum::Router::new().fallback(forward).with_state(proxy);
        let serve = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            r,
            g: FakeGoogle::start(google::Config::default())
                .await
                .expect("fake Google"),
            proxy: format!("http://{addr}/"),
            log,
            faults,
            held,
            serve,
            password: radicale::PASSWORD.to_owned(),
            account: None,
            next: 0,
        }
    }

    pub fn body(&self) -> Value {
        let mut b = json!({
            "profile": "generic",
            "server_url": self.proxy,
            "username": radicale::USER,
            "password": self.password,
        });
        if let Some(a) = &self.account {
            b["account"] = json!(a);
        }
        b
    }
}

#[async_trait]
impl Target for RadicaleTarget {
    fn name(&self) -> &str {
        "radicale"
    }

    fn kinds(&self) -> &[Kind] {
        &[Kind::Event, Kind::Task, Kind::Contact, Kind::Group]
    }

    fn config(&self, listen: SocketAddr, data: &Path) -> Value {
        let mut c = harness::config(listen, data, &self.g);
        c["dav"] = json!({ "allow_private": true });
        c
    }

    async fn connect(&mut self, api: &Api, admin: &str) -> Result<String, Skip> {
        let id = connect_dav(api, admin, self.body()).await;
        self.account = Some(id.clone());
        Ok(id)
    }

    async fn put(
        &mut self,
        handle: Option<&str>,
        collection: Option<&str>,
        object: &Object,
        refs: &BTreeMap<String, String>,
    ) -> Result<String, Skip> {
        let (col, name) = match handle {
            Some(h) => {
                let (c, n) = split_path(h);
                (c.to_owned(), n.to_owned())
            }
            None => {
                self.next += 1;
                let col = collection.map_or_else(
                    || match object.kind() {
                        Kind::Event | Kind::Task => self.r.calendar(),
                        Kind::Contact | Kind::Group => self.r.addressbook(),
                    },
                    str::to_owned,
                );
                (col, format!("{}.{}", uid(self.next), ext(object)))
            }
        };
        let u = name.split('.').next().unwrap_or_default().to_owned();
        let body = render(&u, object, &member_uids(object, refs), false, &self.me());
        Ok(self.r.put(&col, &name, &body).await)
    }

    async fn delete(&mut self, handle: &str) -> Result<(), Skip> {
        self.r.delete(handle).await;
        Ok(())
    }

    async fn expire_cursor(&mut self, collection: Option<&str>) -> Result<(), Skip> {
        // Radicale keeps every token it issued under the collection's cache;
        // a token it no longer finds answers `403 valid-sync-token`.
        let root = self.r.dir().join("collections/collection-root");
        let cols: Vec<PathBuf> = match collection {
            Some(c) => vec![root.join(c.trim_matches('/'))],
            None => std::fs::read_dir(root.join(radicale::USER))
                .expect("collections")
                .map(|e| e.expect("entry").path())
                .filter(|p| p.is_dir())
                .collect(),
        };
        for c in cols {
            let tokens = c.join(".Radicale.cache/sync-token");
            if tokens.exists() {
                std::fs::remove_dir_all(&tokens).expect("remove tokens");
            }
        }
        Ok(())
    }

    async fn inject(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        if *fault == Fault::Unauthorized {
            self.password = "changed".into();
            self.r.set_password(&self.password);
            return Ok(());
        }
        self.inject_write(fault, times)
    }

    async fn reconnect(&mut self, api: &Api, admin: &str) -> Result<(), Skip> {
        connect_dav(api, admin, self.body()).await;
        Ok(())
    }

    async fn add_collection(&mut self, name: &str, kinds: &[Kind]) -> Result<String, Skip> {
        let comps: String = [(Kind::Event, "VEVENT"), (Kind::Task, "VTODO")]
            .iter()
            .filter(|(k, _)| kinds.contains(k))
            .map(|(_, c)| format!("<C:comp name=\"{c}\"/>"))
            .collect();
        let body = if comps.is_empty() {
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:mkcol xmlns:D=\"DAV:\" \
                 xmlns:CR=\"urn:ietf:params:xml:ns:carddav\"><D:set><D:prop><D:resourcetype>\
                 <D:collection/><CR:addressbook/></D:resourcetype><D:displayname>{name}\
                 </D:displayname></D:prop></D:set></D:mkcol>"
            )
        } else {
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:mkcol xmlns:D=\"DAV:\" \
                 xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:set><D:prop><D:resourcetype>\
                 <D:collection/><C:calendar/></D:resourcetype><D:displayname>{name}\
                 </D:displayname><C:supported-calendar-component-set>{comps}\
                 </C:supported-calendar-component-set></D:prop></D:set></D:mkcol>"
            )
        };
        Ok(self
            .r
            .mkcol(&format!("/{}/{name}/", radicale::USER), &body)
            .await)
    }

    async fn remove_collection(&mut self, handle: &str) -> Result<(), Skip> {
        self.r.delete(handle).await;
        Ok(())
    }

    fn requests(&self, label: &str) -> Result<usize, Skip> {
        Ok(self.count(label))
    }

    async fn remote(&mut self, handle: &str) -> Result<Option<String>, Skip> {
        Ok(Self::remote_body(handle))
    }

    async fn find(&mut self, kind: Kind, label: &str) -> Result<Vec<String>, Skip> {
        Ok(self.find_objects(kind, label))
    }

    async fn hold(&mut self) -> Result<(), Skip> {
        self.held.send_replace(true);
        Ok(())
    }

    async fn release(&mut self) -> Result<(), Skip> {
        self.held.send_replace(false);
        Ok(())
    }

    fn fidelity(&self, kind: Kind) -> Result<BTreeMap<String, Fidelity>, Skip> {
        super::fidelity::table(kind, musubi_ical::fidelity)
    }

    fn decode(&self, kind: Kind, body: &str) -> Result<Result<Value, String>, Skip> {
        super::fidelity::dav_decode(kind, body)
    }

    fn home(&self, kind: Kind) -> Result<String, Skip> {
        Ok(self.home_of(kind))
    }

    /// Radicale has no principal address; the user at a test domain stands
    /// for it.
    fn me(&self) -> String {
        format!("{}@example.test", radicale::USER)
    }
}
