//! Listings, reports and single objects.

use musubi_testkit::dav::{
    El, Host, Kind, NS_CALDAV, NS_CARDDAV, NS_DAV, Profile, SYNC_TOKEN_PREFIX,
};

use super::{
    ALICE, NS, error_condition, found, generic, hrefs, ics, multiget, pf, propfind, report, resp,
    send, start, status_of, sync_collection, token, vcard,
};

#[tokio::test]
async fn objects_list_with_etags_and_get_head_options_serve_them() {
    let (dav, cal) = generic().await;
    let body = ics("a", "VEVENT", "20261201T100000Z");
    let path = dav.put(&cal, "a.ics", &body);
    assert_eq!(path, format!("{cal}a.ics"));
    let etag = dav.etag(&path).expect("etag");
    assert!(etag.starts_with("\"e") && etag.ends_with('"'), "{etag}");

    let ms = pf(
        &dav,
        Host::Caldav,
        &cal,
        "1",
        "<D:getetag/><D:getcontenttype/><D:resourcetype/>",
    )
    .await;
    assert_eq!(hrefs(&ms), [cal.clone(), path.clone()]);
    let o = resp(&ms, &path);
    assert_eq!(found(o, NS_DAV, "getetag").expect("etag").text, etag);
    assert_eq!(
        found(o, NS_DAV, "getcontenttype").expect("ct").text,
        "text/calendar; charset=utf-8"
    );
    assert!(
        found(o, NS_DAV, "resourcetype")
            .expect("rt")
            .kids
            .is_empty()
    );

    // allprop (empty body).
    let r = send(
        "PROPFIND",
        &format!("{}{cal}", dav.url(Host::Caldav)),
        Some("0"),
        "",
        ALICE,
    )
    .await;
    assert_eq!(r.status, 207);
    let c = resp(&r.xml(), &cal).to_owned_names();
    assert_eq!(c, ["resourcetype", "displayname"]);

    let url = format!("{}{path}", dav.url(Host::Caldav));
    let r = send("GET", &url, None, "", ALICE).await;
    assert_eq!(
        (r.status, r.body.as_str(), r.header("etag")),
        (200, body.as_str(), Some(etag.as_str()))
    );
    assert_eq!(
        r.header("content-type"),
        Some("text/calendar; charset=utf-8")
    );
    let r = send("HEAD", &url, None, "", ALICE).await;
    assert_eq!(
        (r.status, r.body.as_str(), r.header("etag")),
        (200, "", Some(etag.as_str()))
    );

    let r = send("OPTIONS", &dav.server_url(), None, "", ALICE).await;
    assert_eq!(r.status, 200);
    assert!(r.header("dav").expect("dav").contains("calendar-access"));
    assert!(r.header("dav").expect("dav").contains("addressbook"));
    assert_eq!(
        r.header("allow"),
        Some("OPTIONS, GET, HEAD, PROPFIND, REPORT, PUT, DELETE")
    );

    assert_eq!(
        send(
            "GET",
            &format!("{}{cal}", dav.url(Host::Caldav)),
            None,
            "",
            ALICE
        )
        .await
        .status,
        405
    );
    assert_eq!(
        send("GET", &format!("{url}x"), None, "", ALICE)
            .await
            .status,
        404
    );
    for m in ["MKCOL", "PROPPATCH", "MOVE"] {
        assert_eq!(send(m, &url, None, "", ALICE).await.status, 405, "{m}");
    }
    let r = send("PROPFIND", &url, Some("0"), "<not-xml", ALICE).await;
    assert_eq!(r.status, 400);

    dav.delete(&path);
    assert_eq!(send("GET", &url, None, "", ALICE).await.status, 404);
}

trait Names {
    fn to_owned_names(&self) -> Vec<String>;
}

