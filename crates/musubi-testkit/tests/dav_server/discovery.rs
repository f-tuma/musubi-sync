//! Discovery, homes and the hosts of a profile.

use musubi_testkit::dav::{
    El, Host, Kind, NS_CALDAV, NS_CARDDAV, NS_CS, NS_DAV, Profile, SYNC_TOKEN_PREFIX,
};

use super::{
    ALICE, found, generic, href_in, hrefs, missing, pf, propfind, resp, send, start, vcard,
};

#[tokio::test]
async fn well_known_redirects_unauthenticated_and_the_rest_needs_basic_auth() {
    let dav = start(Profile::Generic, false).await;
    for wk in ["/.well-known/caldav", "/.well-known/carddav"] {
        let r = send(
            "GET",
            &format!("{}{wk}", dav.url(Host::Caldav)),
            None,
            "",
            None,
        )
        .await;
        assert_eq!((r.status, r.header("location")), (301, Some("/")), "{wk}");
    }
    let url = dav.server_url();
    let body = propfind("<D:current-user-principal/>");
    for auth in [None, Some(("alice", "wrong")), Some(("bob", "secret"))] {
        let r = send("PROPFIND", &url, Some("0"), &body, auth).await;
        assert_eq!(r.status, 401, "{auth:?}");
        assert_eq!(
            r.header("www-authenticate"),
            Some("Basic realm=\"musubi-fake-dav\"")
        );
    }
    let r = send("PROPFIND", &url, Some("0"), &body, ALICE).await;
    assert_eq!(r.status, 207);
    assert_eq!(
        href_in(resp(&r.xml(), "/"), NS_DAV, "current-user-principal"),
        "/principals/alice/"
    );

    dav.set_password("rotated");
    assert_eq!(
        send("PROPFIND", &url, Some("0"), &body, ALICE).await.status,
        401
    );
    let r = send(
        "PROPFIND",
        &url,
        Some("0"),
        &body,
        Some(("alice", "rotated")),
    )
    .await;
    assert_eq!(r.status, 207);
}

