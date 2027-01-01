use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use musubi_engine::{CommitSink, Codecs, Config, DecodeFn, Engine, Exception, Exceptions, Providers};
use musubi_model::capability::{
    DeltaSupport, KindCapabilities, Limits, ProviderId, PushSupport, RecurrenceSupport, ZoneSupport,
};
use musubi_model::control::{
    AccountRecord, AccountState, AccountTokens, ChannelRecord, Credentials, JobKind, JobSpec, Lane,
};
use musubi_model::journal::{ChangeOp, ChangeTarget};
use musubi_model::provider::{Access, ChannelId, RemoteCollection};
use musubi_model::store::{CollectionState, Coverage, RangePage, RangeQuery};
use musubi_model::{
    AccountId, CalendarEvent, Change, Codec, CollectionId, CollectionRef, ControlStore, Decoded,
    EntityId, EntityKind, Event, Raw, ReauthReason, RemoteKey, Seq, Storage, StoreError, SyncError,
    TenantId, TenantStore, TimeWindow, TokenVault, ProviderDescriptor,
};
use musubi_store_sqlite::{SqliteControl, SqliteStorage};
use musubi_testkit::{
    canonical_span,
    CanonicalCodec, FakeObject, FakeProvider, ManualClock, MemoryVault, Op, event_object,
};
use secrecy::SecretString;
use serde_json::json;

const TENANT: TenantId = TenantId::from_u128(0x7e);
const ACCOUNT: AccountId = AccountId::from_u128(0xacc);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "musubi-engine-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type TestEngine = Engine<SqliteStorage>;

/// The provider the tests run against. Every case runs twice: once with the
/// fake's default descriptor (`SECOND == false`) and once as another provider
/// with a different id and descriptor, so the engine never branches on the id.
fn provider() -> (ProviderId, FakeProvider) {
    if !SECOND {
        return (ProviderId("fake".into()), FakeProvider::new());
    }
    let id = ProviderId("other".into());
    let events = KindCapabilities::new(
        EntityKind::Event,
        DeltaSupport::SyncToken,
        PushSupport::Webhook,
    );
    let tasks = KindCapabilities::new(EntityKind::Task, DeltaSupport::CtagEtag, PushSupport::None);
    let mut limits = Limits::new(2);
    limits.max_batch = Some(2);
    let mut d = ProviderDescriptor::new(id.clone(), vec![events, tasks], limits);
    d.recurrence = RecurrenceSupport::Full;
    d.zones = vec![ZoneSupport::Iana, ZoneSupport::CustomVtimezone];
    (id, FakeProvider::new().with_descriptor(d))
}

struct H {
    storage: Arc<SqliteStorage>,
    control: Arc<SqliteControl>,
    vault: Arc<MemoryVault>,
    clock: ManualClock,
    fake: FakeProvider,
    provider: ProviderId,
    commits: Arc<Mutex<Vec<Seq>>>,
    config: Config,
    engine: TestEngine,
    /// The tenant's outbox and its one writer, as the applier holds it.
    outbox: Arc<Mutex<musubi_store_sqlite::outbox::Outbox>>,
    _dir: TempDir,
}

fn cal(name: &str) -> CollectionRef {
    CollectionRef(name.into())
}

fn meta(name: &str) -> RemoteCollection {
    let mut c = RemoteCollection::new(cal(name), EntityKind::Event, name, Access::Owner);
    c.primary = name == "cal1";
    c
}

impl H {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(tune: impl FnOnce(&mut Config)) -> Self {
        Self::build(tune, |f| f)
    }

