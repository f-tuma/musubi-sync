//! Response shapes of the fake DAV's write faults (plan 8, K10): a validator
//! made stale by a concurrent version, a body changed right after `PUT`, and
//! the gate that holds writes.

use musubi_testkit::dav::{Config, FakeDav, Fault, Kind, Profile, Req};

struct Resp {
    status: u16,
    etag: Option<String>,
}

async fn start() -> (FakeDav, String) {
    let dav = FakeDav::start(Config {
        profile: Profile::Generic,
        ..Config::default()
    })
    .await
    .expect("start");
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "work", "Work");
    (dav, cal)
}

fn ics(uid: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//test//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
         DTSTAMP:20261101T000000Z\r\nDTSTART:20261113T100000Z\r\nSUMMARY:{uid}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

async fn write(method: &str, url: &str, if_match: Option<&str>, body: &str) -> Resp {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut r = reqwest::Client::new()
        .request(
            reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
            url,
        )
        .basic_auth("alice", Some("secret"))
        .body(body.to_owned());
    if let Some(m) = if_match {
        r = r.header("if-match", m);
    }
    let resp = r.send().await.expect("answer");
    Resp {
        status: resp.status().as_u16(),
        etag: resp
            .headers()
            .get("etag")
            .map(|v| v.to_str().expect("ascii").to_owned()),
    }
}

#[tokio::test]
async fn a_stale_validator_answers_412_after_a_concurrent_version() {
    let (dav, cal) = start().await;
    let path = dav.put(&cal, "a.ics", &ics("a"));
    let url = format!("{}{path}", dav.server_url().trim_end_matches('/'));
    let etag = dav.etag(&path).expect("etag");
    let fault = Fault::StaleValidator {
        property: "SUMMARY".into(),
        value: "Theirs".into(),
    };
    dav.fail(Req::Any, fault, 1);
    // A create names no existing object: it passes and leaves the fault.
    let new = format!("{}{cal}n.ics", dav.server_url().trim_end_matches('/'));
    assert_eq!(write("PUT", &new, None, &ics("n")).await.status, 201);
    let r = write("PUT", &url, Some(&etag), &ics("a")).await;
    assert_eq!(r.status, 412);
    assert!(dav.body(&path).expect("live").contains("SUMMARY:Theirs"));
    let now = dav.etag(&path).expect("etag");
    assert_ne!(now, etag, "a new version");
    // Worn off: the current validator passes, a DELETE included.
    assert_eq!(write("DELETE", &url, Some(&now), "").await.status, 204);
}

#[tokio::test]
async fn a_rewrite_changes_the_stored_body_after_the_put_answer() {
    let (dav, cal) = start().await;
    let url = format!("{}{cal}b.ics", dav.server_url().trim_end_matches('/'));
    let fault = Fault::Rewrite {
        property: "DESCRIPTION".into(),
        value: "Rewritten".into(),
    };
    dav.fail(Req::Any, fault, 1);
    let r = write("PUT", &url, None, &ics("b")).await;
    assert_eq!(r.status, 201);
    let path = format!("{cal}b.ics");
    assert!(
        dav.body(&path)
            .expect("live")
            .contains("DESCRIPTION:Rewritten")
    );
    assert_ne!(
        r.etag,
        dav.etag(&path),
        "the answer's ETag is of the body as sent"
    );
    assert_eq!(dav.objects(&cal), vec![path]);
}

#[tokio::test]
async fn held_writes_wait_until_released() {
    let (dav, cal) = start().await;
    let url = format!("{}{cal}c.ics", dav.server_url().trim_end_matches('/'));
    dav.hold();
    let put = tokio::spawn(async move { write("PUT", &url, None, &ics("c")).await.status });
    dav.reached(1).await;
    assert!(dav.objects(&cal).is_empty(), "held before it is handled");
    dav.release();
    assert_eq!(put.await.expect("join"), 201);
    assert_eq!(dav.objects(&cal).len(), 1);
}
