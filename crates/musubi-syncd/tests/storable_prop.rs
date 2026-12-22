//! For random entities and edits over the real codecs (docs/plan/phase3.md
//! 5.4): what accept takes, the provider then has, and an edit that changes
//! nothing is never refused, nor is one the provider would have taken whole.
//!
//! The engine runs in this process, on the harness of its own suites: it may
//! not depend on a codec, not even there.
#![allow(
    dead_code,
    unused_imports,
    reason = "the harness serves the engine's suites too"
)]

use std::collections::{BTreeMap, BTreeSet};

use musubi_engine::WriteFn;
use musubi_google::{GoogleCodec, PeopleCodec};
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::capability::SchedulingMode;
use musubi_model::event::PatchObject;
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, KindWrite};
use musubi_model::{Contact, RemoteObject, Validator};
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, any};
use proptest::test_runner::{Config as PropConfig, RngSeed, TestCaseError, TestRunner};
use proptest::{option, prop_oneof};
use serde_json::Value;

const SECOND: bool = false;

include!("../../musubi-engine/tests/cases/harness.rs");
include!("../../musubi-engine/tests/cases/warnings.rs");
include!("../../musubi-engine/tests/cases/log.rs");
include!("storable_prop/edits.rs");

/// One provider's codec of one kind.
#[derive(Clone, Copy)]
struct Target {
    kind: EntityKind,
    google: bool,
}

impl Target {
    fn codecs(self) -> Codecs {
        // The account is one of the guests: only its own reply can change.
        let mut c = Codecs {
            own_address: Some(|_| Some("ann@x.test".into())),
            ..Codecs::default()
        };
        (c.event, c.contact) = match self.google {
            true => (
                Some(DecodeFn::of::<GoogleCodec>()),
                Some(DecodeFn::of::<PeopleCodec>()),
            ),
            false => (
                Some(DecodeFn::of::<IcalCodec>()),
                Some(DecodeFn::of::<VCardCodec>()),
            ),
        };
        (c.event_write, c.contact_write) = match self.google {
            true => (
                Some(WriteFn::of::<Event, GoogleCodec>()),
                Some(WriteFn::of::<Contact, PeopleCodec>()),
            ),
            false => (
                Some(WriteFn::of::<Event, IcalCodec>()),
                Some(WriteFn::of::<Contact, VCardCodec>()),
            ),
        };
        c
    }

    /// The same as an older build had them: they drop without a word what
    /// the provider does not store.
    fn silent(self) -> Codecs {
        let mut c = self.codecs();
        (c.event_write, c.contact_write) = match self.google {
            true => (
                Some(silent::<Event, GoogleCodec>()),
                Some(silent::<Contact, PeopleCodec>()),
            ),
            false => (
                Some(silent::<Event, IcalCodec>()),
                Some(silent::<Contact, VCardCodec>()),
            ),
        };
        c
    }

    fn decode(self, raw: &Raw) -> Value {
        match (self.kind, self.google) {
            (EntityKind::Contact, true) => decoded::<Contact, PeopleCodec>(raw),
            (EntityKind::Contact, _) => decoded::<Contact, VCardCodec>(raw),
            (_, true) => decoded::<Event, GoogleCodec>(raw),
            (_, false) => decoded::<Event, IcalCodec>(raw),
        }
    }