    /// With a tuned config and fake provider.
    fn build(
        tune: impl FnOnce(&mut Config),
        tune_fake: impl FnOnce(FakeProvider) -> FakeProvider,
    ) -> Self {
        let dir = TempDir::new();
        let storage = Arc::new(SqliteStorage::new(&dir.0.join("tenants"), 4).unwrap());
        storage.create_tenant(TENANT).unwrap();
        // `SqliteStorage` keeps tenants in `tenants/` of the directory it is given.
        let outbox = dir.0.join("tenants/tenants").join(TENANT.to_string()).join("outbox.db");
        let outbox = Arc::new(Mutex::new(
            musubi_store_sqlite::outbox::Outbox::open(&outbox).unwrap(),
        ));
        let writer = outbox.clone();
        storage.set_outbox_writer(Arc::new(move |t, step| {
            assert_eq!(t, TENANT);
            writer.lock().unwrap().step(step)
        }));
        let control = Arc::new(SqliteControl::open(&dir.0.join("control.db")).unwrap());
        control.insert_tenant(TENANT).unwrap();
        control
            .upsert_account(&AccountRecord {
                id: ACCOUNT,
                tenant: TENANT,
                provider: provider().0,
                subject: "user@example.test".into(),
                state: AccountState::Connecting,
            })
            .unwrap();
        // The dedup of the job queue compares leases with the wall clock: start there.
        let clock = ManualClock::new(Timestamp::now());
        let vault = Arc::new(MemoryVault::default());
        vault
            .store(
                ACCOUNT,
                &Credentials::OAuth(AccountTokens {
                    refresh: SecretString::from("refresh"),
                    access: SecretString::from("access"),
                    access_until: Timestamp::now() + SignedDuration::from_hours(24 * 365 * 10),
                }),
            )
            .unwrap();
        let (provider, fake) = provider();
        let fake = tune_fake(fake);
        fake.add_collection(meta("cal1"));
        let mut config = Config {
            guard_threshold: 0,
            callback: Some("https://musubi.example.test/push".parse().unwrap()),
            // Comes at an hour given by the collection's random id: only the
            // tests of it (`whole.rs`) turn it on.
            full_read_every: Duration::MAX,
            // A lost wake-up must fail the test, not end within its wait.
            max_sleep: None,
            ..Config::default()
        };
        tune(&mut config);
        let commits = Arc::new(Mutex::new(Vec::new()));
        let mut h = Self {
            engine: engine_for(
                &storage,
                &control,
                vault.clone(),
                &clock,
                Providers::new().with(Arc::new(fake.clone()), Codecs::default()),
                &commits,
                &config,
            ),
            storage,
            control,
            vault,
            clock,
            fake,
            provider,
            commits,
            config,
            outbox,
            _dir: dir,
        };
        h.engine = h.restart();
        h
    }

    /// A new engine over the same stores, as after a process restart.
    fn restart(&self) -> TestEngine {
        self.engine_with::<CanonicalCodec>(self.vault.clone())
    }