impl Names for El {
    /// Names of the `200` propstat's properties.
    fn to_owned_names(&self) -> Vec<String> {
        self.all(NS_DAV, "propstat")
            .flat_map(|p| {
                p.kid(NS_DAV, "prop")
                    .into_iter()
                    .flat_map(|p| p.kids.iter())
            })
            .map(|k| k.name.clone())
            .collect()
    }
}

#[tokio::test]
async fn sync_collection_reads_deltas_with_tombstones_and_pages_by_limit() {
    let (dav, cal) = generic().await;
    let a = dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T100000Z"));
    let b = dav.put(&cal, "b.ics", &ics("b", "VEVENT", "20261202T100000Z"));
    let c = dav.put(&cal, "c.ics", &ics("c", "VEVENT", "20261203T100000Z"));
    dav.delete(&c);

    let r = report(&dav, &cal, &sync_collection("", None)).await;
    assert_eq!(r.status, 207, "{}", r.body);
    let ms = r.xml();
    assert_eq!(
        hrefs(&ms),
        [a.clone(), b.clone()],
        "an initial read lists live members only"
    );
    assert_eq!(
        found(resp(&ms, &a), NS_DAV, "getetag").expect("etag").text,
        dav.etag(&a).expect("etag")
    );
    let t0 = token(&ms);
    assert_eq!(t0, dav.sync_token(&cal));

    let r = report(&dav, &cal, &sync_collection(&t0, None)).await;
    assert!(hrefs(&r.xml()).is_empty(), "no change, no members");
    assert_eq!(token(&r.xml()), t0);

    dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T110000Z"));
    dav.delete(&b);
    let d = dav.put(&cal, "d.ics", &ics("d", "VTODO", "20261204T100000Z"));
    let ms = report(&dav, &cal, &sync_collection(&t0, None)).await.xml();
    assert_eq!(hrefs(&ms), [a.clone(), b.clone(), d.clone()]);
    assert!(found(resp(&ms, &a), NS_DAV, "getetag").is_some());
    assert_eq!(status_of(resp(&ms, &b)), Some("HTTP/1.1 404 Not Found"));
    let t1 = token(&ms);
    assert_ne!(t1, t0);

    // DAV:limit pages: 507 for the collection and a token that continues.
    let e = dav.put(&cal, "e.ics", &ics("e", "VEVENT", "20261207T100000Z"));
    dav.put(&cal, "e.ics", &ics("e", "VEVENT", "20261207T110000Z"));
    let f = dav.put(&cal, "f.ics", &ics("f", "VEVENT", "20261208T100000Z"));
    let g = dav.put(&cal, "g.ics", &ics("g", "VEVENT", "20261209T100000Z"));
    let ms = report(&dav, &cal, &sync_collection(&t1, Some(2)))
        .await
        .xml();
    assert_eq!(
        hrefs(&ms),
        [e, f, cal.clone()],
        "two members, then the collection's 507"
    );
    assert_eq!(
        status_of(resp(&ms, &cal)),
        Some("HTTP/1.1 507 Insufficient Storage")
    );
    let ms = report(&dav, &cal, &sync_collection(&token(&ms), Some(2)))
        .await
        .xml();
    assert_eq!(hrefs(&ms), [g], "the rest, not truncated");
    assert_eq!(token(&ms), dav.sync_token(&cal));

    // Expired, foreign and garbage tokens: 403 valid-sync-token.
    dav.expire_sync_tokens(&cal);
    for bad in [
        t1.clone(),
        format!("{SYNC_TOKEN_PREFIX}/calendars/alice/inbox/1"),
        "garbage".into(),
    ] {
        let r = report(&dav, &cal, &sync_collection(&bad, None)).await;
        assert_eq!(r.status, 403, "{bad}");
        assert_eq!(error_condition(&r), "valid-sync-token");
    }
    let r = report(&dav, &cal, &sync_collection("", None)).await;
    assert_eq!(r.status, 207, "a full read still works");
}