    /// The provider's object for `doc`, as a person made it there.
    fn native(self, doc: &Value) -> Raw {
        let list = |k: &str| doc[k].as_array().cloned().unwrap_or_default();
        let (media_type, body) = match (self.kind, self.google) {
            (EntityKind::Contact, true) => {
                // The first entry of each list is the primary one.
                let entries = |k: &str, v: &str| -> Vec<Value> {
                    let of = |(i, e): (usize, &Value)| json!({ "value": e[v], "type": e["label"], "metadata": { "primary": i == 0 } });
                    list(k).iter().enumerate().map(of).collect()
                };
                let person = json!({
                    "resourceName": format!("people/{}", doc["uid"].as_str().unwrap()),
                    "names": [{ "displayName": "Ada", "givenName": "Ada" }],
                    "emailAddresses": entries("emails", "address"),
                    "phoneNumbers": entries("phones", "number"),
                });
                (MediaType::Json, person.to_string())
            }
            (EntityKind::Contact, _) => {
                let mut s = format!(
                    "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{}\r\nFN:Ada\r\n",
                    doc["uid"].as_str().unwrap()
                );
                for (k, name, v) in [("emails", "EMAIL", "address"), ("phones", "TEL", "number")] {
                    for (i, e) in list(k).iter().enumerate() {
                        let pref = if i == 0 { ";PREF=1" } else { "" };
                        s += &format!("{name}{pref}:{}\r\n", e[v].as_str().unwrap());
                    }
                }
                (MediaType::VCard, s + "END:VCARD\r\n")
            }
            (_, true) => {
                let guests = doc["participants"].as_object().cloned().unwrap_or_default();
                let guests: Vec<Value> = guests
                    .values()
                    .map(|p| json!({ "email": p["email"] }))
                    .collect();
                let event = json!({
                    "id": doc["uid"], "iCalUID": doc["uid"], "summary": doc["title"],
                    "start": { "dateTime": "2026-12-01T10:00:00Z", "timeZone": "Etc/UTC" },
                    "end": { "dateTime": "2026-12-01T11:00:00Z", "timeZone": "Etc/UTC" },
                    "sequence": 2, "created": "2026-01-01T00:00:00Z",
                    "organizer": { "email": "org@example.test" }, "attendees": guests,
                    "reminders": { "useDefault": true },
                });
                (MediaType::Json, event.to_string())
            }
            (_, false) => {
                let s = format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:{}\r\n\
                     DTSTAMP:20260101T000000Z\r\nDTSTART:20261201T100000Z\r\nDURATION:PT1H\r\n\
                     SUMMARY:{}\r\nLOCATION:Room\r\nX-OTHER:kept\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                    doc["uid"].as_str().unwrap(),
                    doc["title"].as_str().unwrap()
                );
                (MediaType::Calendar, s)
            }
        };
        Raw {
            media_type,
            body: body.into_bytes(),
        }
    }
}

fn silent<K: KindWrite, C: CodecWrite<K>>() -> WriteFn
where
    K::Canonical: serde::Serialize + std::fmt::Debug,
{
    WriteFn {
        encode: |base, patch| {
            let codec = WriteFn::of::<K, C>();
            let kept = |doc: &Value| match (codec.project)(doc) {
                Some(Value::Object(m)) => m,
                _ => panic!("the document does not project: {doc}"),
            };
            let old = decoded::<K, C>(base.expect("an update"));
            let mut new = old.clone();
            musubi_model::patch::apply(&mut new, patch)?;
            let mut written = PatchObject::new();
            for (k, v) in musubi_model::patch::diff(&kept(&old), &kept(&new)) {
                let mut with = written.clone();
                with.insert(k, v);
                if (codec.encode)(base, &with).is_ok() {
                    written = with;
                }
            }
            (codec.encode)(base, &written)
        },
        project: |v| Some(v.clone()),
    }
}

fn decoded<K: KindWrite, C: Codec<K>>(raw: &Raw) -> Value
where
    K::Canonical: serde::Serialize + std::fmt::Debug,
{
    match C::decode(raw) {
        Decoded::Canonical(c) => serde_json::to_value(c).unwrap(),
        d => panic!("the provider's copy does not decode: {d:?}"),
    }
}

/// An entity to edit: made at the provider, or by an older build that kept
/// what the provider dropped; what it is made of; the edits and which
/// members the patch repeats.
#[derive(Debug, Clone)]
struct Case {
    native: bool,
    made: Vec<Edit>,
    edits: Vec<Edit>,
    repeat: u32,
}

/// What a run saw, so that a run that proves nothing fails.
#[derive(Debug, Default)]
struct Seen {
    accepted: u32,
    refused: u32,
    unchanged: u32,
    lost_before: u32,
}

type Members = serde_json::Map<String, Value>;

/// The members of `after` that `before` has not so.
fn changes(before: &Value, after: &Value) -> Members {
    let (b, a) = (before.as_object().unwrap(), after.as_object().unwrap());
    let gone = b
        .keys()
        .filter(|k| !a.contains_key(*k))
        .map(|k| (k.clone(), Value::Null));
    let new = a.iter().filter(|(k, v)| b.get(*k) != Some(*v));
    gone.chain(new.map(|(k, v)| (k.clone(), v.clone())))
        .collect()
}

struct Run {
    h: H,
    log: Log,
    t: Target,
    n: u32,
    seen: Seen,
}

