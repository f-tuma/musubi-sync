//! Scripted faults and quirks.

use std::time::{Duration, Instant};

use musubi_testkit::dav::{Fault, Host, Kind, NS_CS, NS_DAV, Quirk, Req};

use super::{
    ALICE, error_condition, found, generic, hrefs, ics, missing, multiget, pf, propfind, report,
    resp, send, status_of, sync_collection, token,
};

#[tokio::test]
async fn status_faults_carry_retry_after_and_www_authenticate_then_wear_off() {
    let (dav, cal) = generic().await;
    let url = format!("{}{cal}", dav.url(Host::Caldav));
    let body = propfind("<D:getetag/>");
    dav.fail(
        Req::Any,
        Fault::Status {
            status: 429,
            retry_after: Some(3),
        },
        1,
    );
    let r = send("PROPFIND", &url, Some("0"), &body, ALICE).await;
    assert_eq!(
        (r.status, r.header("retry-after"), r.body.as_str()),
        (429, Some("3"), "")
    );
    assert_eq!(
        send("PROPFIND", &url, Some("0"), &body, ALICE).await.status,
        207,
        "times = 1"
    );

    dav.fail(
        Req::Method("REPORT"),
        Fault::Status {
            status: 503,
            retry_after: Some(120),
        },
        2,
    );
    assert_eq!(
        send("PROPFIND", &url, Some("0"), &body, ALICE).await.status,
        207,
        "PROPFIND is not REPORT"
    );
    for _ in 0..2 {
        let r = report(&dav, &cal, &sync_collection("", None)).await;
        assert_eq!((r.status, r.header("retry-after")), (503, Some("120")));
    }
    assert_eq!(
        report(&dav, &cal, &sync_collection("", None)).await.status,
        207
    );

    dav.fail(
        Req::Report("sync-collection"),
        Fault::Status {
            status: 401,
            retry_after: None,
        },
        1,
    );
    let r = report(
        &dav,
        &cal,
        &multiget("C:calendar-multiget", &[], "C:calendar-data"),
    )
    .await;
    assert_eq!(r.status, 207, "another report");
    let r = report(&dav, &cal, &sync_collection("", None)).await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (401, Some("Basic realm=\"musubi-fake-dav\""))
    );
    assert_eq!(r.header("retry-after"), None);

    for code in [403, 404, 405, 500, 501] {
        dav.fail(
            Req::Any,
            Fault::Status {
                status: code,
                retry_after: None,
            },
            1,
        );
        assert_eq!(
            report(&dav, &cal, &sync_collection("", None)).await.status,
            code
        );
    }

    // A 404 on one collection only.
    let other = dav.add_collection(Kind::Calendar(&["VEVENT"]), "other", "Other");
    dav.fail(
        Req::Path(cal.trim_end_matches('/').to_owned()),
        Fault::Status {
            status: 404,
            retry_after: None,
        },
        5,
    );
    assert_eq!(
        report(&dav, &other, &sync_collection("", None))
            .await
            .status,
        207
    );
    assert_eq!(
        report(&dav, &cal, &sync_collection("", None)).await.status,
        404
    );
}

#[tokio::test]
async fn invalid_sync_token_fault_answers_valid_sync_token_whatever_the_token() {
    let (dav, cal) = generic().await;
    let t = dav.sync_token(&cal);
    for status in [403, 409] {
        dav.fail(Req::Any, Fault::InvalidSyncToken { status }, 1);
        // Only sync-collection answers it; other requests neither fail nor consume it.
        pf(&dav, Host::Caldav, &cal, "0", "<D:getetag/>").await;
        let r = report(
            &dav,
            &cal,
            &multiget("C:calendar-multiget", &[], "C:calendar-data"),
        )
        .await;
        assert_eq!(r.status, 207);
        let r = report(&dav, &cal, &sync_collection(&t, None)).await;
        assert_eq!(r.status, status);
        assert_eq!(error_condition(&r), "valid-sync-token");
    }
    assert_eq!(
        report(&dav, &cal, &sync_collection(&t, None)).await.status,
        207
    );
}

