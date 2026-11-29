//! `musubi-dav` writes against the fake DAV server, profiles `generic` and
//! `icloud`, without the engine (docs/plan/phase3.md, checkpoint K6).

use jiff::Timestamp;
use musubi_dav::{DavConfig, DavProvider, DavSetup, Profile};
use musubi_ical::IcalCodec;
use musubi_model::capability::ConditionalWrite;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::{MediaType, RemoteRef};
use musubi_model::{
    AccountCx, AccountId, ApplyOutcome, CodecWrite, CollectionRef, Credential, EntityKind, Event,
    Located, Provider, Raw, ReauthReason, Rejection, RemoteKey, RemoteObject, SyncError, Validator,
    WriteBase, WriteOp, WriteRequest,
};
use musubi_testkit::dav::{Config, FakeDav, Fault, Host, Kind, Profile as Server, Quirk, Req};
use secrecy::SecretString;

const TZ: &str = "BEGIN:VTIMEZONE\r\nTZID:Europe/Prague\r\nBEGIN:STANDARD\r\n\
                  DTSTART:19701025T030000\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\n\
                  TZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\n\
                  DTSTART:19700329T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\n\
                  TZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n";

/// An event in `Europe/Prague` with our short `VTIMEZONE`.
fn event(uid: &str, summary: &str) -> Raw {
    let body = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//musubi//test//EN\r\n{TZ}BEGIN:VEVENT\r\n\
         UID:{uid}\r\nDTSTAMP:20261101T000000Z\r\nDTSTART;TZID=Europe/Prague:20261207T090000\r\n\
         DURATION:PT30M\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    Raw {
        media_type: MediaType::Calendar,
        body: body.into_bytes(),
    }
}

fn card(uid: &str, name: &str) -> Raw {
    Raw {
        media_type: MediaType::VCard,
        body: format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{name}\r\nN:{name};;;;\r\nEND:VCARD\r\n"
        )
        .into_bytes(),
    }
}

fn text(raw: &Raw) -> &str {
    std::str::from_utf8(&raw.body).unwrap()
}

struct World {
    dav: FakeDav,
    p: DavProvider,
    cx: AccountCx,
    cal: String,
    book: String,
}

async fn world(server: Server) -> World {
    let dav = FakeDav::start(Config {
        profile: server,
        ..Config::default()
    })
    .await
    .unwrap();
    let cal = dav.add_collection(Kind::Calendar(&["VEVENT", "VTODO"]), "work", "Work");
    let book = dav.add_collection(Kind::AddressBook, "card", "Contacts");
    let (profile, setup) = match server {
        Server::Generic => (
            Profile::Generic,
            DavSetup {
                server_url: Some(dav.server_url()),
                ..DavSetup::default()
            },
        ),
        Server::Icloud => (
            Profile::Icloud,
            DavSetup {
                caldav_url: Some(dav.server_url()),
                carddav_url: Some(dav.carddav_url()),
                allow_origins: vec![
                    dav.url(Host::CaldavPartition),
                    dav.url(Host::CarddavPartition),
                ],
                ..DavSetup::default()
            },
        ),
    };
    let p = provider(profile);
    let mut cx = musubi_testkit::account_cx(AccountId::from_u128(3), Timestamp::now());
    cx.credential = Credential::Basic {
        username: "alice".into(),
        password: SecretString::from("secret"),
    };
    cx.endpoint = Some(setup.endpoint_for(profile).unwrap());
    let d = p.connect(&cx).await.unwrap();
    cx.endpoint = d.endpoint.clone();
    dav.clear_requests();
    World {
        dav,
        p,
        cx,
        cal,
        book,
    }
}

fn provider(profile: Profile) -> DavProvider {
    DavProvider::with_profile(
        DavConfig {
            allow_private: true,
        },
        profile,
    )
    .unwrap()
}

fn req(kind: EntityKind, op: WriteOp) -> WriteRequest {
    WriteRequest::new(kind, op, Timestamp::now())
}

fn create(col: &str, key: &str, body: Raw) -> WriteRequest {
    let kind = if body.media_type == MediaType::VCard {
        EntityKind::Contact
    } else {
        EntityKind::Event
    };
    req(
        kind,
        WriteOp::create(CollectionRef(col.into()), RemoteKey(key.into()), body),
    )
}

