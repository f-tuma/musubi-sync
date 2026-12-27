//! `PUT` and `DELETE`.

use musubi_testkit::dav::{Fault, Host, Kind, Profile, Req};

use super::{ALICE, Resp, generic, ics, send, start, vcard};

/// A `PUT` or `DELETE` as alice with these headers; `Err` when the
/// connection ends without an answer.
async fn write(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<Resp, reqwest::Error> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut r = reqwest::Client::new()
        .request(
            reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
            url,
        )
        .basic_auth("alice", Some("secret"))
        .body(body.to_owned());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let resp = r.send().await?;
    Ok(Resp {
        status: resp.status().as_u16(),
        headers: resp.headers().clone(),
        body: resp.text().await?,
    })
}

#[tokio::test]
async fn generic_put_and_delete_follow_rfc_7232_preconditions() {
    let (dav, cal) = generic().await;
    let base = dav.server_url();
    let url = format!("{}{cal}a.ics", base.trim_end_matches('/'));
    let body = ics("a", "VEVENT", "20261113T100000Z");
    let none_star = [("if-none-match", "*")];

    // Create with If-None-Match: *; a second one fails.
    let r = write("PUT", &url, &none_star, &body).await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (201, ""));
    let e1 = r.header("etag").unwrap().to_owned();
    assert_eq!(
        dav.etag(&format!("{cal}a.ics")).as_deref(),
        Some(e1.as_str())
    );
    assert_eq!(
        write("PUT", &url, &none_star, &body).await.unwrap().status,
        412
    );
    let log = dav.requests();
    assert_eq!(log.last().unwrap().if_none_match.as_deref(), Some("*"));

    // Update with If-Match: the current ETag passes, a stale one or * on a
    // missing object fails.
    let r = write("PUT", &url, &[("if-match", &e1)], &body)
        .await
        .unwrap();
    assert_eq!(r.status, 204);
    let e2 = r.header("etag").unwrap().to_owned();
    assert_ne!(e1, e2);
    assert_eq!(
        write("PUT", &url, &[("if-match", &e1)], &body)
            .await
            .unwrap()
            .status,
        412
    );
    assert_eq!(
        dav.requests().last().unwrap().if_match.as_deref(),
        Some(e1.as_str())
    );
    let other = format!("{}{cal}b.ics", base.trim_end_matches('/'));
    assert_eq!(
        write("PUT", &other, &[("if-match", "*")], &body)
            .await
            .unwrap()
            .status,
        412
    );

    // Bodies: what was sent, byte for byte; not a calendar → 415; no
    // collection → 409; inbox → 403.
    let get = send("GET", &url, None, "", ALICE).await;
    assert_eq!(get.body, body);
    assert_eq!(
        write("PUT", &other, &[], "hello").await.unwrap().status,
        415
    );
    let nowhere = format!("{base}calendars/alice/nope/x.ics");
    assert_eq!(
        write("PUT", &nowhere, &[], &body).await.unwrap().status,
        409
    );
    let inbox = format!("{base}calendars/alice/inbox/x.ics");
    assert_eq!(write("PUT", &inbox, &[], &body).await.unwrap().status, 403);

    // Delete: a stale ETag fails, the current one deletes, a missing object is 404.
    assert_eq!(
        write("DELETE", &url, &[("if-match", &e1)], "")
            .await
            .unwrap()
            .status,
        412
    );
    assert_eq!(
        write("DELETE", &url, &[("if-match", &e2)], "")
            .await
            .unwrap()
            .status,
        204
    );
    assert_eq!(dav.etag(&format!("{cal}a.ics")), None);
    assert_eq!(write("DELETE", &url, &[], "").await.unwrap().status, 404);
}

