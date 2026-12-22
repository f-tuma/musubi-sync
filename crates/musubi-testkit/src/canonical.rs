//! Random canonical documents for the codecs' property tests
//! (`crates/musubi-google/tests/project_proptest.rs`,
//! `crates/musubi-ical/tests/project_proptest.rs`): events with zones,
//! all-day forms, series with excluded, added and changed occurrences,
//! attendees and alerts; tasks with a parent, times and progress; contacts
//! with every list member.
//!
//! The documents are what an application may hold in an entity, not what one
//! provider returns: they include values no single provider stores (two
//! locations, an alert at a fixed instant, a due time), so a codec's
//! `project` has something to drop.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Span, Timestamp};
use musubi_model::contact::{
    Address, Anniversary, AnniversaryKind, CardKind, EmailAddress, Link, Name, NameComponent,
    NameComponentKind, OnlineService, Organization, PartialDate, Phone, Photo,
};
use musubi_model::event::{
    Alert, AlertAction, AlertTrigger, Duration, EventStatus, FreeBusyStatus, Location, Participant,
    ParticipantRole, ParticipationStatus, PatchObject, Privacy, RecurrenceRule, RelativeTo,
};
use musubi_model::patch::Map;
use musubi_model::task::TaskProgress;
use musubi_model::write::{CodecWrite, KindWrite, Unsupported};
use musubi_model::{CalendarEvent, CalendarTask, ContactCard, Raw};
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{Value, json};

/// Text with the characters the text formats escape or fold on.
pub fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[A-Za-z0-9 ]{1,24}",
        1 => "[ -~äöüě€\n,;:\\\\\"]{0,60}",
    ]
}

/// A non-empty single-line value without surrounding blanks.
pub fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[A-Za-z][A-Za-z0-9]{0,11}",
        1 => "[A-Za-zäöüě€,;:\\\\\"][ -~äöüě€]{0,14}[A-Za-z0-9äöüě€,;:\\\\\"]",
    ]
}

fn id() -> impl Strategy<Value = String> {
    "[a-z0-9]{1,8}"
}

fn email() -> impl Strategy<Value = String> {
    "[a-z]{1,8}@example\\.(com|org)"
}

fn date() -> impl Strategy<Value = Date> {
    (2026..2029i16, 1..13i8, 1..29i8).prop_map(|(y, m, d)| jiff::civil::date(y, m, d))
}

fn time() -> impl Strategy<Value = Time> {
    prop_oneof![
        8 => (0..24i8, 0..4i8).prop_map(|(h, q)| jiff::civil::time(h, q * 15, 0, 0)),
        1 => (0..24i8, 0..60i8, 0..60i8).prop_map(|(h, m, s)| jiff::civil::time(h, m, s, 0)),
    ]
}

fn stamp() -> impl Strategy<Value = Timestamp> {
    (1_760_000_000i64..1_860_000_000).prop_map(|s| Timestamp::from_second(s).unwrap_or_default())
}

/// Zones of a timed item: floating, UTC, IANA zones with and without
/// daylight time (also a half-hour one), and a custom zone.
fn zone() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        2 => Just(None),
        2 => Just(Some("Etc/UTC".to_owned())),
        6 => select(vec![
            "Europe/Prague",
            "America/New_York",
            "Asia/Kolkata",
            "Australia/Lord_Howe",
            "America/Sao_Paulo",
            // Daylight time by no yearly rule.
            "Africa/Cairo",
            "America/Santiago",
            "America/Nuuk",
        ])
        .prop_map(|z| Some(z.to_owned())),
        1 => Just(Some("/Custom".to_owned())),
    ]
}

fn zones_of(zone: &Option<String>) -> BTreeMap<String, String> {
    match zone.as_deref() {
        Some(z) if z.starts_with('/') => {
            BTreeMap::from([(z.to_owned(), "CET-1CEST,M3.5.0,M10.5.0/3".to_owned())])
        }
        _ => BTreeMap::new(),
    }
}

fn span() -> impl Strategy<Value = Span> {
    prop_oneof![
        1 => Just(Span::new()),
        6 => (0..12i64, 0..4i64).prop_map(|(h, q)| Span::new().hours(h).minutes(q * 15)),
        2 => (1..4i64).prop_map(|d| Span::new().days(d)),
        1 => Just(Span::new().weeks(1)),
        1 => (1..3i64, 1..6i64).prop_map(|(d, h)| Span::new().days(d).hours(h)),
        1 => (24..60i64).prop_map(|h| Span::new().hours(h)),
        1 => (1..3600i64).prop_map(|s| Span::new().seconds(s)),
    ]
}