/// A request the fake cannot answer as a server would fails the test, not
/// only the client's connection.
#[tokio::test]
#[should_panic(expected = "the fake is broken: REPORT ")]
async fn a_time_range_over_an_unknown_zone_breaks_the_fake() {
    let (dav, cal) = generic().await;
    let body = ics("a", "VEVENT", "20261201T100000Z").replace(
        "DTSTART:20261201T100000Z",
        "DTSTART;TZID=Custom/Zone:20261201T100000",
    );
    dav.put(&cal, "a.ics", &body);
    let query = format!(
        r#"<?xml version="1.0"?><C:calendar-query {NS}><D:prop><D:getetag/></D:prop><C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="20261101T000000Z"/></C:comp-filter></C:comp-filter></C:filter></C:calendar-query>"#
    );
    let _ = rustls::crypto::ring::default_provider().install_default();
    let answer = reqwest::Client::new()
        .request(
            "REPORT".parse().expect("method"),
            format!("{}{cal}", dav.url(Host::Caldav)),
        )
        .basic_auth("alice", Some(ALICE.expect("credentials").1))
        .body(query)
        .send()
        .await;
    if answer.is_ok() {
        return; // no panic: the test fails
    }
    dav.requests();
}

#[tokio::test]
async fn calendar_query_filters_by_component_and_time_range() {
    let (dav, cal) = generic().await;
    let inside = dav.put(&cal, "in.ics", &ics("in", "VEVENT", "20261201T100000Z"));
    dav.put(&cal, "out.ics", &ics("out", "VEVENT", "20270601T100000Z"));
    let task = dav.put(&cal, "t.ics", &ics("t", "VTODO", "20261201T100000Z"));
    let q = |comp: &str, range: &str| {
        format!(
            r#"<?xml version="1.0"?><C:calendar-query {NS}><D:prop><D:getetag/><C:calendar-data/></D:prop>
               <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="{comp}">{range}</C:comp-filter></C:comp-filter></C:filter></C:calendar-query>"#
        )
    };
    let range = r#"<C:time-range start="20261101T000000Z" end="20270101T000000Z"/>"#;
    let r = report(&dav, &cal, &q("VEVENT", range)).await;
    assert_eq!(r.status, 207, "{}", r.body);
    let ms = r.xml();
    assert_eq!(hrefs(&ms), std::slice::from_ref(&inside));
    assert_eq!(
        found(resp(&ms, &inside), NS_CALDAV, "calendar-data")
            .expect("data")
            .text,
        ics("in", "VEVENT", "20261201T100000Z")
    );
    assert_eq!(
        hrefs(&report(&dav, &cal, &q("VEVENT", "")).await.xml()).len(),
        2
    );
    assert_eq!(
        hrefs(&report(&dav, &cal, &q("VTODO", "")).await.xml()),
        [task]
    );
}