    /// A new engine over the same stores with another event codec or vault.
    fn engine_with<C: Codec<Event> + 'static>(&self, vault: Arc<dyn TokenVault>) -> TestEngine {
        self.engine_codecs(
            vault,
            Codecs {
                event: Some(DecodeFn::of::<C>()),
                event_write: Some(musubi_engine::WriteFn::of::<Event, CanonicalCodec>()),
                ..Codecs::default()
            },
        )
    }

    /// A new engine over the same stores with these codecs.
    fn engine_codecs(&self, vault: Arc<dyn TokenVault>, codecs: Codecs) -> TestEngine {
        self.engine_providers(vault, Providers::new().with(Arc::new(self.fake.clone()), codecs))
    }

    /// A new engine over the same stores that serves `providers`.
    fn engine_providers(&self, vault: Arc<dyn TokenVault>, providers: Providers) -> TestEngine {
        engine_for(
            &self.storage,
            &self.control,
            vault,
            &self.clock,
            providers,
            &self.commits,
            &self.config,
        )
    }

    fn put(&self, col: &str, key: &str, validator: &str, ev: &CalendarEvent, master: Option<&str>) {
        let object = event_object(key, validator, ev, master);
        self.fake.put(
            &cal(col),
            FakeObject {
                span: canonical_span(&object.raw),
                object,
            },
        );
    }

    /// A one-hour event `days` from now.
    fn put_at(&self, key: &str, days: i64) {
        let start = self.clock_now() + SignedDuration::from_hours(24 * days);
        self.put("cal1", key, "v1", &single(key, start), None);
    }

    fn clock_now(&self) -> Timestamp {
        musubi_model::provider::Clock::now(&self.clock)
    }

    fn advance(&self, d: Duration) {
        self.clock.advance(SignedDuration::try_from(d).unwrap());
    }

    /// Queues the discovery that a sign-in of the account queues.
    fn connect(&self) {
        let rec = self.control.account(ACCOUNT).unwrap().unwrap();
        self.control.enqueue(&self.engine.discovery(&rec)).unwrap();
    }

    async fn connect_and_sync(&self) {
        self.connect();
        self.engine.run_until_idle().await.unwrap();
    }

    fn store(&self) -> musubi_store_sqlite::SqliteTenant {
        self.storage.open(TENANT).unwrap()
    }

    fn collection(&self, name: &str) -> Option<CollectionState> {
        self.store()
            .collections()
            .unwrap()
            .into_iter()
            .find(|c| c.remote.remote == cal(name))
    }

    fn col(&self, name: &str) -> CollectionId {
        self.collection(name).unwrap().id
    }

    /// Live keys among `keys` in collection `name`.
    fn live(&self, name: &str, keys: &[&str]) -> Vec<String> {
        let keys: Vec<RemoteKey> = keys.iter().map(|k| RemoteKey((*k).into())).collect();
        let mut live: Vec<String> = self
            .store()
            .items_by_remote(self.col(name), &keys)
            .unwrap()
            .into_iter()
            .filter(|i| !i.tombstone)
            .map(|i| i.key.0)
            .collect();
        live.sort();
        live
    }

    fn entity_of(&self, name: &str, key: &str) -> EntityId {
        self.store()
            .items_by_remote(self.col(name), &[RemoteKey(key.into())])
            .unwrap()[0]
            .entity
    }

    fn journal(&self) -> Vec<Change> {
        self.store().changes(Seq(0), 10_000).unwrap().changes
    }

    fn entity_changes(&self, op: ChangeOp) -> Vec<EntityId> {
        self.journal()
            .into_iter()
            .filter(|c| c.op == op)
            .filter_map(|c| match c.target {
                ChangeTarget::Entity(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    /// Queued jobs of `lane` (leased with a zero lease, then released).
    fn jobs(&self, lane: Lane) -> Vec<JobSpec> {
        let far = self.clock_now() + SignedDuration::from_hours(24 * 365 * 100);
        let jobs = self
            .control
            .lease_due(lane, far, 1000, Duration::ZERO)
            .unwrap();
        self.control.release_leases().unwrap();
        jobs.into_iter().map(|j| j.spec).collect()
    }

    /// Due time of the queued sync job of collection `name`.
    fn sync_due(&self, name: &str) -> Option<Timestamp> {
        let id = self.col(name);
        self.jobs(Lane::Sync)
            .into_iter()
            .find(|j| matches!(j.kind, JobKind::Sync { collection, .. } if collection == id))
            .map(|j| j.due)
    }

    /// The stored item of `key` in collection `name`.
    fn item(&self, name: &str, key: &str) -> musubi_model::store::ItemView {
        let store = self.store();
        let id = store
            .items_by_remote(self.col(name), &[RemoteKey(key.into())])
            .unwrap()[0]
            .item;
        store.item(id, Default::default()).unwrap().unwrap()
    }

    fn range(&self, start: Timestamp, end: Timestamp) -> RangePage {
        self.range_of(&[EntityKind::Event], start, end)
    }

    /// Occurrences of `kinds` in `[start, end)`.
    fn range_of(&self, kinds: &[EntityKind], start: Timestamp, end: Timestamp) -> RangePage {
        self.store()
            .range(&RangeQuery {
                window: TimeWindow::new(start, end).unwrap(),
                collections: None,
                kinds: kinds.to_vec(),
                done: None,
                zone: TimeZone::UTC,
                after: None,
                limit: 1000,
                ids_only: false,
            })
            .unwrap()
    }
}

fn engine_for(
    storage: &Arc<SqliteStorage>,
    control: &Arc<SqliteControl>,
    vault: Arc<dyn TokenVault>,
    clock: &ManualClock,
    providers: Providers,
    commits: &Arc<Mutex<Vec<Seq>>>,
    config: &Config,
) -> TestEngine {
    PerThread::install();
    let commits = commits.clone();
    let sink: CommitSink = Arc::new(move |tenant, head| {
        assert_eq!(tenant, TENANT);
        commits.lock().unwrap().push(head);
    });
    Engine::new(
        storage.clone(),
        providers,
        control.clone(),
        vault,
        Arc::new(clock.clone()),
        sink,
        config.clone(),
    )
}

fn ev(v: serde_json::Value) -> CalendarEvent {
    serde_json::from_value(v).unwrap()
}

fn single(uid: &str, start: Timestamp) -> CalendarEvent {
    let local = start.to_zoned(TimeZone::UTC).datetime();
    ev(json!({
        "uid": uid, "start": local.to_string(), "timeZone": "Etc/UTC", "duration": "PT1H"
    }))
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Lets `d` pass in paused time, which moves only while no task and no store
/// call can run on. After it, everything that was going on has ended or waits
/// for a lock, for a held provider call or for a timer later than `d`. Panics
/// on a multi-thread runtime and in a test that already paused its time.
async fn idle_for(d: Duration) {
    tokio::time::pause();
    tokio::time::sleep(d).await;
    tokio::time::resume();
}

/// Longest wait for what must come. A step can cost tens of syncs, so a busy
/// disk decides how long it takes; only a failing test waits this long.
const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until `f` holds, failing after [`PATIENCE`].
async fn until(mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "condition not reached");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