fn target(o: &RemoteObject, col: &str) -> RemoteRef {
    RemoteRef {
        collection: CollectionRef(col.into()),
        key: o.key.clone(),
    }
}

fn update(o: &RemoteObject, col: &str, body: Raw) -> WriteRequest {
    req(
        o.kind,
        WriteOp::update(
            target(o, col),
            WriteBase::new(o.validator.clone(), o.raw.clone()),
            body,
        ),
    )
}

fn delete(o: &RemoteObject, col: &str) -> WriteRequest {
    req(o.kind, WriteOp::delete(target(o, col), o.validator.clone()))
}

/// The object and ETag of an applied write; asserts it asks for a refetch.
fn applied(out: ApplyOutcome) -> (RemoteObject, Option<Validator>) {
    match out {
        ApplyOutcome::Applied {
            object: Some(o),
            validator,
            refetch: true,
            ..
        } => (o, validator),
        o => panic!("not applied with refetch: {o:?}"),
    }
}

impl World {
    async fn apply(&self, r: &WriteRequest) -> Result<ApplyOutcome, SyncError> {
        self.p.writer().unwrap().apply(&self.cx, r).await
    }

    async fn locate(&self, r: &WriteRequest) -> Located {
        self.p.writer().unwrap().locate(&self.cx, r).await.unwrap()
    }

    /// The stored object, as the engine refetches it.
    async fn fetch(&self, col: &str, key: &RemoteKey) -> RemoteObject {
        let r = RemoteRef {
            collection: CollectionRef(col.into()),
            key: key.clone(),
        };
        let mut v = self.p.fetch(&self.cx, &[r]).await.unwrap();
        assert_eq!(v.len(), 1);
        v.pop().unwrap()
    }

    /// Creates `body` and returns the stored object.
    async fn created(&self, col: &str, key: &str, body: Raw) -> RemoteObject {
        let (o, _) = applied(self.apply(&create(col, key, body)).await.unwrap());
        self.fetch(col, &o.key).await
    }

    fn last(&self, method: &str) -> musubi_testkit::dav::Request {
        self.dav
            .requests()
            .into_iter()
            .rfind(|r| r.method == method)
            .unwrap_or_else(|| panic!("no {method}"))
    }
}

