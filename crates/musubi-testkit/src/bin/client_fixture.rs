//! A `musubi-syncd` with a fake Google and a fake DAV server (one calendar,
//! `home`) for the tests of clients in other languages (`clients/`).
//!
//! `client_fixture --syncd PATH` starts them, creates a tenant with an admin
//! and a read key, prints one JSON line to stdout and keeps everything up
//! until stdin closes:
//!
//! `{"url", "admin", "read", "dav": {"server_url", "username", "password", "calendar"}}`
//!
//! `dav.calendar` is the calendar's URL; the fake answers `PUT` and `GET` of
//! its objects with `Authorization: Basic` of `username` and `password`, as a
//! change made by someone else.

use std::io::{Read, Write};
use std::path::PathBuf;

use musubi_testkit::dav::{Config as DavConfig, FakeDav, Kind};
use musubi_testkit::google::{self, FakeGoogle};
use musubi_testkit::harness::{Api, Daemon, config, free_addr};
use serde_json::json;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let syncd = match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--syncd"), Some(path), None) => PathBuf::from(path),
        _ => {
            eprintln!("usage: client_fixture --syncd PATH");
            std::process::exit(2);
        }
    };
    let dav = FakeDav::start(DavConfig::default())
        .await
        .expect("fake dav");
    let calendar = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    let fake = FakeGoogle::start(google::Config::default())
        .await
        .expect("fake google");
    let dir = tempfile::tempdir().expect("tempdir");
    let addr = free_addr();
    let mut c = config(addr, &dir.path().join("data"), &fake);
    c["dav"] = json!({ "allow_private": true });
    // The test re-reads a collection right after its first full read.
    c["sync"]["reread_every"] = json!(0.001);
    let path = dir.path().join("config.json");
    std::fs::write(&path, c.to_string()).expect("config");
    let mut node = Daemon::serve(&syncd, &path, &[]);

    let api = Api::new(addr);
    let tenant = api.tenant().await;
    let admin = api.key(&tenant, "admin").await;
    let read = api.key(&tenant, "read").await;
    let server_url = dav.server_url();
    let line = json!({
        "url": format!("http://{addr}"),
        "admin": admin,
        "read": read,
        "dav": {
            "server_url": server_url,
            "username": "alice",
            "password": "secret",
            "calendar": format!("{}{}", server_url.trim_end_matches('/'), calendar),
        },
    });
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").expect("stdout");
    out.flush().expect("stdout");
    drop(out);

    // Until stdin closes: its end, an error or the parent's exit.
    let _ = tokio::task::spawn_blocking(|| std::io::stdin().read_to_end(&mut Vec::new())).await;
    node.kill();
    eprint!("{}", node.into_log());
}