fn rule() -> impl Strategy<Value = RecurrenceRule> {
    select(vec![
        "FREQ=DAILY;COUNT=10",
        "FREQ=DAILY;INTERVAL=2;UNTIL=20281231T225959Z",
        "FREQ=DAILY",
        "FREQ=WEEKLY;BYDAY=MO,WE,FR",
        "FREQ=WEEKLY;COUNT=8",
        "FREQ=MONTHLY;BYMONTHDAY=-1",
        "FREQ=MONTHLY;BYDAY=2TU;COUNT=6",
        "FREQ=YEARLY",
    ])
    .prop_map(|r| RecurrenceRule(r.to_owned()))
}

fn locations() -> impl Strategy<Value = BTreeMap<String, Location>> {
    prop_oneof![
        3 => Just(BTreeMap::new()),
        4 => (id(), word()).prop_map(|(k, n)| BTreeMap::from([(k, Location::new(n))])),
        1 => prop::collection::btree_map(id(), word().prop_map(Location::new), 2..4),
    ]
}

fn trigger() -> impl Strategy<Value = AlertTrigger> {
    let offset = |offset, relative_to| AlertTrigger::Offset {
        offset,
        relative_to,
    };
    prop_oneof![
        8 => (0..10_080i64).prop_map(move |m| offset(SignedDuration::from_mins(-m), RelativeTo::Start)),
        1 => (1..600i64).prop_map(move |m| offset(SignedDuration::from_mins(m), RelativeTo::Start)),
        1 => (0..600i64).prop_map(move |m| offset(SignedDuration::from_mins(-m), RelativeTo::End)),
        1 => (1..7200i64).prop_map(move |s| offset(SignedDuration::from_secs(-s), RelativeTo::Start)),
        1 => stamp().prop_map(|when| AlertTrigger::Absolute { when }),
    ]
}

fn alerts() -> impl Strategy<Value = BTreeMap<String, Alert>> {
    let alert = (
        trigger(),
        prop_oneof![4 => Just(AlertAction::Display), 1 => Just(AlertAction::Email)],
    )
        .prop_map(|(t, action)| {
            let mut a = Alert::new(t);
            a.action = action;
            a
        })
        .boxed();
    prop_oneof![
        3 => Just(BTreeMap::new()),
        // Keyed by position, as every codec reads them, or by any id.
        3 => prop::collection::vec(alert.clone(), 1..4).prop_map(|v| {
            v.into_iter()
                .enumerate()
                .map(|(i, a)| ((i + 1).to_string(), a))
                .collect()
        }),
        1 => prop::collection::btree_map(id(), alert.clone(), 1..4),
        1 => prop::collection::btree_map(id(), alert, 6..8),
    ]
}

fn participant() -> impl Strategy<Value = Participant> {
    let roles = prop_oneof![
        5 => Just(vec![ParticipantRole::Attendee]),
        2 => Just(vec![ParticipantRole::Attendee, ParticipantRole::Optional]),
        1 => Just(vec![ParticipantRole::Optional]),
        1 => Just(vec![ParticipantRole::Chair]),
        1 => Just(vec![ParticipantRole::Informational]),
        1 => Just(vec![ParticipantRole::Owner, ParticipantRole::Attendee]),
    ];
    let status = select(vec![
        ParticipationStatus::NeedsAction,
        ParticipationStatus::Accepted,
        ParticipationStatus::Declined,
        ParticipationStatus::Tentative,
        ParticipationStatus::Delegated,
    ]);
    (
        prop::option::weighted(0.9, email()),
        prop::option::of(word()),
        roles,
        status,
        any::<bool>(),
    )
        .prop_map(|(email, name, roles, status, expect_reply)| {
            let mut p = Participant::default();
            p.email = email;
            p.name = name;
            p.roles = roles.into_iter().map(|r| (r, true)).collect();
            p.participation_status = status;
            p.expect_reply = expect_reply;
            p
        })
}

