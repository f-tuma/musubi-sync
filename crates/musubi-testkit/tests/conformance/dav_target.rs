//! The fake DAV server as a conformance target.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use musubi_model::capability::Fidelity;
use musubi_testkit::conformance::{Fault, Kind, Object, Skip, Target};
use musubi_testkit::dav::{self, FakeDav, Host, Req};
use musubi_testkit::google::{self, FakeGoogle};
use musubi_testkit::harness::{self, Api};
use serde_json::{Value, json};

use super::render::{ext, member_uids, render, split_path, uid};

/// `POST /v1/accounts/dav`; the account id.
pub async fn connect_dav(api: &Api, admin: &str, body: Value) -> String {
    let (s, v) = api
        .call("POST", "/v1/accounts/dav", Some(admin), Some(body))
        .await
        .expect("connect");
    assert!((200..300).contains(&s), "POST /v1/accounts/dav: {s} {v}");
    v["id"].as_str().expect("id").to_owned()
}

/// The fake DAV server, profile `generic` (one host, a calendar, a task
/// calendar, an address book) or `icloud` (T11's hosts and shapes; vCard 3
/// only). Handles are object and collection paths.
pub struct DavTarget {
    pub d: FakeDav,
    /// Only for the node configuration, which needs a `google` section.
    pub g: FakeGoogle,
    pub icloud: bool,
    /// Default collection per kind.
    pub defaults: BTreeMap<Kind, String>,
    pub collections: Vec<String>,
    pub password: String,
    pub account: Option<String>,
    pub next: u64,
}

impl DavTarget {
    pub async fn start(profile: dav::Profile) -> Self {
        let d = FakeDav::start(dav::Config {
            profile,
            ..Default::default()
        })
        .await
        .expect("fake DAV");
        let icloud = profile == dav::Profile::Icloud;
        let cal = d.add_collection(dav::Kind::Calendar(&["VEVENT"]), "calendar", "Calendar");
        let book = d.add_collection(dav::Kind::AddressBook, "contacts", "Contacts");
        let tasks = d.add_collection(dav::Kind::Calendar(&["VTODO"]), "tasks", "Tasks");
        let defaults = BTreeMap::from([
            (Kind::Event, cal.clone()),
            (Kind::Task, tasks.clone()),
            (Kind::Contact, book.clone()),
            (Kind::Group, book.clone()),
        ]);
        let collections = vec![cal, book, tasks];
        Self {
            d,
            g: FakeGoogle::start(google::Config::default())
                .await
                .expect("fake Google"),
            icloud,
            defaults,
            collections,
            password: dav::Config::default().password,
            account: None,
            next: 0,
        }
    }

    pub fn body(&self) -> Value {
        let mut b = json!({ "username": "alice", "password": self.password });
        if self.icloud {
            b["profile"] = json!("icloud");
        } else {
            b["profile"] = json!("generic");
            b["server_url"] = json!(self.d.server_url());
        }
        if let Some(a) = &self.account {
            b["account"] = json!(a);
        }
        b
    }
}

#[async_trait]
impl Target for DavTarget {
    fn name(&self) -> &str {
        if self.icloud {
            "dav-icloud"
        } else {
            "dav-generic"
        }
    }

    fn kinds(&self) -> &[Kind] {
        &[Kind::Event, Kind::Task, Kind::Contact, Kind::Group]
    }

    fn config(&self, listen: SocketAddr, data: &Path) -> Value {
        let mut c = harness::config(listen, data, &self.g);
        c["dav"] = json!({ "allow_private": true });
        if self.icloud {
            c["dav"]["icloud_test_entries"] = json!({
                "caldav": format!("{}/", self.d.url(Host::Caldav)),
                "carddav": format!("{}/", self.d.url(Host::Carddav)),
                "allow_origins": [self.d.url(Host::CaldavPartition), self.d.url(Host::CarddavPartition)],
            });
        }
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
                let col =
                    collection.map_or_else(|| self.defaults[&object.kind()].clone(), str::to_owned);
                (col, format!("{}.{}", uid(self.next), ext(object)))
            }
        };
        let u = name.split('.').next().unwrap_or_default().to_owned();
        let body = render(
            &u,
            object,
            &member_uids(object, refs),
            self.icloud,
            &self.me(),
        );
        Ok(self.d.put(&col, &name, &body))
    }

    async fn delete(&mut self, handle: &str) -> Result<(), Skip> {
        self.d.delete(handle);
        Ok(())
    }

    async fn expire_cursor(&mut self, collection: Option<&str>) -> Result<(), Skip> {
        for c in collection.map_or_else(|| self.collections.clone(), |c| vec![c.to_owned()]) {
            self.d.expire_sync_tokens(&c);
        }
        Ok(())
    }

    async fn inject(&mut self, fault: &Fault, times: u32) -> Result<(), Skip> {
        match fault {
            Fault::RateLimited {
                status,
                retry_after,
            } => self.d.fail(
                Req::Any,
                dav::Fault::Status {
                    status: *status,
                    retry_after: *retry_after,
                },
                times,
            ),
            Fault::Unauthorized => {
                self.password = "changed".into();
                self.d.set_password(&self.password);
            }
            Fault::Slow { ms } => self.d.set_latency(Duration::from_millis(*ms)),
            Fault::UnauthorizedKind { .. } => {
                return Err(Skip::because("DAV has no per-kind authorization"));
            }
            other => return self.inject_write(other, times),
        }
        Ok(())
    }

    async fn reconnect(&mut self, api: &Api, admin: &str) -> Result<(), Skip> {
        connect_dav(api, admin, self.body()).await;
        Ok(())
    }

    async fn add_collection(&mut self, name: &str, kinds: &[Kind]) -> Result<String, Skip> {
        let kind = match (kinds.contains(&Kind::Event), kinds.contains(&Kind::Task)) {
            (true, true) => dav::Kind::Calendar(&["VEVENT", "VTODO"]),
            (true, false) => dav::Kind::Calendar(&["VEVENT"]),
            (false, true) => dav::Kind::Calendar(&["VTODO"]),
            (false, false) => dav::Kind::AddressBook,
        };
        let path = self.d.add_collection(kind, name, name);
        self.collections.push(path.clone());
        Ok(path)
    }

    async fn remove_collection(&mut self, handle: &str) -> Result<(), Skip> {
        self.d.remove_collection(handle);
        self.collections.retain(|c| c != handle);
        Ok(())
    }

    fn requests(&self, label: &str) -> Result<usize, Skip> {
        Ok(self.count(label))
    }

    async fn remote(&mut self, handle: &str) -> Result<Option<String>, Skip> {
        Ok(self.d.body(handle))
    }

    async fn find(&mut self, kind: Kind, label: &str) -> Result<Vec<String>, Skip> {
        Ok(self.find_objects(kind, label))
    }

    async fn hold(&mut self) -> Result<(), Skip> {
        self.d.hold();
        Ok(())
    }

    async fn release(&mut self) -> Result<(), Skip> {
        self.d.release();
        Ok(())
    }

    fn fidelity(&self, kind: Kind) -> Result<BTreeMap<String, Fidelity>, Skip> {
        super::fidelity::table(kind, musubi_ical::fidelity)
    }

    fn decode(&self, kind: Kind, body: &str) -> Result<Result<Value, String>, Skip> {
        super::fidelity::dav_decode(kind, body)
    }

    fn home(&self, kind: Kind) -> Result<String, Skip> {
        Ok(self.defaults[&kind].clone())
    }

    /// The fake has no principal address; the account's user at a test
    /// domain stands for it.
    fn me(&self) -> String {
        "alice@example.test".into()
    }
}
