//! An account of a provider that has a [`Shape`], and the engine that edits
//! it: accept, the log and the delivery, with the codecs the node has. Only
//! the provider's server is a fake: it keeps the body it is sent.
#![allow(
    dead_code,
    unused_imports,
    reason = "the harness serves the engine's suites too"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the manual clock stands still in `run_until_idle`, so no job comes due again"
)]

use musubi_engine::{Acceptance, WriteFn};
use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::capability::SchedulingMode;
use musubi_model::patch::Map;
use musubi_model::{Contact, RemoteObject, Task, Validator};
use serde_json::Value;

use crate::shapes::Shape;

const SECOND: bool = false;

include!("../../../musubi-engine/tests/cases/harness.rs");
include!("../../../musubi-engine/tests/cases/warnings.rs");
include!("../../../musubi-engine/tests/cases/log.rs");

/// The codecs of the node for a provider (`musubi_syncd::App`).
pub fn codecs(google: bool) -> Codecs {
    match google {
        true => Codecs {
            event: Some(DecodeFn::of::<GoogleCodec>()),
            task: Some(DecodeFn::of::<TasksCodec>()),
            contact: Some(DecodeFn::of::<PeopleCodec>()),
            event_write: Some(WriteFn::of::<Event, GoogleCodec>()),
            task_write: Some(WriteFn::of::<Task, TasksCodec>()),
            contact_write: Some(WriteFn::of::<Contact, PeopleCodec>()),
            exceptions: Some(musubi_syncd::google_exceptions()),
            own_address: Some(musubi_google::own_address),
            excerpt: Some(musubi_google::excerpt),
            ..Codecs::default()
        },
        false => Codecs {
            event: Some(DecodeFn::of::<IcalCodec>()),
            task: Some(DecodeFn::of::<IcalCodec>()),
            contact: Some(DecodeFn::of::<VCardCodec>()),
            event_write: Some(WriteFn::of::<Event, IcalCodec>()),
            task_write: Some(WriteFn::of::<Task, IcalCodec>()),
            contact_write: Some(WriteFn::of::<Contact, VCardCodec>()),
            excerpt: Some(musubi_ical::excerpt),
            ..Codecs::default()
        },
    }
}

/// What the provider has of an edit it took.
pub struct Written {
    /// The entity as accept left it.
    pub want: Value,
    /// The shape as the provider has it.
    pub shape: Shape,
}

pub struct World {
    rt: tokio::runtime::Runtime,
    h: H,
    log: Log,
    /// Named by the account's own address, as a Google calendar is.
    col: String,
    /// The versions the provider had so far.
    version: u32,
}

const KEY: &str = "item";

impl World {
    /// An account of the provider of `s`, with an empty collection for it.
    pub fn new(s: &Shape) -> World {
        World::with(s, codecs(s.provider.starts_with("Google")))
    }

    /// [`World::new`] with codecs of its own.
    pub fn with(s: &Shape, codecs: Codecs) -> World {
        let google = s.provider.starts_with("Google");
        let h = H::build(
            |_| {},
            |f| {
                let kind =
                    KindCapabilities::new(s.kind, DeltaSupport::SyncToken, PushSupport::Webhook);
                let id = ProviderId("fake".into());
                let mut d = ProviderDescriptor::new(id, vec![kind], Limits::new(100));
                // Only Google delivers the invitations of its calendars.
                if google {
                    d.scheduling.mode = SchedulingMode::ProviderSide;
                }
                f.with_descriptor(d)
            },
        );
        let col = s.own().unwrap_or_else(|| "calendar@example.test".into());
        let listed = RemoteCollection::new(cal(&col), s.kind, &*col, Access::Owner);
        h.fake.add_collection(listed);
        let log = Log::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let mut w = World {
            rt,
            h,
            log,
            col,
            version: 0,
        };
        w.h.engine = w.h.engine_codecs(w.h.vault.clone(), codecs);
        w.h.engine.record_log(records(&w.log, &w.h));
        w.rt.block_on(w.h.connect_and_sync());
        w
    }

    /// The body the provider has.
    pub fn remote(&self) -> Option<Raw> {
        let object = self.h.fake.object(&cal(&self.col), &RemoteKey(KEY.into()));
        object.map(|o| o.raw)
    }