fn participants() -> impl Strategy<Value = BTreeMap<String, Participant>> {
    let organizer = (email(), prop::option::of(word()))
        .prop_map(|(email, name)| {
            let mut p = Participant::default();
            p.email = Some(email);
            p.name = name;
            p.roles = BTreeMap::from([(ParticipantRole::Owner, true)]);
            p
        })
        .boxed();
    prop_oneof![
        3 => Just(BTreeMap::new()),
        1 => organizer.clone().prop_map(|o| BTreeMap::from([("organizer".to_owned(), o)])),
        3 => (prop::option::of(organizer), prop::collection::vec((any::<bool>(), id(), participant()), 1..4))
            .prop_map(|(organizer, people)| {
                let mut out = BTreeMap::new();
                let mut seen = BTreeSet::new();
                for (by_email, id, p) in people {
                    // One participant per address.
                    if p.email.as_ref().is_some_and(|e| !seen.insert(e.clone())) {
                        continue;
                    }
                    let key = p.email.clone().filter(|_| by_email).unwrap_or(id);
                    out.insert(key, p);
                }
                if let Some(o) = organizer.filter(|o| o.email.as_ref().is_some_and(|e| !seen.contains(e))) {
                    out.insert("organizer".to_owned(), o);
                }
                out
            }),
    ]
}

/// A change of one occurrence, as an override's patch.
fn occurrence_patch(at: DateTime, people: Vec<String>) -> impl Strategy<Value = PatchObject> {
    let member = prop_oneof![
        text().prop_map(|v| ("title".to_owned(), json!(v))),
        text().prop_map(|v| ("description".to_owned(), json!(v))),
        (0..6i64).prop_map(move |h| {
            let moved = at.checked_add(Span::new().hours(h)).unwrap_or(at);
            ("start".to_owned(), json!(moved))
        }),
        span().prop_map(|d| ("duration".to_owned(), json!(Duration(d)))),
        select(vec!["tentative", "cancelled"]).prop_map(|v| ("status".to_owned(), json!(v))),
        word().prop_map(|v| ("locations".to_owned(), json!({ "1": { "name": v } }))),
        select(vec!["free", "busy"]).prop_map(|v| ("freeBusyStatus".to_owned(), json!(v))),
    ];
    let reply = match people.is_empty() {
        true => Just(None).boxed(),
        false => prop::option::of((
            select(people),
            select(vec!["accepted", "declined", "tentative"]),
        ))
        .boxed(),
    };
    (prop::collection::vec(member, 1..3), reply).prop_map(|(members, reply)| {
        let mut p: PatchObject = members.into_iter().collect();
        if let Some((who, status)) = reply {
            let who = who.replace('~', "~0").replace('/', "~1");
            p.insert(
                format!("participants/{who}/participationStatus"),
                json!(status),
            );
        }
        p
    })
}

/// Overrides of a series starting at `start`: excluded, added and changed
/// occurrences on the days after it.
fn overrides(
    start: DateTime,
    people: Vec<String>,
) -> impl Strategy<Value = BTreeMap<DateTime, PatchObject>> {
    let one = move |day: i64| {
        let at = start.checked_add(Span::new().days(day)).unwrap_or(start);
        let off = at.checked_add(Span::new().hours(3)).unwrap_or(at);
        prop_oneof![
            3 => Just((at, PatchObject::from_iter([("excluded".to_owned(), json!(true))]))),
            1 => Just((off, PatchObject::new())),
            3 => occurrence_patch(at, people.clone()).prop_map(move |p| (at, p)),
        ]
    };
    prop::collection::btree_set(1..9i64, 0..4).prop_flat_map(move |days| {
        days.into_iter()
            .map(&one)
            .collect::<Vec<_>>()
            .prop_map(|v| v.into_iter().collect())
    })
}