#[tokio::test]
async fn truncate_fault_ends_sync_collection_with_507_and_a_continuing_token() {
    let (dav, cal) = generic().await;
    let names: Vec<String> = (0..5)
        .map(|i| {
            dav.put(
                &cal,
                &format!("{i}.ics"),
                &ics(&i.to_string(), "VEVENT", "20261201T100000Z"),
            )
        })
        .collect();
    dav.fail(Req::Any, Fault::Truncate(2), 2);
    // Does not apply to other requests (and is not consumed by them).
    pf(&dav, Host::Caldav, &cal, "1", "<D:getetag/>").await;
    let mut seen = Vec::new();
    let mut t = String::new();
    for round in 0..3 {
        let ms = report(&dav, &cal, &sync_collection(&t, None)).await.xml();
        let truncated = ms.all(NS_DAV, "response").any(|r| {
            status_of(r) == Some("HTTP/1.1 507 Insufficient Storage")
                && r.kid(NS_DAV, "href").is_some_and(|h| h.text == cal)
        });
        assert_eq!(truncated, round < 2, "round {round}");
        seen.extend(hrefs(&ms).into_iter().filter(|h| *h != cal));
        t = token(&ms);
    }
    assert_eq!(seen, names);
    assert_eq!(t, dav.sync_token(&cal));
}

#[tokio::test]
async fn delay_fault_and_latency_slow_responses_down() {
    let (dav, _) = generic().await;
    let url = dav.server_url();
    let body = propfind("<D:current-user-principal/>");
    dav.fail(Req::Any, Fault::Delay(Duration::from_millis(300)), 1);
    let t = Instant::now();
    assert_eq!(
        send("PROPFIND", &url, Some("0"), &body, ALICE).await.status,
        207
    );
    assert!(t.elapsed() >= Duration::from_millis(300));
    let t = Instant::now();
    send("PROPFIND", &url, Some("0"), &body, ALICE).await;
    assert!(t.elapsed() < Duration::from_millis(300), "once");
    dav.set_latency(Duration::from_millis(200));
    let t = Instant::now();
    send("PROPFIND", &url, Some("0"), &body, ALICE).await;
    assert!(t.elapsed() >= Duration::from_millis(200));

    // A method's own latency; the log holds the time each request spent.
    dav.set_latency(Duration::ZERO);
    dav.set_latency_for(
        Req::Method("PROPFIND"),
        Duration::from_millis(80),
        Duration::ZERO,
    );
    send("PROPFIND", &url, Some("0"), &body, ALICE).await;
    send("REPORT", &url, Some("0"), &body, ALICE).await;
    let served = dav.served().await;
    let [.., propfind, report] = served.as_slice() else {
        panic!("{served:?}")
    };
    assert_eq!(
        (propfind.method.as_str(), propfind.path.as_str()),
        ("PROPFIND", "/")
    );
    assert!(propfind.took >= Duration::from_millis(80), "{propfind:?}");
    assert_eq!(
        (report.method.as_str(), report.path.as_str()),
        ("REPORT", "/")
    );
    assert!(report.took < Duration::from_millis(80), "{report:?}");
}

#[tokio::test]
async fn redirect_fault_points_at_the_partition_or_outside_and_outside_only_logs() {
    let (dav, cal) = generic().await;
    let path = format!("{cal}?x=1");
    dav.fail(
        Req::Any,
        Fault::Redirect {
            status: 301,
            to: Host::CaldavPartition,
        },
        1,
    );
    let r = send(
        "PROPFIND",
        &format!("{}{path}", dav.url(Host::Caldav)),
        Some("0"),
        &propfind("<D:resourcetype/>"),
        ALICE,
    )
    .await;
    let location = format!("{}{path}", dav.url(Host::CaldavPartition));
    assert_eq!(
        (r.status, r.header("location")),
        (301, Some(location.as_str()))
    );
    let r = send(
        "PROPFIND",
        &location,
        Some("0"),
        &propfind("<D:resourcetype/>"),
        ALICE,
    )
    .await;
    assert_eq!(r.status, 207, "the partition serves the same tree");

    for status in [302, 307, 308] {
        dav.fail(
            Req::Any,
            Fault::Redirect {
                status,
                to: Host::Outside,
            },
            1,
        );
        let r = send(
            "GET",
            &format!("{}/x", dav.url(Host::Caldav)),
            None,
            "",
            ALICE,
        )
        .await;
        let outside = format!("{}/x", dav.url(Host::Outside));
        assert_eq!(
            (r.status, r.header("location")),
            (status, Some(outside.as_str()))
        );
    }
    dav.clear_requests();
    let r = send(
        "PROPFIND",
        &format!("{}{cal}", dav.url(Host::Outside)),
        Some("0"),
        "",
        None,
    )
    .await;
    assert_eq!(r.status, 404, "outside answers 404 to everything");
    let log = dav.requests();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (log[0].host, log[0].auth, log[0].method.as_str()),
        (Host::Outside, false, "PROPFIND")
    );
}