#[tokio::test]
async fn multigets_return_data_by_href_and_404_for_missing_ones() {
    let (dav, cal) = generic().await;
    let book = dav.add_collection(Kind::AddressBook, "contacts", "Contacts");
    let a = dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T100000Z"));
    let card = dav.put(&book, "x.vcf", &vcard("4.0", "X"));
    let absolute = format!("{}{a}", dav.url(Host::Caldav));
    let gone = format!("{cal}gone.ics");
    let r = report(
        &dav,
        &cal,
        &multiget(
            "C:calendar-multiget",
            &[&absolute, &gone],
            "C:calendar-data",
        ),
    )
    .await;
    assert_eq!(r.status, 207, "{}", r.body);
    let ms = r.xml();
    assert_eq!(
        hrefs(&ms),
        [a.clone(), gone.clone()],
        "absolute hrefs come back as paths"
    );
    let ra = resp(&ms, &a);
    assert!(
        found(ra, NS_CALDAV, "calendar-data")
            .expect("data")
            .text
            .contains("UID:a")
    );
    assert_eq!(
        found(ra, NS_DAV, "getetag").expect("etag").text,
        dav.etag(&a).expect("etag")
    );
    assert_eq!(status_of(resp(&ms, &gone)), Some("HTTP/1.1 404 Not Found"));

    let r = report(
        &dav,
        &book,
        &multiget("CR:addressbook-multiget", &[&card], "CR:address-data"),
    )
    .await;
    let rc = r.xml();
    assert_eq!(
        found(resp(&rc, &card), NS_CARDDAV, "address-data")
            .expect("data")
            .text,
        vcard("4.0", "X")
    );

    // A report the resource does not support: 403 supported-report.
    for (path, body) in [
        (
            book.as_str(),
            multiget("C:calendar-multiget", &[&card], "C:calendar-data"),
        ),
        ("/calendars/alice/", sync_collection("", None)),
        ("/calendars/alice/inbox/", sync_collection("", None)),
    ] {
        let r = report(&dav, path, &body).await;
        assert_eq!(r.status, 403, "{path}");
        assert_eq!(error_condition(&r), "supported-report", "{path}");
    }
    assert_eq!(
        report(&dav, "/calendars/alice/nope/", &sync_collection("", None))
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn icloud_profile_sync_collection_and_multiget_follow_t11() {
    let dav = start(Profile::Icloud, false).await;
    let book = dav.add_collection(Kind::AddressBook, "card", "Contacts");
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    dav.put(&book, "a.vcf", &vcard("3.0", "A"));
    let a = format!("{book}a.vcf");

    // An initial read lists the collection itself: CardDAV without the slash.
    let ms = report(&dav, &book, &sync_collection("", None)).await.xml();
    assert_eq!(hrefs(&ms), [book.trim_end_matches('/'), a.as_str()]);
    assert!(found(resp(&ms, book.trim_end_matches('/')), NS_DAV, "getetag").is_some());
    let ms = report(&dav, &cal, &sync_collection("", None)).await.xml();
    assert_eq!(hrefs(&ms), std::slice::from_ref(&cal));
    // A delta does not.
    let ms = report(&dav, &cal, &sync_collection(&dav.sync_token(&cal), None))
        .await
        .xml();
    assert!(hrefs(&ms).is_empty());

    // A bad token: 412 on CardDAV, 403 on CalDAV.
    for (col, code) in [(&book, 412), (&cal, 403)] {
        let r = report(&dav, col, &sync_collection("garbage", None)).await;
        assert_eq!(r.status, code, "{col}");
        assert_eq!(error_condition(&r), "valid-sync-token");
    }

    // A multiget naming the address book fails whole.
    let mg = |hrefs: &[&str]| multiget("CR:addressbook-multiget", hrefs, "CR:address-data");
    assert_eq!(report(&dav, &book, &mg(&[&a])).await.status, 207);
    for col in [book.as_str(), book.trim_end_matches('/')] {
        assert_eq!(
            report(&dav, &book, &mg(&[col, &a])).await.status,
            400,
            "{col}"
        );
    }
}

#[tokio::test]
#[should_panic(expected = "iCloud serves vCard 3.0 only")]
async fn icloud_profile_refuses_vcard_4_fixtures() {
    let dav = start(Profile::Icloud, false).await;
    let book = dav.add_collection(Kind::AddressBook, "card", "Contacts");
    dav.put(&book, "a.vcf", &vcard("4.0", "A"));
}

#[tokio::test]
async fn requests_are_logged_and_counted_per_method_and_report() {
    let (dav, cal) = generic().await;
    pf(&dav, Host::Caldav, &cal, "1", "<D:getetag/>").await;
    report(&dav, &cal, &sync_collection("", None)).await;
    report(&dav, &cal, &sync_collection("", None)).await;
    report(
        &dav,
        &cal,
        &multiget("C:calendar-multiget", &[], "C:calendar-data"),
    )
    .await;
    send(
        "GET",
        &format!("{}/x", dav.url(Host::Carddav)),
        None,
        "",
        None,
    )
    .await;
    assert_eq!(dav.count("PROPFIND"), 1);
    assert_eq!(dav.count("REPORT"), 3);
    assert_eq!(dav.count("REPORT sync-collection"), 2);
    assert_eq!(dav.count("REPORT calendar-multiget"), 1);
    let log = dav.requests();
    assert_eq!(log[0].depth.as_deref(), Some("1"));
    assert_eq!(log[1].label(), "REPORT sync-collection");
    assert_eq!(
        (log[4].host, log[4].auth, log[4].path.as_str()),
        (Host::Carddav, false, "/x")
    );
    dav.clear_requests();
    assert!(dav.requests().is_empty());
}

#[tokio::test]
async fn hrefs_are_percent_encoded_out_and_decoded_in() {
    let (dav, cal) = generic().await;
    let raw = dav.put(&cal, "a@b c.ics", &ics("odd", "VEVENT", "20261201T100000Z"));
    // Radicale 3.9.0 answers this href for an object named `a@b c.ics`.
    let enc = format!("{cal}a%40b%20c.ics");
    assert_eq!(raw, format!("{cal}a@b c.ics"));

    let ms = pf(&dav, Host::Caldav, &cal, "1", "<D:getetag/>").await;
    assert_eq!(hrefs(&ms), [cal.clone(), enc.clone()]);
    let ms = report(&dav, &cal, &sync_collection("", None)).await.xml();
    assert_eq!(hrefs(&ms), std::slice::from_ref(&enc));
    for asked in [enc.as_str(), raw.as_str()] {
        let ms = report(
            &dav,
            &cal,
            &multiget("C:calendar-multiget", &[asked], "C:calendar-data"),
        )
        .await
        .xml();
        let r = resp(&ms, &enc);
        assert!(
            found(r, NS_CALDAV, "calendar-data")
                .expect("data")
                .text
                .contains("UID:odd"),
            "{asked}"
        );
    }
    let r = send(
        "GET",
        &format!("{}{enc}", dav.url(Host::Caldav)),
        None,
        "",
        ALICE,
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("UID:odd"));
    let r = send(
        "PROPFIND",
        &format!("{}{enc}", dav.url(Host::Caldav)),
        Some("0"),
        &propfind("<D:getetag/>"),
        ALICE,
    )
    .await;
    assert_eq!(hrefs(&r.xml()), std::slice::from_ref(&enc));

    dav.delete(&raw);
    let ms = report(&dav, &cal, &sync_collection(&token(&ms), None))
        .await
        .xml();
    assert_eq!(
        status_of(resp(&ms, &enc)),
        Some("HTTP/1.1 404 Not Found"),
        "the tombstone too"
    );
}

#[tokio::test]
async fn sync_collection_needs_depth_0_and_sync_level() {
    let (dav, cal) = generic().await;
    let url = format!("{}{cal}", dav.url(Host::Caldav));
    let body = sync_collection("", None);
    for depth in ["1", "infinity"] {
        assert_eq!(
            send("REPORT", &url, Some(depth), &body, ALICE).await.status,
            400,
            "{depth}"
        );
    }
    assert_eq!(
        send("REPORT", &url, None, &body, ALICE).await.status,
        207,
        "REPORT defaults to Depth 0"
    );
    let no_level = body.replace("<D:sync-level>1</D:sync-level>", "");
    assert_eq!(
        send("REPORT", &url, Some("0"), &no_level, ALICE)
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn multiget_without_prop_still_answers_a_propstat() {
    let (dav, cal) = generic().await;
    let a = dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T100000Z"));
    let body = format!(
        r#"<?xml version="1.0"?><C:calendar-multiget {NS}><D:href>{a}</D:href></C:calendar-multiget>"#
    );
    let ms = report(&dav, &cal, &body).await.xml();
    let ps = resp(&ms, &a).kid(NS_DAV, "propstat").expect("propstat");
    assert_eq!(
        ps.kid(NS_DAV, "status").expect("status").text,
        "HTTP/1.1 200 OK"
    );
}