/// An event an application may hold.
pub fn event() -> impl Strategy<Value = CalendarEvent> {
    let when = prop_oneof![
        // All-day: floating midnight.
        3 => date().prop_map(|d| (d.to_datetime(Time::midnight()), None, true)),
        8 => (date(), time(), zone()).prop_map(|(d, t, z)| (d.to_datetime(t), z, false)),
        // Shown without time, yet with a time of day or a zone.
        1 => (date(), time(), zone()).prop_map(|(d, t, z)| (d.to_datetime(t), z, true)),
    ];
    let series = prop_oneof![
        3 => Just((Vec::new(), Vec::new(), false)),
        3 => rule().prop_map(|r| (vec![r], Vec::new(), true)),
        1 => (rule(), rule()).prop_map(|(a, b)| (vec![a], vec![b], true)),
        1 => (rule(), rule()).prop_map(|(a, b)| (vec![a, b], Vec::new(), true)),
        // Added occurrences without a rule.
        1 => Just((Vec::new(), Vec::new(), true)),
    ];
    let head = (
        "[a-z0-9]{8}@example\\.com",
        text(),
        prop_oneof![2 => Just(String::new()), 3 => text()],
        locations(),
        when,
        span(),
    );
    let flags = (
        select(vec![
            EventStatus::Confirmed,
            EventStatus::Confirmed,
            EventStatus::Tentative,
            EventStatus::Cancelled,
        ]),
        select(vec![FreeBusyStatus::Busy, FreeBusyStatus::Free]),
        select(vec![
            Privacy::Public,
            Privacy::Public,
            Privacy::Private,
            Privacy::Secret,
        ]),
        prop::bool::weighted(0.15),
        prop::option::of(stamp()),
        prop::option::of(stamp()),
        0..4u32,
    );
    (head, flags, series, participants(), alerts())
        .prop_flat_map(|(head, flags, series, participants, alerts)| {
            let start: DateTime = head.4.0;
            let people = participants.keys().cloned().collect();
            let ov = match series.2 {
                true => overrides(start, people).boxed(),
                false => Just(BTreeMap::new()).boxed(),
            };
            (Just((head, flags, series, participants, alerts)), ov)
        })
        .prop_map(|((head, flags, series, participants, alerts), overrides)| {
            let (uid, title, description, locations, (start, zone, all_day), duration) = head;
            let mut e = CalendarEvent::new(uid, start);
            e.title = title;
            e.description = description;
            e.locations = locations;
            e.time_zones = zones_of(&zone);
            e.time_zone = zone;
            e.show_without_time = all_day;
            e.duration = Duration(duration);
            (e.status, e.free_busy_status, e.privacy) = (flags.0, flags.1, flags.2);
            e.use_default_alerts = flags.3;
            (e.created, e.updated, e.sequence) = (flags.4, flags.5, flags.6);
            e.recurrence_rules = series.0;
            e.excluded_recurrence_rules = series.1;
            e.recurrence_overrides = overrides;
            e.participants = participants;
            e.alerts = alerts;
            e
        })
}

/// A task an application may hold: with or without times, a child of
/// another task, repeating, in any progress.
pub fn task() -> impl Strategy<Value = CalendarTask> {
    let when = prop_oneof![
        2 => Just((None, None, None, false)),
        3 => date().prop_map(|d| (None, Some(d.to_datetime(Time::midnight())), None, true)),
        1 => (date(), 0..5i64).prop_map(|(d, n)| {
            let start = d.to_datetime(Time::midnight());
            (Some(start), start.checked_add(Span::new().days(n)).ok(), None, true)
        }),
        3 => (date(), time(), zone()).prop_map(|(d, t, z)| (None, Some(d.to_datetime(t)), z, false)),
        2 => (date(), time(), 0..72i64, zone()).prop_map(|(d, t, h, z)| {
            let start = d.to_datetime(t);
            (Some(start), start.checked_add(Span::new().hours(h)).ok(), z, false)
        }),
        1 => (date(), time(), zone()).prop_map(|(d, t, z)| (Some(d.to_datetime(t)), None, z, false)),
    ];
    let progress = select(vec![
        TaskProgress::NeedsAction,
        TaskProgress::NeedsAction,
        TaskProgress::Completed,
        TaskProgress::InProcess,
        TaskProgress::Failed,
        TaskProgress::Cancelled,
    ]);
    let head = (
        "[a-z0-9]{8}",
        text(),
        prop_oneof![2 => Just(String::new()), 3 => text()],
        when,
        progress,
        prop::option::weighted(0.3, stamp()),
        prop::option::weighted(0.2, 0..101u8),
    );
    let rest = (
        prop::bool::weighted(0.1),
        prop_oneof![3 => Just(0u8), 1 => 1..10u8],
        prop::option::weighted(0.3, "[a-z0-9]{8}"),
        prop::option::weighted(0.2, rule()),
        alerts(),
        locations(),
        prop::collection::btree_set(word(), 0..3),
        prop::option::weighted(0.2, span()),
        (
            prop::option::of(stamp()),
            prop::option::of(stamp()),
            0..4u32,
        ),
    );
    (head, rest)
        .prop_flat_map(|(head, rest)| {
            let anchor: Option<DateTime> = head.3.0.or(head.3.1);
            let ov = match (anchor, rest.3.is_some()) {
                (Some(at), true) => prop::collection::btree_set(1..9i64, 0..3)
                    .prop_map(move |days| {
                        days.into_iter()
                            .map(|d| {
                                let key = at.checked_add(Span::new().days(d)).unwrap_or(at);
                                (
                                    key,
                                    PatchObject::from_iter([("excluded".to_owned(), json!(true))]),
                                )
                            })
                            .collect()
                    })
                    .boxed(),
                _ => Just(BTreeMap::new()).boxed(),
            };
            (Just((head, rest)), ov)
        })
        .prop_map(|((head, rest), overrides)| {
            let (uid, title, description, (start, due, zone, all_day), progress, done, percent) =
                head;
            let mut t = CalendarTask::new(uid);
            t.title = title;
            t.description = description;
            (t.start, t.due) = (start, due);
            t.time_zones = zones_of(&zone);
            t.time_zone = zone;
            t.show_without_time = all_day;
            t.progress = progress;
            t.progress_updated = done;
            t.percent_complete = percent;
            (t.hidden, t.priority, t.related_to) = (rest.0, rest.1, rest.2);
            // A rule needs a time to repeat from.
            t.recurrence_rules = rest
                .3
                .filter(|_| t.start.or(t.due).is_some())
                .into_iter()
                .collect();
            t.recurrence_overrides = overrides;
            t.alerts = rest.4;
            t.locations = rest.5;
            t.keywords = rest.6;
            t.estimated_duration = rest.7.map(Duration);
            (t.created, t.updated, t.sequence) = rest.8;
            t
        })
}