#[tokio::test]
async fn principal_and_homes_answer_discovery_propfinds() {
    let (dav, cal) = generic().await;
    let book = dav.add_collection(Kind::AddressBook, "contacts", "Contacts");
    let sub = dav.add_collection(Kind::Subscribed, "holidays", "Holidays");
    let all = dav.add_collection(Kind::Calendar(&[]), "all", "All");
    assert_eq!(
        (
            cal.as_str(),
            book.as_str(),
            dav.principal(),
            dav.calendar_home(),
            dav.addressbook_home()
        ),
        (
            "/calendars/alice/work/",
            "/addressbooks/alice/contacts/",
            "/principals/alice/".into(),
            "/calendars/alice/".into(),
            "/addressbooks/alice/".into()
        )
    );

    let ms = pf(
        &dav,
        Host::Caldav,
        "/principals/alice/",
        "0",
        "<D:principal-URL/><C:calendar-home-set/><CR:addressbook-home-set/><D:displayname/><D:resourcetype/><X:nope xmlns:X=\"urn:x\"/>",
    )
    .await;
    let p = resp(&ms, "/principals/alice/");
    assert_eq!(href_in(p, NS_DAV, "principal-URL"), "/principals/alice/");
    assert_eq!(
        href_in(p, NS_CALDAV, "calendar-home-set"),
        "/calendars/alice/"
    );
    assert_eq!(
        href_in(p, NS_CARDDAV, "addressbook-home-set"),
        "/addressbooks/alice/"
    );
    assert_eq!(found(p, NS_DAV, "displayname").expect("name").text, "alice");
    assert!(
        found(p, NS_DAV, "resourcetype")
            .expect("rt")
            .kid(NS_DAV, "principal")
            .is_some()
    );
    assert!(
        missing(p, "urn:x", "nope"),
        "unknown props go to a 404 propstat: {p:?}"
    );

    let props = "<D:resourcetype/><D:displayname/><C:supported-calendar-component-set/><D:sync-token/>\
                 <CS:getctag/><D:supported-report-set/><D:current-user-privilege-set/>";
    let ms = pf(&dav, Host::Caldav, "/calendars/alice/", "1", props).await;
    let mut got = hrefs(&ms);
    got.sort();
    assert_eq!(
        got,
        [
            "/calendars/alice/",
            "/calendars/alice/all/",
            "/calendars/alice/holidays/",
            "/calendars/alice/inbox/",
            "/calendars/alice/outbox/",
            "/calendars/alice/work/"
        ]
    );
    let w = resp(&ms, &cal);
    let rt = found(w, NS_DAV, "resourcetype").expect("rt");
    assert!(rt.kid(NS_DAV, "collection").is_some() && rt.kid(NS_CALDAV, "calendar").is_some());
    assert_eq!(
        found(w, NS_DAV, "displayname").expect("name").text,
        "Work & play"
    );
    let comps: Vec<_> = found(w, NS_CALDAV, "supported-calendar-component-set")
        .expect("comps")
        .all(NS_CALDAV, "comp")
        .map(|c| c.attr("name").expect("name").to_owned())
        .collect();
    assert_eq!(comps, ["VEVENT", "VTODO"]);
    assert!(
        found(w, NS_DAV, "sync-token")
            .expect("token")
            .text
            .starts_with(&format!("{SYNC_TOKEN_PREFIX}{cal}"))
    );
    assert!(
        found(w, NS_CS, "getctag")
            .expect("ctag")
            .text
            .starts_with("ctag-")
    );
    let reports: Vec<_> = found(w, NS_DAV, "supported-report-set")
        .expect("reports")
        .all(NS_DAV, "supported-report")
        .map(|r| {
            r.kid(NS_DAV, "report").expect("report").kids[0]
                .name
                .clone()
        })
        .collect();
    assert_eq!(
        reports,
        ["calendar-query", "calendar-multiget", "sync-collection"]
    );
    let privs: Vec<_> = found(w, NS_DAV, "current-user-privilege-set")
        .expect("privs")
        .all(NS_DAV, "privilege")
        .map(|p| p.kids[0].name.clone())
        .collect();
    assert!(
        privs.contains(&"write".to_owned()) && privs.contains(&"read".to_owned()),
        "{privs:?}"
    );
    assert!(missing(
        resp(&ms, &all),
        NS_CALDAV,
        "supported-calendar-component-set"
    ));
    for (href, ns, name) in [
        ("/calendars/alice/inbox/", NS_CALDAV, "schedule-inbox"),
        ("/calendars/alice/outbox/", NS_CALDAV, "schedule-outbox"),
        (sub.as_str(), NS_CS, "subscribed"),
    ] {
        let r = resp(&ms, href);
        assert!(
            found(r, NS_DAV, "resourcetype")
                .expect("rt")
                .kid(ns, name)
                .is_some(),
            "{href}"
        );
        assert!(missing(r, NS_DAV, "sync-token"), "{href} does not sync");
    }

    let ms = pf(
        &dav,
        Host::Caldav,
        "/addressbooks/alice/",
        "1",
        "<D:resourcetype/><CR:supported-address-data/>",
    )
    .await;
    let b = resp(&ms, &book);
    assert!(
        found(b, NS_DAV, "resourcetype")
            .expect("rt")
            .kid(NS_CARDDAV, "addressbook")
            .is_some()
    );
    let versions: Vec<_> = found(b, NS_CARDDAV, "supported-address-data")
        .expect("data")
        .all(NS_CARDDAV, "address-data-type")
        .map(|t| {
            (
                t.attr("content-type").expect("ct").to_owned(),
                t.attr("version").expect("v").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        versions,
        [
            ("text/vcard".into(), "3.0".into()),
            ("text/vcard".into(), "4.0".into())
        ]
    );

    dav.remove_collection(&book);
    let r = send(
        "PROPFIND",
        &format!("{}{book}", dav.url(Host::Caldav)),
        Some("0"),
        &propfind("<D:resourcetype/>"),
        ALICE,
    )
    .await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn icloud_profile_splits_entries_and_puts_homes_on_partition_hosts() {
    let dav = start(Profile::Icloud, false).await;
    let book = dav.add_collection(Kind::AddressBook, "card", "Contacts");
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "home", "Home");
    assert_ne!(dav.carddav_url(), dav.server_url());
    let props = "<C:calendar-home-set/><CR:addressbook-home-set/>";

    let ms = pf(&dav, Host::Caldav, "/principals/alice/", "0", props).await;
    let p = resp(&ms, "/principals/alice/");
    assert_eq!(
        href_in(p, NS_CALDAV, "calendar-home-set"),
        format!("{}/calendars/alice/", dav.url(Host::CaldavPartition))
    );
    assert!(missing(p, NS_CARDDAV, "addressbook-home-set"));
    let ms = pf(&dav, Host::Carddav, "/principals/alice/", "0", props).await;
    let p = resp(&ms, "/principals/alice/");
    assert_eq!(
        href_in(p, NS_CARDDAV, "addressbook-home-set"),
        format!("{}/addressbooks/alice/", dav.url(Host::CarddavPartition))
    );
    assert!(missing(p, NS_CALDAV, "calendar-home-set"));

    let ms = pf(
        &dav,
        Host::CaldavPartition,
        "/calendars/alice/",
        "1",
        "<D:resourcetype/><D:current-user-privilege-set/>",
    )
    .await;
    let n = resp(&ms, "/calendars/alice/notification/");
    assert!(
        found(n, NS_DAV, "resourcetype")
            .expect("rt")
            .kid(NS_CS, "notification")
            .is_some()
    );
    let privs = |r: &El| -> Vec<String> {
        found(r, NS_DAV, "current-user-privilege-set")
            .expect("privileges")
            .all(NS_DAV, "privilege")
            .map(|p| p.kids[0].name.clone())
            .collect()
    };
    // T11's sets.
    assert!(privs(resp(&ms, &cal)).contains(&"read-free-busy".to_owned()));
    assert_eq!(
        privs(n),
        ["read", "unbind", "read-current-user-privilege-set"]
    );

    let ms = pf(
        &dav,
        Host::CarddavPartition,
        "/addressbooks/alice/",
        "1",
        "<CR:supported-address-data/><D:current-user-privilege-set/>",
    )
    .await;
    let b = resp(&ms, &book);
    assert!(missing(b, NS_CARDDAV, "supported-address-data"));
    assert_eq!(
        privs(b),
        [
            "read",
            "write",
            "bind",
            "read-acl",
            "read-current-user-privilege-set"
        ]
    );
    dav.put(&book, "a.vcf", &vcard("3.0", "A"));
}

#[tokio::test]
async fn generic_split_has_one_home_set_per_entry() {
    let dav = start(Profile::Generic, true).await;
    assert_eq!(dav.carddav_url(), format!("{}/", dav.url(Host::Carddav)));
    let props = "<C:calendar-home-set/><CR:addressbook-home-set/>";
    let p = pf(&dav, Host::Caldav, "/principals/alice/", "0", props).await;
    let p = resp(&p, "/principals/alice/");
    assert_eq!(
        href_in(p, NS_CALDAV, "calendar-home-set"),
        "/calendars/alice/"
    );
    assert!(missing(p, NS_CARDDAV, "addressbook-home-set"));
    let p = pf(&dav, Host::Carddav, "/principals/alice/", "0", props).await;
    let p = resp(&p, "/principals/alice/");
    assert_eq!(
        href_in(p, NS_CARDDAV, "addressbook-home-set"),
        "/addressbooks/alice/"
    );
    assert!(missing(p, NS_CALDAV, "calendar-home-set"));
}
