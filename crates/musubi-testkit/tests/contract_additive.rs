//! The adapter contract v0.1 is additive (docs/plan/phase3.md, chapter 6).
//!
//! `V0Provider` and `V0Codec` are written exactly as an adapter is written
//! against v0: no `writer`, no `CodecWrite`. They compile and read, and so do
//! the unchanged read-only adapters `musubi-google` and `musubi-dav`, which is
//! the proof that the write side requires nothing of a v0 adapter.
//! `FakeProvider` shows the v0.1 side.

use std::pin::Pin;
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_core::Stream;
use jiff::Timestamp;
use musubi_model::capability::ConditionalWrite;
use musubi_model::capability::{DeltaSupport, KindCapabilities, Limits, ProviderId, PushSupport};
use musubi_model::provider::{
    Access, BoxStream, Decoded, Discovery, FetchHint, Pass, RemoteCollection, Start,
};
use musubi_model::remote::{MediaType, RemoteRef};
use musubi_model::time::TimeWindow;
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

/// The fake writes conditionally, finds a create whose reply was lost, and
/// reads back what it wrote.
#[test]
fn fake_provider_writes_through_writer() {
    let fake = FakeProvider::new();
    let w = fake.writer().expect("the fake writes");
    let caps = &fake.descriptor().kinds[0];
    assert!(caps.write && caps.client_id.is_some());
    assert_eq!(caps.conditional_update, ConditionalWrite::StrongValidator);
    let cx = cx();
    let at = Timestamp::UNIX_EPOCH;
    let body = object().raw;
    let create = WriteRequest::new(
        EntityKind::Event,
        WriteOp::create(col(), RemoteKey("p1".into()), body.clone()),
        at,
    );
    assert!(matches!(
        block_on(w.apply(&cx, &create)),
        Err(SyncError::Rediscover)
    ));
    fake.add_collection(RemoteCollection::new(
        col(),
        EntityKind::Event,
        "Calendar",
        Access::Owner,
    ));
    assert_eq!(block_on(w.locate(&cx, &create)).unwrap(), Located::Absent);
    fake.lose_apply_reply();
    assert_eq!(
        block_on(w.apply(&cx, &create)).unwrap(),
        ApplyOutcome::Uncertain
    );
    let Located::Found {
        object: created, ..
    } = block_on(w.locate(&cx, &create)).unwrap()
    else {
        panic!("the write took effect");
    };
    assert_eq!(
        block_on(w.apply(&cx, &create)).unwrap(),
        ApplyOutcome::key_taken(Some(created.clone()))
    );
    let window = TimeWindow::new(
        "2026-12-01T00:00:00Z".parse().unwrap(),
        "2026-12-02T00:00:00Z".parse().unwrap(),
    )
    .unwrap();
    let pages = collect(fake.changes(&cx, &col(), None, FetchHint::new(Start::Window(window))));
    assert_eq!(pages[0].as_ref().unwrap().upserts, vec![created.clone()]);

    let target = RemoteRef {
        collection: col(),
        key: created.key.clone(),
    };
    let update = |validator: &Validator| {
        WriteRequest::new(
            EntityKind::Event,
            WriteOp::update(
                target.clone(),
                WriteBase::new(validator.clone(), Some(created.raw.clone())),
                body.clone(),
            ),
            at,
        )
    };
    let ApplyOutcome::Applied {
        object: Some(updated),
        ..
    } = block_on(w.apply(&cx, &update(&created.validator))).unwrap()
    else {
        panic!("applies over the stored validator");
    };
    assert_ne!(updated.validator, created.validator);
    assert_eq!(
        block_on(w.apply(&cx, &update(&created.validator))).unwrap(),
        ApplyOutcome::conflict(Some(updated.clone()))
    );

    let delete = WriteRequest::new(
        EntityKind::Event,
        WriteOp::delete(target.clone(), WriteBase::new(updated.validator, None)),
        at,
    );
    assert_eq!(
        block_on(w.apply(&cx, &delete)).unwrap(),
        ApplyOutcome::deleted()
    );
    assert_eq!(
        block_on(w.apply(&cx, &delete)).unwrap(),
        ApplyOutcome::conflict(None)
    );
    assert_eq!(block_on(w.locate(&cx, &delete)).unwrap(), Located::Absent);

    fake.script_locate(Located::NotVisibleYet);
    fake.script_locate(Located::ambiguous(vec![target]));
    assert_eq!(
        block_on(w.locate(&cx, &create)).unwrap(),
        Located::NotVisibleYet
    );
    assert!(matches!(
        block_on(w.locate(&cx, &create)).unwrap(),
        Located::Ambiguous { .. }
    ));
    assert_eq!(block_on(w.locate(&cx, &create)).unwrap(), Located::Absent);

    fake.fail(Op::Apply, SyncError::Transient("down".into()));
    assert!(block_on(w.apply(&cx, &delete)).is_err());
    let calls = fake.calls();
    assert_eq!((calls.apply, calls.locate), (8, 6));
}