/// Decoded canonical event, projected as the engine compares it.
fn projection(raw: &Raw) -> musubi_model::CalendarEvent {
    match <IcalCodec as Codec<Event>>::decode(raw) {
        Decoded::Canonical(e) => <IcalCodec as CodecWrite<Event>>::project(&e),
        Decoded::Unsupported { reason } => panic!("{reason}"),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn generic_create_update_delete_with_preconditions() {
    let w = world(Server::Generic).await;
    let caps = w.p.descriptor();
    assert!(w.p.writer().is_some());
    for k in &caps.kinds {
        assert_eq!(k.write, k.kind != EntityKind::ContactGroup, "{:?}", k.kind);
    }

    // Create: PUT under the client key with If-None-Match: *.
    let new = create(&w.cal, "p1", event("p1", "One"));
    let (sent, etag) = applied(w.apply(&new).await.unwrap());
    assert_eq!(sent.key.0, format!("{}p1.ics", w.cal));
    let put = w.last("PUT");
    assert_eq!(put.path, format!("{}p1.ics", w.cal));
    assert_eq!(put.if_none_match.as_deref(), Some("*"));
    let stored = w.fetch(&w.cal, &sent.key).await;
    assert_eq!(Some(&stored.validator), etag.as_ref());
    assert_eq!(stored.raw, sent.raw);
    // The same create again: the key is taken.
    assert_eq!(w.apply(&new).await.unwrap(), ApplyOutcome::key_taken(None));

    // Update with If-Match; a stale validator is a conflict.
    let (o, etag2) = applied(
        w.apply(&update(&stored, &w.cal, event("p1", "Two")))
            .await
            .unwrap(),
    );
    assert_eq!(
        w.last("PUT").if_match.as_deref(),
        Some(stored.validator.0.as_str())
    );
    assert_ne!(etag2.as_ref(), Some(&stored.validator));
    assert_eq!(o.key, stored.key);
    let stale = w
        .apply(&update(&stored, &w.cal, event("p1", "Three")))
        .await
        .unwrap();
    assert_eq!(stale, ApplyOutcome::conflict(None));
    assert!(text(&w.fetch(&w.cal, &stored.key).await.raw).contains("SUMMARY:Two"));

    // Delete with If-Match: stale → conflict, current → deleted, gone → conflict.
    assert_eq!(
        w.apply(&delete(&stored, &w.cal)).await.unwrap(),
        ApplyOutcome::conflict(None)
    );
    let now = w.fetch(&w.cal, &stored.key).await;
    assert_eq!(
        w.apply(&delete(&now, &w.cal)).await.unwrap(),
        ApplyOutcome::deleted()
    );
    assert_eq!(
        w.last("DELETE").if_match.as_deref(),
        Some(now.validator.0.as_str())
    );
    assert_eq!(w.dav.etag(&now.key.0), None);
    assert_eq!(
        w.apply(&delete(&now, &w.cal)).await.unwrap(),
        ApplyOutcome::conflict(None)
    );
    // An update of a deleted object is a conflict too.
    assert_eq!(
        w.apply(&update(&now, &w.cal, event("p1", "Four")))
            .await
            .unwrap(),
        ApplyOutcome::conflict(None)
    );

    // Contacts the same way.
    let c = w.created(&w.book, "p2", card("p2", "Ann")).await;
    assert_eq!(c.key.0, format!("{}p2.vcf", w.book));
    assert_eq!(c.kind, EntityKind::Contact);
    applied(
        w.apply(&update(&c, &w.book, card("p2", "Bea")))
            .await
            .unwrap(),
    );
    assert_eq!(
        w.apply(&delete(&c, &w.book)).await.unwrap(),
        ApplyOutcome::conflict(None)
    );

    // A client key that would leave the collection never goes out.
    w.dav.clear_requests();
    for bad in ["../x", "a/b", "", "a.b"] {
        let e = w
            .apply(&create(&w.cal, bad, event("x", "x")))
            .await
            .unwrap_err();
        assert!(matches!(e, SyncError::Permanent(_)), "{bad}: {e:?}");
    }
    assert_eq!(w.dav.count("PUT"), 0);

    // Nor does an update or delete of a key outside its collection.
    let inside = w.created(&w.cal, "in", event("in", "In")).await;
    for key in [
        format!("{}x.vcf", w.book),
        format!("{}../card/x.vcf", w.cal),
        format!("{}./../../card/x.vcf", w.cal),
        w.cal.clone(),
        "/elsewhere.ics".to_owned(),
    ] {
        let mut o = inside.clone();
        o.key = RemoteKey(key.clone());
        w.dav.clear_requests();
        for r in [update(&o, &w.cal, event("in", "Out")), delete(&o, &w.cal)] {
            let e = w.apply(&r).await.unwrap_err();
            assert!(matches!(e, SyncError::Permanent(_)), "{key}: {e:?}");
        }
        assert!(w.dav.requests().is_empty(), "{key}");
    }
}

#[tokio::test]
async fn icloud_sends_no_stars_and_the_rewritten_body_is_the_new_base() {
    let w = world(Server::Icloud).await;
    let sent = event("p1", "One");
    let new = create(&w.cal, "p1", sent.clone());
    let (o, etag) = applied(w.apply(&new).await.unwrap());
    let put = w.last("PUT");
    assert_eq!((put.if_none_match, put.if_match), (None, None));
    assert_eq!(put.host, Host::CaldavPartition);

    // The refetched body is iCloud's (VTIMEZONE replaced and moved), with
    // the PUT's ETag: our write, not a concurrent change.
    let stored = w.fetch(&w.cal, &o.key).await;
    assert_eq!(Some(&stored.validator), etag.as_ref());
    assert_ne!(stored.raw, sent);
    assert!(text(&stored.raw).contains("X-LIC-LOCATION:Europe/Prague"));
    // locate matches by UID and projection, not bytes.
    let Located::Found { object, .. } = w.locate(&new).await else {
        panic!("not found")
    };
    assert_eq!(object, stored);
    assert_eq!(projection(&object.raw), projection(&sent));

    // An update over the rewritten base keeps iCloud's zone byte for byte
    // and is conditional.
    let next = text(&stored.raw).replace("SUMMARY:One", "SUMMARY:Two");
    let body = Raw {
        media_type: MediaType::Calendar,
        body: next.clone().into_bytes(),
    };
    applied(w.apply(&update(&stored, &w.cal, body)).await.unwrap());
    assert_eq!(
        w.last("PUT").if_match.as_deref(),
        Some(stored.validator.0.as_str())
    );
    let again = w.fetch(&w.cal, &stored.key).await;
    assert_eq!(text(&again.raw), next);
    assert_eq!(
        w.apply(&update(&stored, &w.cal, event("p1", "Three")))
            .await
            .unwrap(),
        ApplyOutcome::conflict(None)
    );

    // Calendar DELETE is conditional on iCloud.
    assert_eq!(
        w.apply(&delete(&stored, &w.cal)).await.unwrap(),
        ApplyOutcome::conflict(None)
    );
    assert_eq!(
        w.apply(&delete(&again, &w.cal)).await.unwrap(),
        ApplyOutcome::deleted()
    );
}

#[tokio::test]
async fn icloud_card_delete_compares_the_etag_first() {
    let w = world(Server::Icloud).await;
    let caps = w.p.descriptor();
    let contact = caps
        .kinds
        .iter()
        .find(|k| k.kind == EntityKind::Contact)
        .unwrap();
    assert_eq!(contact.conditional_delete, ConditionalWrite::None);
    assert_eq!(
        contact.conditional_update,
        ConditionalWrite::StrongValidator
    );
    let event = caps
        .kinds
        .iter()
        .find(|k| k.kind == EntityKind::Event)
        .unwrap();
    assert_eq!(event.conditional_delete, ConditionalWrite::StrongValidator);

    let c = w.created(&w.book, "p2", card("p2", "Ann")).await;
    let put = w.last("PUT");
    // Cards keep an existing one under If-None-Match: * (T14 3.2).
    assert_eq!(
        (put.if_none_match.as_deref(), put.host),
        (Some("*"), Host::CarddavPartition)
    );
    let again = create(&w.book, "p2", card("p2", "Other"));
    assert_eq!(
        w.apply(&again).await.unwrap(),
        ApplyOutcome::key_taken(Some(c.clone()))
    );
    assert!(text(&w.fetch(&w.book, &c.key).await.raw).contains("FN:Ann"));
    // A 403 for a card that is not there is a rejection.
    w.dav.fail(
        Req::Method("PUT"),
        Fault::Status {
            status: 403,
            retry_after: None,
        },
        1,
    );
    let out = w.apply(&create(&w.book, "p9", card("p9", "Nob"))).await;
    assert!(matches!(out, Ok(ApplyOutcome::Rejected { .. })), "{out:?}");
    let newer = w.dav.put(&w.book, "p2.vcf", text(&card("p2", "Bea")));

    // Stale: iCloud would delete anyway, so nothing is sent; the current
    // card comes back for the merge.
    w.dav.clear_requests();
    let out = w.apply(&delete(&c, &w.book)).await.unwrap();
    let ApplyOutcome::Conflict {
        current: Some(now), ..
    } = out
    else {
        panic!("{out:?}")
    };
    assert!(text(&now.raw).contains("FN:Bea"));
    assert_eq!(w.dav.count("DELETE"), 0);
    assert!(w.dav.etag(&newer).is_some());

    // Current: GET, then DELETE.
    assert_eq!(
        w.apply(&delete(&now, &w.book)).await.unwrap(),
        ApplyOutcome::deleted()
    );
    let methods: Vec<String> = w.dav.requests().into_iter().map(|r| r.method).collect();
    assert_eq!(methods, ["GET", "GET", "DELETE"]);
    assert_eq!(w.dav.etag(&newer), None);
    // Gone: a conflict, not iCloud's 204.
    assert_eq!(
        w.apply(&delete(&now, &w.book)).await.unwrap(),
        ApplyOutcome::conflict(None)
    );
    // Card updates stay conditional.
    let d = w.created(&w.book, "p3", card("p3", "Cid")).await;
    applied(
        w.apply(&update(&d, &w.book, card("p3", "Dan")))
            .await
            .unwrap(),
    );
    assert_eq!(
        w.apply(&update(&d, &w.book, card("p3", "Eve")))
            .await
            .unwrap(),
        ApplyOutcome::conflict(None)
    );
}

#[tokio::test]
async fn lost_answers_are_uncertain_and_locate_resolves_them() {
    for server in [Server::Generic, Server::Icloud] {
        let w = world(server).await;
        for (col, body) in [(&w.cal, event("e1", "One")), (&w.book, card("c1", "Ann"))] {
            let ck = if body.media_type == MediaType::VCard {
                "c1"
            } else {
                "e1"
            };
            let new = create(col, ck, body.clone());
            assert_eq!(w.locate(&new).await, Located::Absent);

            // Create: committed, answer lost.
            w.dav.fail(Req::Method("PUT"), Fault::TimeoutAfterCommit, 1);
            assert_eq!(w.apply(&new).await.unwrap(), ApplyOutcome::Uncertain);
            let Located::Found { object: o, .. } = w.locate(&new).await else {
                panic!("create not found")
            };
            assert_eq!(
                o.key.0,
                format!("{col}{ck}.{}", if col == &w.cal { "ics" } else { "vcf" })
            );

            // Update: the found validator is the new one.
            let up = update(
                &o,
                col,
                if col == &w.cal {
                    event("e1", "Two")
                } else {
                    card("c1", "Bea")
                },
            );
            w.dav.fail(Req::Method("PUT"), Fault::TimeoutAfterCommit, 1);
            assert_eq!(w.apply(&up).await.unwrap(), ApplyOutcome::Uncertain);
            let Located::Found { object: o2, .. } = w.locate(&up).await else {
                panic!("update target not found")
            };
            assert_ne!(o2.validator, o.validator);

            // Delete: absent afterwards.
            let del = delete(&o2, col);
            w.dav
                .fail(Req::Method("DELETE"), Fault::TimeoutAfterCommit, 1);
            assert_eq!(w.apply(&del).await.unwrap(), ApplyOutcome::Uncertain);
            assert_eq!(w.locate(&del).await, Located::Absent);
        }
        // One object per create: nothing duplicated.
        assert_eq!(w.dav.count("PUT"), 4);
    }
}

#[tokio::test]
async fn statuses_after_sending_map_to_outcomes_and_errors() {
    let w = world(Server::Generic).await;
    let new = create(&w.cal, "s1", event("s1", "One"));
    let status = |s: u16, ra: Option<u64>| Fault::Status {
        status: s,
        retry_after: ra,
    };
    let put = Req::Method("PUT");
    type Check = fn(&Result<ApplyOutcome, SyncError>) -> bool;
    let cases: Vec<(Fault, Check)> = vec![
        (status(500, None), |r| {
            matches!(r, Ok(ApplyOutcome::Uncertain))
        }),
        (status(502, None), |r| {
            matches!(r, Ok(ApplyOutcome::Uncertain))
        }),
        (status(503, None), |r| {
            matches!(r, Ok(ApplyOutcome::Uncertain))
        }),
        // After sending, a 5xx says nothing about the write (K1).
        (status(503, Some(7)), |r| {
            matches!(r, Ok(ApplyOutcome::Uncertain))
        }),
        (status(429, None), |r| {
            matches!(r, Err(SyncError::RateLimited { .. }))
        }),
        (status(507, None), |r| {
            matches!(r, Ok(ApplyOutcome::Uncertain))
        }),
        (status(401, None), |r| {
            matches!(
                r,
                Err(SyncError::ReauthRequired {
                    reason: ReauthReason::Rejected
                })
            )
        }),
        (status(403, None), |r| {
            matches!(
                r,
                Ok(ApplyOutcome::Rejected {
                    rejection: Rejection::Other(_),
                    ..
                })
            )
        }),
        (status(400, None), |r| {
            matches!(r, Ok(ApplyOutcome::Rejected { .. }))
        }),
        (status(404, None), |r| {
            matches!(r, Err(SyncError::Rediscover))
        }),
    ];
    for (fault, ok) in cases {
        w.dav.fail(put.clone(), fault.clone(), 1);
        let r = w.apply(&new).await;
        assert!(ok(&r), "{fault:?}: {r:?}");
    }
    // Same mapping for DELETE; a 5xx is uncertain.
    let o = w.created(&w.cal, "s2", event("s2", "Two")).await;
    w.dav.fail(Req::Method("DELETE"), status(500, None), 1);
    assert_eq!(
        w.apply(&delete(&o, &w.cal)).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert!(w.dav.etag(&o.key.0).is_some());

    // Nothing sent (connection refused): Transient, never Uncertain.
    let World { dav, cx, .. } = w;
    drop(dav);
    let fresh = provider(Profile::Generic);
    let e = fresh.writer().unwrap().apply(&cx, &new).await.unwrap_err();
    assert!(matches!(e, SyncError::Transient(_)), "{e:?}");
}

#[tokio::test]
async fn writes_never_leave_the_allowed_origins() {
    let w = world(Server::Generic).await;
    let new = create(&w.cal, "r1", event("r1", "One"));
    // A redirect outside: refused before anything goes there.
    w.dav.fail(
        Req::Method("PUT"),
        Fault::Redirect {
            status: 307,
            to: Host::Outside,
        },
        1,
    );
    let e = w.apply(&new).await.unwrap_err();
    assert!(
        matches!(
            e,
            SyncError::ReauthRequired {
                reason: ReauthReason::EndpointMoved
            }
        ),
        "{e:?}"
    );
    let outside = w
        .dav
        .requests()
        .iter()
        .filter(|r| r.host == Host::Outside)
        .count();
    assert_eq!(outside, 0);
    assert_eq!(w.dav.count("PUT"), 1);
    // A permanent redirect inside: the collection moved.
    w.dav.fail(
        Req::Method("PUT"),
        Fault::Redirect {
            status: 308,
            to: Host::Caldav,
        },
        1,
    );
    assert!(matches!(w.apply(&new).await, Err(SyncError::Rediscover)));
    // A temporary one inside is followed with the same precondition.
    w.dav.fail(
        Req::Method("PUT"),
        Fault::Redirect {
            status: 307,
            to: Host::Caldav,
        },
        1,
    );
    applied(w.apply(&new).await.unwrap());
    let puts: Vec<_> = w
        .dav
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 4);
    assert!(
        puts.iter()
            .all(|r| r.host == Host::Caldav && r.if_none_match.as_deref() == Some("*"))
    );
}

#[tokio::test]
async fn without_etags_writes_compare_the_body_first() {
    let w = world(Server::Generic).await;
    w.dav.quirk(&w.cal, Quirk::NoEtag);
    let (o, etag) = applied(
        w.apply(&create(&w.cal, "n1", event("n1", "One")))
            .await
            .unwrap(),
    );
    assert_eq!(etag, None);
    let stored = w.fetch(&w.cal, &o.key).await;
    assert!(stored.validator.0.starts_with("musubi:"));

    // Unchanged: GET, then PUT without If-Match.
    w.dav.clear_requests();
    applied(
        w.apply(&update(&stored, &w.cal, event("n1", "Two")))
            .await
            .unwrap(),
    );
    let methods: Vec<String> = w.dav.requests().into_iter().map(|r| r.method).collect();
    assert_eq!(methods, ["GET", "PUT"]);
    assert_eq!(w.last("PUT").if_match, None);
    // Changed since: the current object, nothing written.
    w.dav.clear_requests();
    let out = w
        .apply(&update(&stored, &w.cal, event("n1", "Three")))
        .await
        .unwrap();
    assert!(
        matches!(&out, ApplyOutcome::Conflict { current: Some(c), .. } if text(&c.raw).contains("SUMMARY:Two")),
        "{out:?}"
    );
    assert_eq!(w.dav.count("PUT"), 0);
    let now = w.fetch(&w.cal, &o.key).await;
    assert_eq!(
        w.apply(&delete(&now, &w.cal)).await.unwrap(),
        ApplyOutcome::deleted()
    );
    assert_eq!(w.last("DELETE").if_match, None);
}
