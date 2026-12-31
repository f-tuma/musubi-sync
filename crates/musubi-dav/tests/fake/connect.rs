//! Discovery, redirects and the errors of connecting.

use musubi_dav::{ConnectError, DavConfig, DavProvider, DavSetup, Principals};
use musubi_model::capability::DeltaSupport;
use musubi_model::provider::{Access, Discovery, Relation};
use musubi_model::{CollectionRef, EntityKind, Provider, ReauthReason, RemoteKey, SyncError};
use musubi_testkit::dav::{Config, FakeDav, Fault, Host, Kind, Quirk, Req};

use super::{
    PASSWORD, card, col, connected, cx, err, fake, full, keys, provider, rref, setup, synced,
};

#[tokio::test]
async fn discovers_through_well_known_and_a_direct_url() {
    let dav = fake().await;
    let ev = dav.add_collection(Kind::Calendar(&["VEVENT"]), "work", "Work");
    let todo = dav.add_collection(Kind::Calendar(&["VTODO"]), "todo", "Todo");
    let all = dav.add_collection(Kind::Calendar(&[]), "all", "All");
    let journal = dav.add_collection(Kind::Calendar(&["VJOURNAL"]), "journal", "J");
    let ro = dav.add_collection(Kind::Calendar(&["VEVENT"]), "shared", "Shared");
    let ctag = dav.add_collection(Kind::Calendar(&["VEVENT"]), "ctag", "Ctag");
    let none = dav.add_collection(Kind::Calendar(&["VEVENT"]), "none", "None");
    let sub = dav.add_collection(Kind::Subscribed, "holidays", "Holidays");
    let book = dav.add_collection(Kind::AddressBook, "contacts", "Contacts");
    dav.quirk(&ro, Quirk::ReadOnly);
    dav.quirk(&ctag, Quirk::NoSync);
    dav.quirk(&none, Quirk::NoSync);
    dav.quirk(&none, Quirk::NoCtag);
    dav.quirk(&ev, Quirk::OwnedByUser);
    dav.quirk(&ro, Quirk::OwnedByOther);
    dav.quirk(&all, Quirk::OwnedByOther);
    dav.quirk(&todo, Quirk::OwnedByUser);
    dav.quirk(&todo, Quirk::SharedToUser);
    dav.quirk(&ev, Quirk::Colored);
    let p = provider();

    let (_, d) = connected(&p, &setup(dav.server_url())).await;
    let relation = |key: &str| col(&d, key).relation();
    assert_eq!(relation(&ev), Relation::Owner);
    assert_eq!(relation(&ro), Relation::Reader);
    assert_eq!(relation(&all), Relation::Writer);
    // The mark of a shared collection wins over its owner.
    assert_eq!(relation(&todo), Relation::Writer);
    // A server without `D:owner` leaves it open, whatever the rights are.
    assert_eq!(relation(&ctag), Relation::Unknown);
    assert_eq!(col(&d, &ev).color.as_deref(), Some("#ff2968"));
    assert_eq!(col(&d, &ro).color, None);
    assert_eq!(
        dav.count("PROPFIND"),
        dav.requests()
            .iter()
            .filter(|r| r.method == "PROPFIND")
            .count()
    );
    assert!(
        dav.requests()
            .iter()
            .any(|r| r.path == "/.well-known/caldav")
    );
    let mut found: Vec<&str> = d.collections.iter().map(|c| c.remote.0.as_str()).collect();
    found.sort();
    let mut want = vec![&ev, &todo, &all, &ro, &ctag, &none, &book];
    want.sort();
    assert_eq!(found, want);
    for skipped in [&journal, &sub] {
        assert!(!found.contains(&skipped.as_str()));
    }
    assert!(
        !found
            .iter()
            .any(|k| k.ends_with("/inbox/") || k.ends_with("/outbox/"))
    );
    let c = col(&d, &ev);
    assert_eq!(
        (c.kind, c.name.as_str(), c.access),
        (EntityKind::Event, "Work", Access::Writer)
    );
    assert_eq!(c.delta, Some(DeltaSupport::SyncToken));
    assert_eq!(col(&d, &todo).kind, EntityKind::Task);
    assert_eq!(col(&d, &all).kind, EntityKind::Event);
    assert_eq!(col(&d, &ro).access, Access::Reader);
    assert_eq!(col(&d, &ctag).delta, Some(DeltaSupport::CtagEtag));
    assert_eq!(col(&d, &none).delta, Some(DeltaSupport::None));
    assert_eq!(col(&d, &book).kind, EntityKind::Contact);
    let principals = Principals::of(d.endpoint.as_ref().unwrap());
    let principal = format!("{}{}", dav.url(Host::Caldav), dav.principal());
    assert_eq!(principals.subject(), Some(principal.as_str()));
    assert_eq!(principals.carddav.as_deref(), Some(principal.as_str()));

    // A direct URL (non-empty path) skips the well-known lookup.
    dav.clear_requests();
    let direct = format!("{}{}", dav.url(Host::Caldav), dav.calendar_home());
    let (_, d2) = connected(&p, &setup(direct)).await;
    assert!(
        !dav.requests()
            .iter()
            .any(|r| r.path.starts_with("/.well-known/"))
    );
    assert_eq!(d2.collections.len(), d.collections.len());
    assert_eq!(Principals::of(d2.endpoint.as_ref().unwrap()), principals);
}