impl Run {
    async fn start(t: Target) -> Run {
        let h = H::build(
            |_| {},
            |f| {
                let d =
                    KindCapabilities::new(t.kind, DeltaSupport::SyncToken, PushSupport::Webhook);
                let id = ProviderId("fake".into());
                let mut d = ProviderDescriptor::new(id, vec![d], Limits::new(100));
                // Or no event could get a guest.
                d.scheduling.mode = SchedulingMode::ProviderSide;
                f.with_descriptor(d)
            },
        );
        h.fake.add_collection(RemoteCollection::new(
            cal("col"),
            t.kind,
            "col",
            Access::Owner,
        ));
        let log = Log::default();
        let mut r = Run {
            h,
            log,
            t,
            n: 0,
            seen: Seen::default(),
        };
        r.with(t.codecs());
        r.h.connect_and_sync().await;
        r
    }

    fn with(&mut self, codecs: Codecs) {
        self.h.engine = self.h.engine_codecs(self.h.vault.clone(), codecs);
        self.h.engine.record_log(records(&self.log, &self.h));
    }

    fn doc(&self, e: EntityId) -> (u64, Value) {
        let v = stored(&self.h, e);
        (
            v.rev,
            serde_json::from_str(v.canonical.unwrap().get()).unwrap(),
        )
    }

    fn remote(&self, key: &str) -> Value {
        let o = self
            .h
            .fake
            .object(&cal("col"), &RemoteKey(key.to_owned()))
            .unwrap();
        self.t.decode(&o.raw)
    }

    /// What the provider would have if `patch` were written without what it
    /// does not store.
    fn dropping(&self, key: &str, patch: &Members) -> Value {
        let key = RemoteKey(key.to_owned());
        let o = self.h.fake.object(&cal("col"), &key).unwrap();
        let c = self.t.silent();
        let wf = match self.t.kind {
            EntityKind::Contact => c.contact_write,
            _ => c.event_write,
        };
        let raw = (wf.unwrap().encode)(Some(&o.raw), patch).unwrap();
        self.t.decode(&raw)
    }

    /// What of the edit from `before` to `after` the provider has not, if it
    /// has `then`.
    fn missing(&self, before: &Value, after: &Value, then: &Value, ordered: bool) -> Vec<String> {
        let mut out = unmet(before, after, then);
        for (list, id) in LISTS {
            if ordered && order(list, id, after, then) != order(list, id, then, after) {
                out.push(format!("{list}: the order"));
            }
        }
        out
    }

    /// The entity `c` starts from and its key at the provider.
    async fn seed(&mut self, c: &Case) -> Result<(EntityId, String), TestCaseError> {
        self.n += 1;
        let uid = format!("u{}", self.n);
        let mut doc = match self.t.kind {
            EntityKind::Contact => json!({ "uid": uid, "name": { "full": "Ada" } }),
            _ => json!({ "uid": uid, "title": "t", "start": "2026-12-01T10:00:00",
                         "timeZone": "Etc/UTC", "duration": "PT1H" }),
        };
        if c.native {
            c.made.iter().for_each(|e| e.apply(&mut doc));
        }
        let raw = self.t.native(&doc);
        let object = RemoteObject::new(
            RemoteKey(uid.clone()),
            self.t.kind,
            Validator("v1".into()),
            raw,
        );
        let at: Timestamp = "2026-12-01T10:00:00Z".parse().unwrap();
        let span = Some((at, at + SignedDuration::from_hours(1)));
        self.h.fake.put(&cal("col"), FakeObject { object, span });
        self.h
            .advance(self.h.config.poll_every_push + Duration::from_secs(1));
        self.h.engine.run_until_idle().await.unwrap();
        let e = self.h.entity_of("col", &uid);
        if c.native {
            return Ok((e, uid));
        }
        let (rev, before) = self.doc(e);
        let mut after = before.clone();
        c.made.iter().for_each(|e| e.apply(&mut after));
        let p = self.update(e, rev, changes(&before, &after));
        self.with(self.t.silent());
        let accepted = self.h.engine.accept(TENANT, p, self.log.submit()).await;
        self.settle().await;
        self.with(self.t.codecs());
        // No such entity, if the edits made no valid one.
        match (accepted, delivery(&self.h, e)) {
            (Ok(_), Delivery::Synced) => Ok((e, uid)),
            (r, d) => Err(TestCaseError::reject(format!("{r:?}, {d:?}"))),
        }
    }

    fn update(&self, entity: EntityId, rev: u64, patch: Members) -> Proposal {
        let op = MutationOp::Update;
        Proposal {
            entity,
            kind: self.t.kind,
            op,
            base_rev: Some(rev),
            patch,
        }
    }