    fn document(&self, e: EntityId) -> (u64, Value) {
        let v = stored(&self.h, e);
        let doc = v.canonical.expect("a live entity");
        (v.rev, serde_json::from_str(doc.get()).expect("JSON"))
    }

    /// Makes the provider have `s`, and the entity what it reads of it.
    pub fn has(&mut self, s: &Shape) -> Result<EntityId, String> {
        if self.remote().as_ref() != Some(&s.raw) {
            self.version += 1;
            let object = RemoteObject::new(
                RemoteKey(KEY.into()),
                s.kind,
                Validator(format!("shape-{}", self.version)),
                s.raw.clone(),
            );
            let now = self.h.clock_now();
            let span = Some((now, now + SignedDuration::from_hours(1)));
            let col = cal(&self.col);
            self.h.fake.put(&col, FakeObject { object, span });
            let poll = self.h.config.poll_every_push + Duration::from_secs(1);
            self.h.advance(poll);
            let idle = self.h.engine.run_until_idle();
            self.rt.block_on(idle).map_err(|e| format!("{e:?}"))?;
        }
        let entity = self.h.entity_of(&self.col, KEY);
        let (_, doc) = self.document(entity);
        match doc == Value::Object(s.doc.clone()) {
            true => Ok(entity),
            false => Err(format!("the entity is {doc}")),
        }
    }

    /// Has `edit` of `s` accepted: the mutation, or the fields it is refused
    /// for. `over`: the revision of an accepted edit that is not delivered yet.
    pub fn accept(
        &mut self,
        s: &Shape,
        edit: &Map,
        over: Option<u64>,
    ) -> Result<Result<Acceptance, Vec<String>>, String> {
        let entity = self.has(s)?;
        let p = Proposal {
            entity,
            kind: s.kind,
            op: MutationOp::Update,
            base_rev: over.or(Some(self.document(entity).0)),
            patch: edit.clone(),
        };
        let accept = self.h.engine.accept(TENANT, p, self.log.submit());
        match self.rt.block_on(accept) {
            Ok(accepted) => Ok(Ok(accepted)),
            Err(EngineError::Mutation(
                MutationError::UnsupportedField { fields }
                | MutationError::NotOwnAttendee { fields },
            )) => Ok(Err(fields)),
            Err(e) => Err(format!("not accepted: {e:?}")),
        }
    }

    /// `edit` of `s` from accept to the provider: what it then has, or the
    /// fields accept refuses the edit for. What accept takes and the provider
    /// does not get is an error.
    pub fn edit(&mut self, s: &Shape, edit: &Map) -> Result<Result<Written, Vec<String>>, String> {
        match self.accept(s, edit, None)? {
            Ok(accepted) => self.deliver(s, &accepted).map(Ok),
            Err(fields) => Ok(Err(fields)),
        }
    }

    /// What the provider has once it has all that was accepted of `s`,
    /// `last` the last of it.
    pub fn deliver(&mut self, s: &Shape, last: &Acceptance) -> Result<Written, String> {
        let (states, want) = self.delivered(last)?;
        if states != [DeliveryState::Synced] {
            let why = reason(&self.log, last.pos);
            return Err(format!("accepted, then {states:?}: {why:?}"));
        }
        let raw = self.remote().ok_or("the provider has it no more")?;
        let doc = (s.read)(&raw).ok_or("the written body is not read")?;
        let shape = Shape {
            name: s.name.clone(),
            raw,
            doc,
            ..*s
        };
        Ok(Written { want, shape })
    }

    /// Why the delivery of `last` ended as it did.
    pub fn why(&self, last: &Acceptance) -> Option<String> {
        reason(&self.log, last.pos)
    }

    /// Projects and delivers all that was accepted: the states of the
    /// deliveries of `last`, and the entity as accept left it.
    pub fn delivered(&mut self, last: &Acceptance) -> Result<(Vec<DeliveryState>, Value), String> {
        let entity = self.h.entity_of(&self.col, KEY);
        self.log.apply(&self.h);
        let failed = |e: EngineError| format!("{e:?}");
        let project = self.h.engine.project(TENANT);
        self.rt.block_on(project).map_err(failed)?;
        let (_, want) = self.document(entity);
        let deliver = self.h.engine.deliver(TENANT);
        self.rt.block_on(deliver).map_err(failed)?;
        Ok((states(&self.h, last.pos), want))
    }
}