#[tokio::test]
async fn discovers_split_caldav_and_carddav_hosts() {
    let dav = FakeDav::start(Config {
        split: true,
        ..Config::default()
    })
    .await
    .unwrap();
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT"]), "cal", "Cal");
    let book = dav.add_collection(Kind::AddressBook, "contacts", "Contacts");
    dav.put(&book, "c1.vcf", &card("c1"));
    let p = provider();
    let s = DavSetup {
        caldav_url: Some(dav.server_url()),
        carddav_url: Some(dav.carddav_url()),
        ..DavSetup::default()
    };
    let (cx, d) = connected(&p, &s).await;
    col(&d, &cal);
    assert_eq!(col(&d, &book).kind, EntityKind::Contact);
    let pr = Principals::of(d.endpoint.as_ref().unwrap());
    assert_eq!(
        pr.caldav,
        Some(format!("{}{}", dav.url(Host::Caldav), dav.principal()))
    );
    assert_eq!(
        pr.carddav,
        Some(format!("{}{}", dav.url(Host::Carddav), dav.principal()))
    );
    // The address book is read on its own host.
    dav.clear_requests();
    let pages = full(&p, &cx, &book).await;
    assert_eq!(keys(&pages), [format!("{book}c1.vcf")]);
    assert!(dav.requests().iter().all(|r| r.host == Host::Carddav));
    let refs = [rref(
        CollectionRef(book.clone()),
        RemoteKey(format!("{book}c1.vcf")),
    )];
    let objs = p.fetch(&cx, &refs).await.unwrap();
    assert_eq!(objs[0].kind, EntityKind::Contact);
    // A CardDAV-only account takes its subject from the CardDAV principal.
    let s = DavSetup {
        carddav_url: Some(dav.carddav_url()),
        ..DavSetup::default()
    };
    let (_, d) = connected(&p, &s).await;
    let pr = Principals::of(d.endpoint.as_ref().unwrap());
    assert_eq!(pr.caldav, None);
    assert_eq!(pr.subject(), pr.carddav.as_deref());
}

#[tokio::test]
async fn redirects_inside_and_outside_the_allowed_origins() {
    let dav = fake().await;
    let (p, cx, c, cursor) = synced(&dav).await;
    let sync = Req::Report("sync-collection");
    for status in [301, 308] {
        dav.fail(
            sync.clone(),
            Fault::Redirect {
                status,
                to: Host::Caldav,
            },
            1,
        );
        let e = err(&p, &cx, &c, Some(cursor.clone())).await;
        assert!(matches!(e, SyncError::Rediscover), "{status}: {e:?}");
    }
    for status in [301, 302, 307, 308] {
        dav.fail(
            sync.clone(),
            Fault::Redirect {
                status,
                to: Host::Outside,
            },
            1,
        );
        let e = err(&p, &cx, &c, Some(cursor.clone())).await;
        assert!(
            matches!(
                e,
                SyncError::ReauthRequired {
                    reason: ReauthReason::EndpointMoved
                }
            ),
            "{status}: {e:?}"
        );
    }
    // The target got no request at all, so no Authorization either.
    assert!(dav.requests().iter().all(|r| r.host != Host::Outside));

    // 302/307 inside the origins are followed with the password.
    dav.fail(
        Req::Report("calendar-multiget"),
        Fault::Redirect {
            status: 307,
            to: Host::Caldav,
        },
        1,
    );
    let refs = [rref(
        CollectionRef(c.clone()),
        RemoteKey(format!("{c}0.ics")),
    )];
    assert_eq!(p.fetch(&cx, &refs).await.unwrap().len(), 1);
}