    async fn settle(&self) {
        self.log.apply(&self.h);
        self.h.engine.project(TENANT).await.unwrap();
        self.h.engine.deliver(TENANT).await.unwrap();
    }

    async fn check(&mut self, c: &Case) -> Result<(), TestCaseError> {
        let (e, key) = self.seed(c).await?;
        let (rev, before) = self.doc(e);
        // The older build can leave a guest under our key and the provider's:
        // a fact of it is then a fact of either. Or it took one from the
        // entity that the provider still has: which guest the next edit
        // removes nobody can say then, and a refusal is right.
        let mails = |doc: &Value| -> Vec<String> {
            let guests = doc["participants"].as_object();
            let all = guests.iter().flat_map(|m| m.values());
            all.map(|p| p["email"].to_string()).collect()
        };
        let (ours, theirs) = (mails(&before), mails(&self.remote(&key)));
        let known: BTreeSet<&String> = ours.iter().collect();
        if known.len() < ours.len() || !theirs.iter().all(|m| known.contains(m)) {
            return Err(TestCaseError::reject("which guest is which nobody can say"));
        }
        self.seen.lost_before += u32::from(told(&before) != told(&self.remote(&key)));
        // First the same again, then the edits.
        for edits in [&[][..], &c.edits] {
            let mut after = before.clone();
            edits.iter().for_each(|e| e.apply(&mut after));
            let mut sent = changes(&before, &after);
            let changed: BTreeSet<String> = sent.keys().cloned().collect();
            let bit = |i: usize| c.repeat >> (i % 32) & 1 == 1;
            for (i, (k, v)) in after.as_object().unwrap().iter().enumerate() {
                if edits.is_empty() || bit(i) {
                    sent.insert(k.clone(), v.clone());
                }
            }
            let rev = if edits.is_empty() { rev } else { self.doc(e).0 };
            let p = self.update(e, rev, sent.clone());
            let what = json!({ "before": before, "patch": sent });
            let acc = match self.h.engine.accept(TENANT, p, self.log.submit()).await {
                Ok(acc) => acc,
                Err(EngineError::Mutation(MutationError::UnsupportedField { fields })) => {
                    self.seen.refused += 1;
                    // A write that drops them says which it would have lost.
                    let then = self.dropping(&key, &sent);
                    let lost = self.missing(&before, &after, &then, true);
                    let real = |f: &String| {
                        let member = f.split('/').next().unwrap();
                        // Google has either alerts or the default ones: of
                        // two edits that say both, one is lost.
                        let same = |l: &String| {
                            l.starts_with(member)
                                || (member == "alerts" && l.starts_with("useDefaultAlerts"))
                        };
                        changed.contains(member) && lost.iter().any(same)
                    };
                    if fields.is_empty() || !fields.iter().all(real) {
                        return Err(TestCaseError::fail(format!(
                            "refused {fields:?}, lost {lost:?}: {what}, had {}",
                            self.remote(&key)
                        )));
                    }
                    continue;
                }
                Err(e) => return Err(TestCaseError::fail(format!("{e:?}: {what}"))),
            };
            self.settle().await;
            let (state, why) = (states(&self.h, acc.pos), reason(&self.log, acc.pos));
            if state != [DeliveryState::Synced] {
                return Err(TestCaseError::fail(format!(
                    "accepted, {state:?} {why:?}: {what}"
                )));
            }
            let then = self.remote(&key);
            // Which entry of a vCard comes first its `PREF` says, not the
            // order of its lines (RFC 6350, 5.3).
            let ordered = self.t.kind != EntityKind::Contact || self.t.google;
            let lost = self.missing(&before, &after, &then, ordered);
            if !lost.is_empty() {
                return Err(TestCaseError::fail(format!(
                    "lost {lost:?}: {what}, got {then}"
                )));
            }
            match before == after {
                true => self.seen.unchanged += 1,
                false => self.seen.accepted += 1,
            }
        }
        Ok(())
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn accepted_means_delivered(t: Target, edit: impl Strategy<Value = Edit> + Clone + 'static) {
    let rt = runtime();
    let run = std::cell::RefCell::new(rt.block_on(Run::start(t)));
    let case = (
        any::<bool>(),
        vec(edit.clone(), 0..6),
        vec(edit, 1..4),
        any::<u32>(),
    )
        .prop_map(|(native, made, edits, repeat)| Case {
            native,
            made,
            edits,
            repeat,
        });
    let config = PropConfig {
        cases: 128,
        // The same cases each time: a gate does not depend on luck.
        rng_seed: RngSeed::Fixed(5),
        failure_persistence: None,
        ..PropConfig::default()
    };
    let r = TestRunner::new(config).run(&case, |c| rt.block_on(run.borrow_mut().check(&c)));
    if let Err(e) = r {
        panic!("{e}");
    }
    let s = &run.borrow().seen;
    println!("{s:?}");
    let enough = s.accepted > 20 && s.refused > 5 && s.unchanged > 100 && s.lost_before > 5;
    assert!(enough, "the cases prove nothing: {s:?}");
}

const CONTACT: EntityKind = EntityKind::Contact;
const EVENT: EntityKind = EntityKind::Event;

#[test]
fn google_contacts_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: CONTACT,
            google: true,
        },
        contact_edit().boxed(),
    );
}