fn contexts() -> impl Strategy<Value = Vec<String>> {
    prop_oneof![
        3 => Just(Vec::new()),
        2 => Just(vec!["private".to_owned()]),
        2 => Just(vec!["work".to_owned()]),
        1 => Just(vec!["private".to_owned(), "work".to_owned()]),
    ]
}

fn pref() -> impl Strategy<Value = Option<u8>> {
    prop_oneof![4 => Just(None), 2 => Just(Some(1)), 1 => (2..5u8).prop_map(Some)]
}

fn label() -> impl Strategy<Value = Option<String>> {
    prop::option::weighted(0.2, word())
}

fn name() -> impl Strategy<Value = Name> {
    let kind = select(vec![
        NameComponentKind::Title,
        NameComponentKind::Given,
        NameComponentKind::Given2,
        NameComponentKind::Surname,
        NameComponentKind::Surname2,
        NameComponentKind::Credential,
        NameComponentKind::Generation,
    ]);
    (
        prop::collection::vec((kind, word()), 0..5),
        prop::option::weighted(0.8, word()),
    )
        .prop_map(|(parts, full)| {
            let mut n = Name::default();
            n.components = parts
                .into_iter()
                .map(|(k, v)| NameComponent::new(k, v))
                .collect();
            n.full = full;
            n
        })
}

fn partial_date() -> impl Strategy<Value = PartialDate> {
    (prop::option::weighted(0.7, 1900..2026i16), 1..13u8, 1..29u8).prop_map(|(year, m, d)| {
        let mut p = PartialDate::default();
        (p.year, p.month, p.day) = (year, Some(m), Some(d));
        p
    })
}