#[tokio::test]
async fn objects_change_or_vanish_between_listing_and_multiget() {
    let (dav, cal) = generic().await;
    let a = dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T100000Z"));
    let listed = dav.etag(&a).expect("etag");
    dav.fail(Req::Any, Fault::ChangeBeforeMultiget, 1);
    let ms = report(&dav, &cal, &sync_collection("", None)).await.xml();
    assert_eq!(
        found(resp(&ms, &a), NS_DAV, "getetag").expect("etag").text,
        listed,
        "not a multiget"
    );
    let t = token(&ms);
    let ms = report(
        &dav,
        &cal,
        &multiget("C:calendar-multiget", &[&a], "C:calendar-data"),
    )
    .await
    .xml();
    let fetched = found(resp(&ms, &a), NS_DAV, "getetag")
        .expect("etag")
        .text
        .clone();
    assert_ne!(fetched, listed);
    assert_eq!(dav.etag(&a), Some(fetched));
    assert_eq!(
        hrefs(&report(&dav, &cal, &sync_collection(&t, None)).await.xml()),
        std::slice::from_ref(&a),
        "the change shows in the next delta"
    );

    dav.fail(
        Req::Report("calendar-multiget"),
        Fault::DeleteBeforeMultiget,
        1,
    );
    let ms = report(
        &dav,
        &cal,
        &multiget("C:calendar-multiget", &[&a], "C:calendar-data"),
    )
    .await
    .xml();
    assert_eq!(status_of(resp(&ms, &a)), Some("HTTP/1.1 404 Not Found"));
    assert_eq!(dav.etag(&a), None);
    assert_eq!(
        send(
            "GET",
            &format!("{}{a}", dav.url(Host::Caldav)),
            None,
            "",
            ALICE
        )
        .await
        .status,
        404
    );
}

#[tokio::test]
async fn quirks_change_what_a_collection_reports() {
    let (dav, cal) = generic().await;
    let a = dav.put(&cal, "a.ics", &ics("a", "VEVENT", "20261201T100000Z"));
    let props =
        "<CS:getctag/><D:sync-token/><D:supported-report-set/><D:current-user-privilege-set/>";

    dav.quirk(&cal, Quirk::NoCtag);
    let c = pf(&dav, Host::Caldav, &cal, "0", props).await;
    assert!(missing(resp(&c, &cal), NS_CS, "getctag"));

    dav.quirk(&cal, Quirk::NoSync);
    let c = pf(&dav, Host::Caldav, &cal, "0", props).await;
    let r = resp(&c, &cal);
    assert!(missing(r, NS_DAV, "sync-token"));
    let reports = found(r, NS_DAV, "supported-report-set")
        .expect("reports")
        .all(NS_DAV, "supported-report")
        .count();
    assert_eq!(reports, 2, "no sync-collection");
    let resp_ = report(&dav, &cal, &sync_collection("", None)).await;
    assert_eq!(resp_.status, 403);
    assert_eq!(error_condition(&resp_), "supported-report");

    dav.quirk(&cal, Quirk::ReadOnly);
    let c = pf(&dav, Host::Caldav, &cal, "0", props).await;
    let privs: Vec<_> = found(resp(&c, &cal), NS_DAV, "current-user-privilege-set")
        .expect("privs")
        .all(NS_DAV, "privilege")
        .map(|p| p.kids[0].name.clone())
        .collect();
    assert_eq!(privs, ["read", "read-current-user-privilege-set"]);

    let url = format!("{}{a}", dav.url(Host::Caldav));
    dav.quirk(&cal, Quirk::WeakEtag);
    let weak = dav.etag(&a).expect("etag");
    assert!(weak.starts_with("W/\""), "{weak}");
    let c = pf(&dav, Host::Caldav, &cal, "1", "<D:getetag/>").await;
    assert_eq!(
        found(resp(&c, &a), NS_DAV, "getetag").expect("etag").text,
        weak
    );
    assert_eq!(
        send("GET", &url, None, "", ALICE).await.header("etag"),
        Some(weak.as_str())
    );

    dav.quirk(&cal, Quirk::NoEtag);
    assert_eq!(dav.etag(&a), None);
    let c = pf(&dav, Host::Caldav, &cal, "1", "<D:getetag/>").await;
    assert!(missing(resp(&c, &a), NS_DAV, "getetag"));
    let r = send("GET", &url, None, "", ALICE).await;
    assert_eq!((r.status, r.header("etag")), (200, None));
}