#[test]
fn vcards_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: CONTACT,
            google: false,
        },
        contact_edit().boxed(),
    );
}

#[test]
fn google_events_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: EVENT,
            google: true,
        },
        event_edit().boxed(),
    );
}

#[test]
fn icalendar_events_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: EVENT,
            google: false,
        },
        event_edit().boxed(),
    );
}

/// Cases random runs once failed on. `check` judges both answers; how many
/// of each there are says that a case is still what it was.
#[test]
fn cases_that_failed_once() {
    let mail = |a: &str| json!({ "address": a });
    let first = || Edit::Add("emails", 0, mail("a@x.test"));
    let owner = json!({ "attendee": true, "owner": true });
    let alert =
        json!({ "trigger": { "@type": "OffsetTrigger", "offset": "-PT10M" }, "action": "display" });
    let lost = json!({ "address": "a@x.test", "label": "boat", "pref": 1 });
    let cases = [
        // Another address in the place of the primary one is another item.
        (
            CONTACT,
            true,
            true,
            vec![first()],
            vec![
                Edit::Drop("emails", 0),
                Edit::Add("emails", 0, mail("b@x.test")),
            ],
            (1, 0),
        ),
        // Less of an item the provider never took.
        (
            CONTACT,
            false,
            false,
            vec![Edit::Add("emails", 0, lost)],
            vec![Edit::Within("emails", 0, "pref", Value::Null)],
            (1, 0),
        ),
        // The order is refused, and not the title in its place.
        (
            CONTACT,
            false,
            true,
            vec![first(), Edit::Add("emails", 1, mail("c@x.test"))],
            vec![
                Edit::Move("emails", 0, 1),
                Edit::Set("titles", json!(["Countess"])),
            ],
            (0, 1),
        ),
        // An organizer who is a guest too stays.
        (
            EVENT,
            true,
            false,
            vec![Edit::Within("participants", 0, "roles", owner)],
            vec![Edit::Drop("participants", 0)],
            (0, 1),
        ),
        // Own alerts refuse the default ones, not the title beside them.
        (
            EVENT,
            true,
            false,
            vec![
                Edit::Set("useDefaultAlerts", json!(false)),
                Edit::Put("alerts", "1", alert),
            ],
            vec![
                Edit::Set("title", json!("a")),
                Edit::Set("useDefaultAlerts", json!(true)),
            ],
            (0, 1),
        ),
        // One member of a guest.
        (
            EVENT,
            true,
            true,
            vec![Edit::Put(
                "participants",
                "ann",
                json!({ "email": "ann@x.test" }),
            )],
            vec![Edit::Within(
                "participants",
                0,
                "roles",
                json!({ "attendee": true, "optional": true }),
            )],
            (1, 0),
        ),
        // The own reply.
        (
            EVENT,
            true,
            true,
            vec![Edit::Put(
                "participants",
                "ann",
                json!({ "email": "ann@x.test" }),
            )],
            vec![Edit::Reply("accepted")],
            (1, 0),
        ),
    ];
    let rt = runtime();
    for (i, (kind, google, native, made, edits, answers)) in cases.into_iter().enumerate() {
        let c = Case {
            native,
            made,
            edits,
            repeat: 0,
        };
        let mut run = rt.block_on(Run::start(Target { kind, google }));
        rt.block_on(run.check(&c))
            .unwrap_or_else(|e| panic!("case {i}: {e}"));
        let seen = (run.seen.accepted, run.seen.refused);
        assert_eq!(seen, answers, "case {i}");
    }
}