/// A contact an application may hold.
pub fn contact() -> impl Strategy<Value = ContactCard> {
    let emails =
        prop::collection::vec((email(), contexts(), pref(), label()), 0..4).prop_map(|v| {
            v.into_iter()
                .map(|(a, contexts, pref, label)| {
                    let mut e = EmailAddress::new(a);
                    (e.contexts, e.pref, e.label) = (contexts, pref, label);
                    e
                })
                .collect::<Vec<_>>()
        });
    let features = prop_oneof![
        3 => Just(Vec::new()),
        2 => Just(vec!["cell".to_owned()]),
        1 => Just(vec!["fax".to_owned()]),
        1 => Just(vec!["pager".to_owned()]),
        1 => Just(vec!["voice".to_owned()]),
        1 => Just(vec!["cell".to_owned(), "voice".to_owned()]),
    ];
    let phones = prop::collection::vec(
        ("\\+?[0-9]{3,12}", features, contexts(), pref(), label()),
        0..4,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(|(n, features, contexts, pref, label)| {
                let mut p = Phone::new(n);
                (p.features, p.contexts, p.pref, p.label) = (features, contexts, pref, label);
                p
            })
            .collect::<Vec<_>>()
    });
    let part = || prop::option::weighted(0.6, word());
    let addresses = prop::collection::vec(
        (
            (prop::option::weighted(0.2, word()), part(), part(), part()),
            (part(), part(), contexts(), pref()),
        ),
        0..3,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(
                |((full, street, locality, region), (postcode, country, contexts, pref))| {
                    let mut a = Address::default();
                    (a.full, a.street, a.locality, a.region) = (full, street, locality, region);
                    (a.postcode, a.country, a.contexts, a.pref) =
                        (postcode, country, contexts, pref);
                    a
                },
            )
            .collect::<Vec<_>>()
    });
    let organizations = prop::collection::vec(
        (
            prop::option::weighted(0.8, word()),
            prop::collection::vec(word(), 0..3),
        ),
        0..3,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(|(name, units)| {
                let mut o = Organization::default();
                (o.name, o.units) = (name, units);
                o
            })
            .collect::<Vec<_>>()
    });
    let links = prop::collection::vec(
        ("https://[a-z]{3,8}\\.example/[a-z]{0,6}", pref(), label()),
        0..3,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(|(uri, pref, label)| {
                let mut l = Link::new(uri);
                (l.pref, l.label) = (pref, label);
                l
            })
            .collect::<Vec<_>>()
    });
    let services = prop::collection::vec(
        (
            "xmpp:[a-z]{3,8}@example\\.org",
            prop::option::of(word()),
            pref(),
        ),
        0..2,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(|(uri, service, pref)| {
                let mut s = OnlineService::new(uri);
                (s.service, s.pref) = (service, pref);
                s
            })
            .collect::<Vec<_>>()
    });
    let anniversaries = prop::collection::vec(
        (
            select(vec![
                AnniversaryKind::Birth,
                AnniversaryKind::Birth,
                AnniversaryKind::Death,
                AnniversaryKind::Wedding,
            ]),
            partial_date(),
        ),
        0..3,
    )
    .prop_map(|v| {
        v.into_iter()
            .map(|(k, d)| Anniversary::new(k, d))
            .collect::<Vec<_>>()
    });
    let photos = prop::collection::vec(
        prop_oneof![
            ("https://[a-z]{3,8}\\.example/p\\.jpg", pref())
                .prop_map(|(uri, pref)| Photo::Uri { uri, pref }),
            (1..100_000u64, pref()).prop_map(|(size, pref)| Photo::Embedded {
                size,
                media_type: Some("image/jpeg".to_owned()),
                pref,
            }),
        ],
        0..2,
    );
    let kind = select(vec![
        CardKind::Individual,
        CardKind::Individual,
        CardKind::Individual,
        CardKind::Org,
        CardKind::Location,
    ]);
    (
        (
            "[a-z0-9]{12}",
            kind,
            prop::option::weighted(0.9, name()),
            prop::collection::vec(word(), 0..3),
        ),
        (
            organizations,
            prop::collection::vec(word(), 0..3),
            emails,
            phones,
            addresses,
        ),
        (
            services,
            links,
            prop::collection::vec(text(), 0..3),
            anniversaries,
            photos,
        ),
        prop::option::of(stamp()),
    )
        .prop_map(|(head, lists, more, updated)| {
            let mut c = ContactCard::new(head.0);
            (c.kind, c.name, c.nicknames) = (head.1, head.2, head.3);
            (c.organizations, c.titles, c.emails, c.phones, c.addresses) = lists;
            (
                c.online_services,
                c.links,
                c.notes,
                c.anniversaries,
                c.photos,
            ) = more;
            c.updated = updated;
            c
        })
}

/// `item` as the JSON object the patches of its kind point into.
pub fn object<T: serde::Serialize>(item: &T) -> Map {
    match serde_json::to_value(item) {
        Ok(Value::Object(m)) => m,
        _ => Default::default(),
    }
}