#[tokio::test]
async fn icloud_writes_follow_t14() {
    let dav = start(Profile::Icloud, false).await;
    let book = dav.add_collection(Kind::AddressBook, "card", "Contacts");
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    let at = |p: &str| format!("{}{p}", dav.url(Host::CaldavPartition));

    // CalDAV: stars mean nothing, an ETag is enforced on PUT and DELETE.
    let ev = at(&format!("{cal}a.ics"));
    let body = ics("a", "VEVENT", "20261113T100000Z");
    let r = write("PUT", &ev, &[("if-match", "*")], &body)
        .await
        .unwrap();
    assert_eq!(
        (r.status, r.body.as_str()),
        (201, ""),
        "If-Match: * creates"
    );
    let e1 = r.header("etag").unwrap().to_owned();
    let r = write("PUT", &ev, &[("if-none-match", "*")], &body)
        .await
        .unwrap();
    assert_eq!(r.status, 204, "If-None-Match: * overwrites");
    assert_eq!(
        write("PUT", &ev, &[("if-match", &e1)], &body)
            .await
            .unwrap()
            .status,
        412
    );
    assert_eq!(
        write("DELETE", &ev, &[("if-match", &e1)], "")
            .await
            .unwrap()
            .status,
        412
    );
    let e2 = dav.etag(&format!("{cal}a.ics")).unwrap();
    assert_eq!(
        write("DELETE", &ev, &[("if-match", &e2)], "")
            .await
            .unwrap()
            .status,
        204
    );
    assert_eq!(write("DELETE", &ev, &[], "").await.unwrap().status, 404);

    // CardDAV: If-None-Match: * on an existing card 403, If-Match: * 412 or
    // 404, a stale ETag 412 "Persist Error"; DELETE ignores If-Match.
    let c = format!("{}{book}c.vcf", dav.url(Host::CarddavPartition));
    let card = vcard("3.0", "C");
    let r = write("PUT", &c, &[], &card).await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (201, "Created"));
    let e1 = r.header("etag").unwrap().to_owned();
    let r = write("PUT", &c, &[("if-none-match", "*")], &card)
        .await
        .unwrap();
    assert_eq!(r.status, 403);
    assert_eq!(
        write("PUT", &c, &[("if-match", "*")], &card)
            .await
            .unwrap()
            .status,
        412
    );
    let missing = format!("{}{book}m.vcf", dav.url(Host::CarddavPartition));
    assert_eq!(
        write("PUT", &missing, &[("if-match", "*")], &card)
            .await
            .unwrap()
            .status,
        404
    );
    let r = write("PUT", &c, &[("if-match", &e1)], &card).await.unwrap();
    assert_eq!(r.status, 204);
    let r = write("PUT", &c, &[("if-match", &e1)], &card).await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (412, "Persist Error"));
    assert_eq!(
        write("DELETE", &c, &[("if-match", &e1)], "")
            .await
            .unwrap()
            .status,
        204
    );
    assert_eq!(
        dav.etag(&format!("{book}c.vcf")),
        None,
        "stale DELETE deleted"
    );
    assert_eq!(write("DELETE", &c, &[], "").await.unwrap().status, 204);
    assert_eq!(
        write("DELETE", &missing, &[("if-match", &e1)], "")
            .await
            .unwrap()
            .status,
        204
    );
}

#[tokio::test]
async fn icloud_put_moves_foreign_timezones_to_the_end_and_keeps_its_own() {
    let dav = start(Profile::Icloud, false).await;
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    let url = format!("{}{cal}z.ics", dav.url(Host::CaldavPartition));
    let sent = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VTIMEZONE\r\n\
                TZID:Europe/Prague\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\n\
                TZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n\
                BEGIN:VEVENT\r\nUID:z\r\nDTSTAMP:20261101T000000Z\r\n\
                DTSTART;TZID=Europe/Prague:20261207T090000\r\nSUMMARY:z\r\nEND:VEVENT\r\n\
                END:VCALENDAR\r\n";
    let r = write("PUT", &url, &[], sent).await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (201, ""));
    let stored = send("GET", &url, None, "", ALICE).await;
    assert_eq!(
        stored.header("etag"),
        r.header("etag"),
        "the PUT ETag is the rewritten body's"
    );
    let b = &stored.body;
    assert_ne!(b, sent);
    assert!(b.find("END:VEVENT").unwrap() < b.find("BEGIN:VTIMEZONE").unwrap());
    assert!(b.contains("TZID:Europe/Prague\r\nX-LIC-LOCATION:Europe/Prague\r\n"));
    assert!(b.contains("DTSTART:18500101T000000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0200\r\n"));
    assert!(b.ends_with("END:VCALENDAR\r\n"));
    assert!(b.contains("BEGIN:VEVENT\r\nUID:z\r\nDTSTAMP:20261101T000000Z\r\n"));

    // Its own zone again: stored byte for byte.
    let r = write("PUT", &url, &[], b).await.unwrap();
    assert_eq!(r.status, 204);
    assert_eq!(&send("GET", &url, None, "", ALICE).await.body, b);
}

#[tokio::test]
async fn timeout_after_commit_writes_then_drops_the_connection() {
    let (dav, cal) = generic().await;
    let url = format!("{}{cal}t.ics", dav.server_url().trim_end_matches('/'));
    dav.fail(Req::Any, Fault::TimeoutAfterCommit, 2);
    // Reads are not affected.
    assert_eq!(send("GET", &url, None, "", ALICE).await.status, 404);
    let body = ics("t", "VEVENT", "20261113T100000Z");
    let e = write("PUT", &url, &[], &body).await.unwrap_err();
    assert!(!e.is_connect(), "{e}");
    assert!(
        dav.etag(&format!("{cal}t.ics")).is_some(),
        "the PUT was committed"
    );
    write("DELETE", &url, &[], "").await.unwrap_err();
    assert_eq!(
        dav.etag(&format!("{cal}t.ics")),
        None,
        "the DELETE was committed"
    );
    // Worn off.
    assert_eq!(write("DELETE", &url, &[], "").await.unwrap().status, 404);
}
