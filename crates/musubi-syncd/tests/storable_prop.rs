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
#![expect(
    clippy::disallowed_methods,
    reason = "the manual clock stands still in `run_until_idle`, so no job comes due again"
)]

use std::collections::{BTreeMap, BTreeSet};

use musubi_engine::WriteFn;
use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::capability::SchedulingMode;
use musubi_model::event::PatchObject;
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, KindWrite};
use musubi_model::{Contact, RemoteObject, Task, Validator};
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
include!("storable_prop/target.rs");

/// An entity to edit: made at the provider, or here by an older build that
/// kept what the provider dropped and did not learn what it added; what it
/// is made of; the edits and which members the patch repeats.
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

    /// What the provider would have if `patch` of `before` were written
    /// without what it does not store, and what only it has left alone.
    fn dropping(&self, key: &str, before: &Value, patch: &Members) -> Value {
        let key = RemoteKey(key.to_owned());
        let o = self.h.fake.object(&cal("col"), &key).unwrap();
        let c = self.t.silent::<false>();
        let wf = match self.t.kind {
            EntityKind::Contact => c.contact_write,
            EntityKind::Task => c.task_write,
            _ => c.event_write,
        };
        let patch = beside(before, patch, &self.t.decode(&o.raw));
        let raw = (wf.unwrap().encode)(Some(&o.raw), &patch).unwrap();
        self.t.decode(&raw)
    }

    /// What of the edit from `before` to `after` the provider has not, if it
    /// has `then`; `all` as in [`unmet`].
    fn missing(&self, before: &Value, after: &Value, then: &Value, all: bool) -> Vec<String> {
        let mut out = unmet(before, after, then, all);
        for (list, id) in LISTS {
            if order(list, id, after, then) != order(list, id, then, after) {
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
            EntityKind::Task => json!({ "uid": uid, "title": "t" }),
            _ => json!({ "uid": uid, "title": "t", "start": "2026-12-01T10:00:00",
                         "timeZone": "Etc/UTC", "duration": "PT1H" }),
        };
        c.made.iter().for_each(|e| e.apply(&mut doc));
        if !c.native {
            return self.created(doc).await;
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
        Ok((self.h.entity_of("col", &uid), uid))
    }

    /// `doc` created through an older build at a provider that adds to it.
    async fn created(&mut self, doc: Value) -> Result<(EntityId, String), TestCaseError> {
        let entity = EntityId::from_u128(u128::from(self.n));
        let op = MutationOp::Create {
            collection: self.h.col("col"),
        };
        let p = Proposal {
            entity,
            kind: self.t.kind,
            op,
            base_rev: None,
            patch: doc.as_object().unwrap().clone(),
        };
        self.with(self.t.silent::<true>());
        let accepted = self.h.engine.accept(TENANT, p, self.log.submit()).await;
        if accepted.is_ok() {
            // A new engine sends a create once it has listed the collection.
            self.settle().await;
            self.h.engine.run_until_idle().await.unwrap();
            self.settle().await;
        }
        self.with(self.t.codecs());
        // No such entity, if the edits made no valid one.
        let Ok(m) = accepted else {
            return Err(TestCaseError::reject(format!("{accepted:?}")));
        };
        let d = self.h.store().deliveries_of(m.pos).unwrap().remove(0);
        match (d.state, d.remote_key) {
            (DeliveryState::Synced, Some(key)) => Ok((entity, key.0)),
            (state, _) => {
                let why = reason(&self.log, m.pos);
                Err(TestCaseError::reject(format!("{state:?} {why:?}")))
            }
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
        // a fact of it is then a fact of either.
        let guests = before["participants"].as_object();
        let mails = guests.iter().flat_map(|m| m.values());
        let mails: Vec<String> = mails.map(|p| p["email"].to_string()).collect();
        if mails.iter().collect::<BTreeSet<_>>().len() < mails.len() {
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
            let had = self.remote(&key);
            let what = json!({ "before": before, "patch": sent });
            let acc = match self.h.engine.accept(TENANT, p, self.log.submit()).await {
                Ok(acc) => acc,
                Err(EngineError::Mutation(MutationError::UnsupportedField { fields })) => {
                    self.seen.refused += 1;
                    // A write that drops them says which it would have lost.
                    let then = self.dropping(&key, &before, &sent);
                    let mut lost = self.missing(&before, &after, &then, true);
                    lost.extend(displaced(&had, &after, &then));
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
                            "refused {fields:?}, lost {lost:?}: {what}, had {had}"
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
            let mut lost = self.missing(&before, &after, &then, false);
            // Members of the event follow an edit of another one (a day has no
            // time of day), the roles of a guest do not.
            let gone = displaced(&had, &after, &then).into_iter();
            lost.extend(gone.filter(|l| l.starts_with("participants/")));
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
    // The same cases each time, for a gate does not depend on luck;
    // `PROPTEST_RNG_SEED` asks for others.
    let rng_seed = match PropConfig::default().rng_seed {
        RngSeed::Random => RngSeed::Fixed(5),
        given => given,
    };
    let config = PropConfig {
        cases: 128,
        rng_seed,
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
const TASK: EntityKind = EntityKind::Task;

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

#[test]
fn google_tasks_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: TASK,
            google: true,
        },
        task_edit().boxed(),
    );
}

#[test]
fn icalendar_tasks_get_what_accept_takes() {
    accepted_means_delivered(
        Target {
            kind: TASK,
            google: false,
        },
        task_edit().boxed(),
    );
}

/// Cases random runs once failed on. `check` judges both answers; how many
/// of each there are says that a case is still what it was.
#[test]
fn cases_that_failed_once() {
    let mail = |a: &str| json!({ "address": a });
    let first = || Edit::Add("emails", 0, mail("a@x.test"));
    let owner = json!({ "email": "org@example.test" });
    let guest = |who: &'static str| {
        let guest = json!({ "email": format!("{who}@x.test"), "roles": { "attendee": true } });
        Edit::Put("participants", who, guest)
    };
    let as_role = |role: &str| {
        let roles = json!({ "attendee": true, role: true });
        let guest = json!({ "email": "ann@x.test", "roles": roles });
        Edit::Put("participants", "ann", guest)
    };
    let alert = json!({ "trigger": { "@type": "OffsetTrigger", "offset": "-PT10M", "relativeTo": "start" }, "action": "display" });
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
        // So is another number without the label: it only repeats that it
        // is the first.
        (
            CONTACT,
            true,
            true,
            vec![
                Edit::Add("phones", 0, json!({ "number": "+420111111111" })),
                Edit::Within("phones", 0, "label", json!("boat")),
            ],
            vec![
                Edit::Drop("phones", 0),
                Edit::Add("phones", 0, json!({ "number": "+420222222222", "pref": 1 })),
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
        // The order goes, and the title beside it.
        (
            CONTACT,
            false,
            true,
            vec![first(), Edit::Add("emails", 1, mail("c@x.test"))],
            vec![
                Edit::Move("emails", 0, 1),
                Edit::Set("titles", json!(["Countess"])),
            ],
            (1, 0),
        ),
        // The provider has the second place under the key of the first one,
        // which it never took.
        (
            EVENT,
            false,
            false,
            vec![
                Edit::Put("locations", "location", json!({ "name": "a" })),
                Edit::Put("locations", "b", json!({ "name": "b" })),
            ],
            vec![Edit::Put("locations", "b", json!({ "name": "c" }))],
            (1, 0),
        ),
        // An organizer who is a guest too stays.
        (
            EVENT,
            true,
            true,
            vec![Edit::Put("participants", "org", owner)],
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
                Edit::Put("alerts", "1", alert.clone()),
            ],
            vec![
                Edit::Set("title", json!("a")),
                Edit::Set("useDefaultAlerts", json!(true)),
            ],
            (0, 1),
        ),
        // An alert of its own instead of the default ones.
        (
            EVENT,
            true,
            true,
            vec![],
            vec![
                Edit::Put("alerts", "1", alert.clone()),
                Edit::Set("useDefaultAlerts", json!(false)),
            ],
            (1, 0),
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
        // Who is only informed is no attendee any more, though the provider
        // said so by `optional` alone and the edit repeats it.
        (
            EVENT,
            false,
            false,
            vec![as_role("optional")],
            vec![Edit::Drop("participants", 0), as_role("informational")],
            (0, 1),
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
        // A guest the provider never took goes, beside those only it has.
        (
            EVENT,
            false,
            false,
            vec![guest("ann")],
            vec![Edit::Drop("participants", 0)],
            (1, 0),
        ),
        // The same beside one that stays.
        (
            EVENT,
            false,
            false,
            vec![guest("ann"), guest("bob")],
            vec![Edit::Drop("participants", 1)],
            (1, 0),
        ),
        // A guest the provider has goes, beside the organizer only it has.
        (
            EVENT,
            true,
            false,
            vec![guest("bob"), guest("cat")],
            vec![Edit::Drop("participants", 1)],
            (1, 0),
        ),
        // And the last one.
        (
            EVENT,
            true,
            false,
            vec![guest("bob")],
            vec![Edit::Drop("participants", 0)],
            (1, 0),
        ),
        // And an alert, beside the provider's own.
        (
            EVENT,
            false,
            false,
            vec![Edit::Put("alerts", "2", alert)],
            vec![Edit::Drop("alerts", 0)],
            (1, 0),
        ),
        // A date says that a task is a whole day long: without one it is not.
        (
            TASK,
            false,
            true,
            vec![Edit::Set("due", json!("2026-12-01T00:00:00"))],
            vec![Edit::Set("due", Value::Null)],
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

/// The engine takes the edit, for the write is what the projection says; the
/// provider has another role than the one asked for, and `check` must say so.
#[test]
fn a_role_that_codec_and_projection_both_misname_is_lost() {
    let guest = json!({ "email": "ann@x.test", "roles": { "attendee": true } });
    let c = Case {
        native: true,
        made: vec![],
        edits: vec![Edit::Put("participants", "ann", guest)],
        repeat: 0,
    };
    let t = Target {
        kind: EVENT,
        google: false,
    };
    let rt = runtime();
    let mut run = rt.block_on(Run::start(t));
    rt.block_on(run.check(&c)).unwrap();
    assert_eq!(run.seen.accepted, 1);

    run.with(Codecs {
        event_write: Some(misnames_attendees()),
        ..t.codecs()
    });
    let e = rt.block_on(run.check(&c)).unwrap_err().to_string();
    let lost = r#"lost ["participants/\"ann@x.test\"/roles/attendee: None, not Some(\"true\")"#;
    assert!(e.contains(lost), "{e}");
}