/// The laws `project`, `encode` and `lift` of one codec keep for any
/// document. Patches are built as the delivery worker builds them
/// (`musubi-engine`, `deliver::request`): the diff of two projections
/// without `updated`, which a create carries as its stamp.
pub struct Laws<K: KindWrite, C> {
    /// Makes the body of a create what the provider stores of it (an id the
    /// server assigns); the identity where the body is stored as sent.
    pub stored: fn(Raw) -> Raw,
    /// The part of a document one create carries; the rest follows as an
    /// update of the created object (Google: an occurrence can be changed
    /// only once its series exists). The identity where a create carries all.
    pub first: fn(&K::Canonical) -> K::Canonical,
    kind: std::marker::PhantomData<(K, C)>,
}

const STAMP: &str = "updated";

fn unstamped(mut m: Map) -> Map {
    m.remove(STAMP);
    m
}

fn refused(what: &str, e: &Unsupported) -> TestCaseError {
    TestCaseError::fail(format!("{what} refused: {e} {:?}", e.fields))
}

impl<K: KindWrite, C: CodecWrite<K>> Laws<K, C>
where
    K::Canonical: serde::Serialize + Clone,
{
    /// The laws of codec `C` for kind `K`.
    pub fn new(stored: fn(Raw) -> Raw) -> Self {
        Laws {
            stored,
            first: Clone::clone,
            kind: std::marker::PhantomData,
        }
    }

    fn projected(c: &K::Canonical) -> Map {
        unstamped(object(&C::project(c)))
    }

    fn patch(m: Map) -> Result<K::Patch, TestCaseError> {
        serde_json::from_value(Value::Object(m)).map_err(|e| TestCaseError::fail(e.to_string()))
    }

    /// The stored body of a create of `project(c)`.
    pub fn created(&self, c: &K::Canonical) -> Result<Raw, TestCaseError> {
        let first = Self::projected(&(self.first)(c));
        let mut p = musubi_model::patch::diff(&Map::new(), &first);
        p.insert(STAMP.into(), json!("2026-11-12T10:00:00Z"));
        let raw = C::encode(None, &Self::patch(p)?).map_err(|e| refused("create", &e))?;
        let raw = (self.stored)(raw);
        let rest = musubi_model::patch::diff(&first, &Self::projected(c));
        if rest.is_empty() {
            return Ok(raw);
        }
        C::encode(Some(&raw), &Self::patch(rest)?).map_err(|e| refused("the create's update", &e))
    }

    /// The change from `base` that `raw` reads as, without the stamp.
    fn lifted(base: &K::Canonical, raw: &Raw) -> Result<Map, TestCaseError> {
        let p = C::lift(&C::project(base), raw).map_err(|e| refused("lift", &e))?;
        Ok(unstamped(object(&p)))
    }

    /// `project` is idempotent.
    pub fn idempotent(&self, c: &K::Canonical) -> Result<(), TestCaseError> {
        let once = C::project(c);
        prop_assert_eq!(object(&C::project(&once)), object(&once));
        Ok(())
    }

    /// What `project` keeps of `c`, `encode` writes into a new object, and
    /// an unchanged read of it lifts to no change.
    pub fn create(&self, c: &K::Canonical) -> Result<(), TestCaseError> {
        let raw = self.created(c)?;
        prop_assert_eq!(
            Self::lifted(c, &raw)?,
            Map::new(),
            "the created body reads as project(c)"
        );
        Ok(())
    }

    /// An update from `a` to `b` is written, lifts from `project(a)` to
    /// exactly the change sent, and reads as `project(b)`. Where one write
    /// does not carry all of `b` ([`Laws::first`]), the rest follows as a
    /// second update, under the same law.
    pub fn update(&self, a: &K::Canonical, b: &K::Canonical) -> Result<(), TestCaseError> {
        let mut raw = self.created(a)?;
        let first = (self.first)(b);
        for (from, to) in [(a, &first), (&first, b)] {
            let change = musubi_model::patch::diff(&Self::projected(from), &Self::projected(to));
            if change.is_empty() {
                continue;
            }
            raw = C::encode(Some(&raw), &Self::patch(change.clone())?)
                .map_err(|e| refused("update", &e))?;
            prop_assert_eq!(
                Self::lifted(from, &raw)?,
                change,
                "the update lifts to the change"
            );
            prop_assert_eq!(
                Self::lifted(to, &raw)?,
                Map::new(),
                "the updated body reads as the projection sent"
            );
        }
        Ok(())
    }
}
