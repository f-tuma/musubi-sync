//! The adapter contract v0.1 is additive (docs/plan/phase3.md, chapter 6).
//!
//! `V0Provider` and `V0Codec` are written exactly as an adapter was written
//! against v0: no `writer`, no `CodecWrite`. That they compile and read as
//! before proves the write side broke nothing; a method of another trait named
//! `writer` would surface here as E0034. `FakeProvider` shows the v0.1 side.

use std::pin::Pin;
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_core::Stream;
use jiff::Timestamp;
use musubi_model::capability::{DeltaSupport, KindCapabilities, Limits, ProviderId, PushSupport};
use musubi_model::provider::{
    Access, BoxStream, Decoded, Discovery, FetchHint, Pass, RemoteCollection, Start,
};
use musubi_model::remote::{MediaType, RemoteRef};
use musubi_model::write::{ApplyOutcome, Located, WriteBase, WriteOp, WriteRequest};
use musubi_model::{
    AccountCx, AccountId, CalendarEvent, ChangePage, Codec, CollectionRef, Cursor, EntityKind,
    Event, Provider, ProviderDescriptor, Raw, RemoteKey, RemoteObject, SyncError, Validator,
};
use musubi_testkit::{FakeProvider, Op, account_cx, block_on, collect};

/// A read-only adapter as written against contract v0.
struct V0Provider;

/// A codec as written against contract v0.
struct V0Codec;

/// A stream of one page.
struct OnePage(Option<Result<ChangePage, SyncError>>);

impl Stream for OnePage {
    type Item = Result<ChangePage, SyncError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.get_mut().0.take())
    }
}

fn col() -> CollectionRef {
    CollectionRef("cal".into())
}

fn object() -> RemoteObject {
    let mut ev = CalendarEvent::new("u1", jiff::civil::date(2026, 12, 1).at(12, 0, 0, 0));
    ev.title = "Lunch".into();
    let raw = Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(&ev).unwrap(),
    };
    RemoteObject::new(
        RemoteKey("e1".into()),
        EntityKind::Event,
        Validator("1".into()),
        raw,
    )
}

#[async_trait]
impl Provider for V0Provider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new(
            ProviderId("v0".into()),
            vec![KindCapabilities::new(
                EntityKind::Event,
                DeltaSupport::SyncToken,
                PushSupport::None,
            )],
            Limits::new(10),
        )
    }

    async fn discover(&self, _cx: &AccountCx) -> Result<Discovery, SyncError> {
        Ok(Discovery::new(vec![RemoteCollection::new(
            col(),
            EntityKind::Event,
            "Calendar",
            Access::Owner,
        )]))
    }

    fn changes<'a>(
        &'a self,
        _cx: &'a AccountCx,
        _col: &'a CollectionRef,
        _cursor: Option<Cursor>,
        _hint: FetchHint,
    ) -> BoxStream<'a, Result<ChangePage, SyncError>> {
        let mut page = ChangePage::new(Pass::Full, Some(Cursor(b"c1".to_vec())), true);
        page.upserts.push(object());
        Box::pin(OnePage(Some(Ok(page))))
    }

    async fn fetch(
        &self,
        _cx: &AccountCx,
        _refs: &[RemoteRef],
    ) -> Result<Vec<RemoteObject>, SyncError> {
        Ok(vec![object()])
    }
}

impl Codec<Event> for V0Codec {
    const MAPPING_VERSION: u32 = 1;

    fn decode(raw: &Raw) -> Decoded<CalendarEvent> {
        match serde_json::from_slice(&raw.body) {
            Ok(ev) => Decoded::Canonical(ev),
            Err(e) => Decoded::Unsupported {
                reason: e.to_string(),
            },
        }
    }
}

fn cx() -> AccountCx {
    account_cx(AccountId::from_u128(1), Timestamp::UNIX_EPOCH)
}

#[test]
fn v0_adapter_compiles_reads_and_does_not_write() {
    let p = V0Provider;
    let cx = cx();
    assert!(p.writer().is_none());
    let d = block_on(p.discover(&cx)).unwrap();
    assert_eq!(d.collections.len(), 1);
    assert_eq!(d.collections[0].scheduling, None);
    let pages = collect(p.changes(&cx, &col(), None, FetchHint::new(Start::Full)));
    let page = pages.into_iter().next().unwrap().unwrap();
    let Decoded::Canonical(ev) = V0Codec::decode(&page.upserts[0].raw) else {
        panic!("decodes");
    };
    assert_eq!(ev.title, "Lunch");
}

/// The fake writes conditionally and finds a create whose reply was lost.
#[test]
fn fake_provider_writes_through_writer() {
    let fake = FakeProvider::new();
    let w = fake.writer().expect("the fake writes");
    let cx = cx();
    let at = Timestamp::UNIX_EPOCH;
    let body = object().raw;
    let create = WriteRequest::new(
        EntityKind::Event,
        WriteOp::Create {
            collection: col(),
            client_key: RemoteKey("p1".into()),
            body: body.clone(),
        },
        at,
    );
    assert_eq!(block_on(w.locate(&cx, &create)).unwrap(), Located::Absent);
    fake.lose_apply_reply();
    assert_eq!(
        block_on(w.apply(&cx, &create)).unwrap(),
        ApplyOutcome::Uncertain
    );
    let Located::Found(created) = block_on(w.locate(&cx, &create)).unwrap() else {
        panic!("the write took effect");
    };
    assert!(matches!(
        block_on(w.apply(&cx, &create)).unwrap(),
        ApplyOutcome::Conflict { current: Some(_) }
    ));

    let target = RemoteRef {
        collection: col(),
        key: created.key.clone(),
    };
    let update = |validator: &Validator| {
        WriteRequest::new(
            EntityKind::Event,
            WriteOp::Update {
                target: target.clone(),
                base: WriteBase::new(validator.clone()),
                body: body.clone(),
            },
            at,
        )
    };
    let ApplyOutcome::Applied {
        object: Some(updated),
    } = block_on(w.apply(&cx, &update(&created.validator))).unwrap()
    else {
        panic!("applies over the stored validator");
    };
    assert_ne!(updated.validator, created.validator);
    assert_eq!(
        block_on(w.apply(&cx, &update(&created.validator))).unwrap(),
        ApplyOutcome::Conflict {
            current: Some(updated.clone())
        }
    );

    let delete = WriteRequest::new(
        EntityKind::Event,
        WriteOp::Delete {
            target,
            base: WriteBase::new(updated.validator),
        },
        at,
    );
    assert_eq!(
        block_on(w.apply(&cx, &delete)).unwrap(),
        ApplyOutcome::Applied { object: None }
    );
    assert_eq!(
        block_on(w.apply(&cx, &delete)).unwrap(),
        ApplyOutcome::Conflict { current: None }
    );
    assert_eq!(block_on(w.locate(&cx, &delete)).unwrap(), Located::Absent);

    fake.fail(Op::Apply, SyncError::Transient("down".into()));
    assert!(block_on(w.apply(&cx, &delete)).is_err());
    let calls = fake.calls();
    assert_eq!((calls.apply, calls.locate), (7, 3));
}