#[tokio::test]
async fn connect_errors() {
    let dav = fake().await;
    dav.add_collection(Kind::Calendar(&["VEVENT"]), "cal", "Cal");
    let p = provider();
    let s = setup(dav.server_url());

    let e = p.connect(&cx(&s, "wrong")).await.unwrap_err();
    assert!(matches!(e, ConnectError::Unauthorized), "{e:?}");
    assert!(!format!("{e} {e:?}").contains("wrong"));
    let c = cx(&s, "wrong");
    assert!(!format!("{:?} {:?}", c.credential, c).contains("wrong"));
    let e = p.discover(&c).await.unwrap_err();
    assert!(matches!(
        e,
        SyncError::ReauthRequired {
            reason: ReauthReason::Rejected
        }
    ));

    let e = p
        .connect(&cx(
            &setup(format!("{}/", dav.url(Host::Outside))),
            PASSWORD,
        ))
        .await
        .unwrap_err();
    assert!(matches!(e, ConnectError::NotDav(_)), "{e:?}");

    dav.clear_requests();
    dav.fail(
        Req::Method("PROPFIND"),
        Fault::Redirect {
            status: 302,
            to: Host::Outside,
        },
        1,
    );
    let e = p.connect(&cx(&s, PASSWORD)).await.unwrap_err();
    let ConnectError::CrossOriginRedirect(target) = e else {
        panic!("{e:?}")
    };
    assert!(target.starts_with(&dav.url(Host::Outside)), "{target}");
    assert!(dav.requests().iter().all(|r| r.host != Host::Outside));

    // The user confirms the target: the password may follow it now.
    let confirmed = DavSetup {
        allow_origins: vec![dav.url(Host::Outside)],
        ..s.clone()
    };
    dav.fail(
        Req::Method("PROPFIND"),
        Fault::Redirect {
            status: 307,
            to: Host::Outside,
        },
        1,
    );
    // The well-known lookup lands on Outside (404) and falls back to the entry.
    p.connect(&cx(&confirmed, PASSWORD)).await.unwrap();
    let outside: Vec<_> = dav
        .requests()
        .into_iter()
        .filter(|r| r.host == Host::Outside)
        .collect();
    assert_eq!(outside.len(), 1);
    assert!(outside[0].auth);

    // A reconnect must find the same principals.
    let (cx1, _) = connected(&p, &s).await;
    let other = fake().await;
    other.add_collection(Kind::Calendar(&["VEVENT"]), "cal", "Cal");
    let (cx2, _) = connected(&p, &setup(other.server_url())).await;
    let (e1, e2) = (
        cx1.endpoint.as_ref().unwrap(),
        cx2.endpoint.as_ref().unwrap(),
    );
    assert!(Principals::check_reconnect(e1, e1).is_ok());
    assert!(matches!(
        Principals::check_reconnect(e1, e2),
        Err(ConnectError::SubjectMismatch)
    ));
}

/// A server that answers every connection with `307` to `location`.
async fn redirector(location: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let r = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(r.as_bytes()).await;
        }
    });
    url
}

/// After a `303` the next request is a `GET` without a body.
#[tokio::test]
async fn see_other_is_followed_by_a_get() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/a/", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = vec![0u8; 65536];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let r = if req.starts_with("PROPFIND /a/ ") {
                "HTTP/1.1 303 See Other\r\nLocation: /b/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            log.lock().unwrap().push(req);
            let _ = s.write_all(r.as_bytes()).await;
        }
    });
    let _ = provider().connect(&cx(&setup(url), PASSWORD)).await;
    let seen = seen.lock().unwrap();
    let i = seen
        .iter()
        .position(|r| r.starts_with("PROPFIND /a/ "))
        .expect("PROPFIND sent");
    let next = seen[i + 1].to_ascii_lowercase();
    assert!(next.starts_with("get /b/ "), "{next}");
    assert!(
        !next.contains("content-type") && !next.contains("depth:"),
        "{next}"
    );
    assert!(next.ends_with("\r\n\r\n"), "body sent: {next}");
}

#[tokio::test]
async fn address_guard() {
    let dav = fake().await;
    dav.add_collection(Kind::Calendar(&["VEVENT"]), "cal", "Cal");
    let port = dav.url(Host::Caldav).rsplit(':').next().unwrap().to_owned();
    let strict = DavProvider::new(DavConfig::default()).unwrap();
    let lax = provider();
    let blocked =
        |r: Result<Discovery, ConnectError>| matches!(r, Err(ConnectError::BlockedAddress(_)));

    // A DNS name that resolves to 127.0.0.1: refused unless allow_private.
    let https_name = setup(format!("https://localhost:{port}/"));
    assert!(blocked(strict.connect(&cx(&https_name, PASSWORD)).await));
    let http_name = setup(format!("http://localhost:{port}/"));
    assert!(blocked(strict.connect(&cx(&http_name, PASSWORD)).await));
    // Loopback and private literals likewise; nothing reached the server.
    for u in [
        format!("https://127.0.0.1:{port}/"),
        format!("http://127.0.0.1:{port}/"),
        "https://10.1.2.3/".into(),
        "https://[::1]/".into(),
    ] {
        assert!(
            blocked(strict.connect(&cx(&setup(u.clone()), PASSWORD)).await),
            "{u}"
        );
    }
    assert!(dav.requests().is_empty());
    // allow_private: loopback over http works, through the name as well.
    let (_, d) = connected(&lax, &http_name).await;
    assert_eq!(d.collections.len(), 1);
    // http elsewhere never, not even with allow_private.
    assert!(blocked(
        lax.connect(&cx(&setup("http://192.0.2.1/".into()), PASSWORD))
            .await
    ));
    // Nor after a redirect, even to a confirmed origin.
    let via = redirector("http://192.0.2.1/dav/").await;
    let s = DavSetup {
        allow_origins: vec!["http://192.0.2.1".into()],
        ..setup(via)
    };
    assert!(blocked(lax.connect(&cx(&s, PASSWORD)).await));
}
