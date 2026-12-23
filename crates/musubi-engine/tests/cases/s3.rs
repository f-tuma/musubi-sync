// Retries of a failing provider, the log of an outage, and edits of the echo
// of our own create (docs/plan/phase3.md 5.2). Uses the accept log of `k3.rs`
// and the delivering engine of `k7.rs`.

/// The WARN messages logged on this thread while the guard lives.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

thread_local! {
    /// Where this thread's warnings go.
    static CAPTURING: std::cell::RefCell<Option<Warnings>> = const { std::cell::RefCell::new(None) };
}

/// Ends the capture.
struct Capture;

impl Drop for Capture {
    fn drop(&mut self) {
        CAPTURING.set(None);
    }
}

impl Warnings {
    fn capture() -> (Self, Capture) {
        PerThread::install();
        let w = Self::default();
        CAPTURING.set(Some(w.clone()));
        (w, Capture)
    }

    /// (outages started, outages ended).
    fn outages(&self) -> (usize, usize) {
        let l = self.0.lock().unwrap();
        let n = |s: &str| l.iter().filter(|m| m.contains(s)).count();
        (n("deliveries of the account fail in passing"), n("no delivery of the account fails"))
    }
}

/// The subscriber of the whole test binary: hands each warning to the
/// capture of the thread that logs it.
///
/// tracing asks once, on the thread that reaches a log statement first,
/// whether anybody wants it, and keeps the answer for the process. With a
/// subscriber per thread (`set_default`) that thread may be another test's
/// that has none, and the statement stays silent for all. This one is global
/// and [`engine_for`] installs it before any engine exists.
struct PerThread;

impl PerThread {
    fn install() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::subscriber::set_global_default(PerThread).unwrap());
    }
}

struct Message<'a>(&'a mut String);

impl tracing::field::Visit for Message<'_> {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            *self.0 = format!("{v:?}");
        }
    }
}

impl tracing::Subscriber for PerThread {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        *m.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        CAPTURING.with_borrow(|c| {
            if let Some(w) = c {
                let mut m = String::new();
                e.record(&mut Message(&mut m));
                w.0.lock().unwrap().push(m);
            }
        });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn down() -> SyncError {
    SyncError::Transient("connection refused".into())
}

/// One pass in which the provider fails the next `n` calls of `op`, and is
/// asked no more than that.
async fn fails(h: &H, op: Op, n: u64) {
    let count = |h: &H| {
        let c = h.fake.calls();
        u64::from(c.apply) + u64::from(c.locate)
    };
    let before = count(h);
    for _ in 0..n {
        h.fake.fail(op, down());
    }
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(count(h) - before, n);
}

/// One pass that asks the provider nothing.
async fn waits(h: &H) {
    fails(h, Op::Apply, 0).await;
}

#[tokio::test]
async fn an_outage_is_retried_with_growing_bounded_delays_and_logged_once() {
    let (h, e, rev, log) = delivering().await;
    let (warnings, _guard) = Warnings::capture();
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    fails(&h, Op::Apply, 1).await;
    // The first retry is the next pass's; then each delay runs out in full.
    fails(&h, Op::Apply, 1).await;
    for secs in [30, 60, 120, 240, 480, 900, 900] {
        h.advance(Duration::from_secs(secs - 1));
        waits(&h).await;
        h.advance(Duration::from_secs(1));
        fails(&h, Op::Apply, 1).await;
    }
    assert_eq!(warnings.outages(), (1, 0));
    h.advance(Duration::from_secs(900));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(remote(&h, "a")["title"], "renamed");
    assert_eq!(warnings.outages(), (1, 1));
}

/// A log statement another test's thread reaches first is still captured
/// here, and only this thread's use of it.
#[test]
fn a_warning_another_thread_logged_first_is_captured() {
    fn warn() {
        tracing::warn!("reached by two threads");
    }
    let (warnings, _guard) = Warnings::capture();
    std::thread::spawn(warn).join().unwrap();
    warn();
    assert_eq!(*warnings.0.lock().unwrap(), ["reached by two threads"]);
}

/// Two placements of one account fail: one outage, over with the last of them.
#[tokio::test]
async fn an_outage_of_two_placements_is_logged_once() {
    let (h, a, rev, log) = delivering().await;
    h.put_at("b", 2);
    h.advance(h.config.poll_every_push + Duration::from_secs(1));
    h.engine.run_until_idle().await.unwrap();
    let b = h.item("cal1", "b").entity;
    let (warnings, _guard) = Warnings::capture();
    let one = projected(&h, &log, retitle(a, rev, "a2")).await;
    let two = projected(&h, &log, retitle(b, stored(&h, b).rev, "b2")).await;
    fails(&h, Op::Apply, 2).await;
    fails(&h, Op::Apply, 2).await;
    assert_eq!(warnings.outages(), (1, 0));
    h.advance(Duration::from_secs(30));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, one), vec![DeliveryState::Synced]);
    assert_eq!(states(&h, two), vec![DeliveryState::Synced]);
    assert_eq!(warnings.outages(), (1, 1));
}

/// An attempt that only learns to ask again later does not end an outage;
/// one that leaves the delivery to the application does.
#[tokio::test]
async fn an_outage_lasts_until_a_delivery_is_settled_or_given_up() {
    let (h, e, rev, log) = delivering().await;
    let (warnings, _guard) = Warnings::capture();
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    h.fake.fail(Op::Locate, down());
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(warnings.outages(), (1, 0));
    h.fake.script_locate(Located::NotVisibleYet);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(warnings.outages(), (1, 0));
    fails(&h, Op::Locate, 1).await;
    assert_eq!(warnings.outages(), (1, 0));
    h.advance(Duration::from_secs(30));
    h.fake.script_locate(Located::ambiguous(Vec::new()));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
    assert_eq!(warnings.outages(), (1, 1));
}

/// `Retry-After` replaces the placement's own delay, here a shorter one.
#[tokio::test]
async fn retry_after_wins_over_the_backoff() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    fails(&h, Op::Apply, 1).await;
    for wait in [0, 30, 60, 120] {
        h.advance(Duration::from_secs(wait));
        fails(&h, Op::Apply, 1).await;
    }
    // The next delay of the placement is 240 s.
    h.advance(Duration::from_secs(240));
    let retry_after = Some(Duration::from_secs(5));
    h.fake.fail(Op::Apply, SyncError::RateLimited { retry_after });
    h.engine.deliver(TENANT).await.unwrap();
    h.advance(Duration::from_secs(4));
    waits(&h).await;
    h.advance(Duration::from_secs(1));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

/// A sync of the collection now, as a push notification asks for it.
async fn reads(h: &H) {
    let col = h.collection("cal1").expect("synced").id;
    let job = Engine::<SqliteStorage>::push_job(TENANT, ACCOUNT, col, h.clock_now());
    h.control.enqueue(&job).unwrap();
    h.advance(musubi_engine::COALESCE);
    h.engine.run_until_idle().await.unwrap();
}

/// `n` events, each with an edit that failed three times: the next attempt of
/// its own is 60 s away.
async fn waiting(n: i64) -> (H, Vec<Pos>) {
    let (h, _, _, log) = delivering().await;
    let keys: Vec<String> = (0..n).map(|i| format!("w{i}")).collect();
    for k in &keys {
        h.put_at(k, 2);
    }
    reads(&h).await;
    let mut edits = Vec::new();
    for k in &keys {
        let e = h.item("cal1", k).entity;
        edits.push(projected(&h, &log, retitle(e, stored(&h, e).rev, "ours")).await);
    }
    for wait in [0, 0, 30] {
        h.advance(Duration::from_secs(wait));
        fails(&h, Op::Apply, n as u64).await;
    }
    waits(&h).await;
    (h, edits)
}

/// The first read that works after an outage ends the delays of the
/// account's edits, whatever is left of them.
#[tokio::test]
async fn a_read_that_works_sends_the_waiting_edits() {
    let (h, edits) = waiting(5).await;
    reads(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    for m in edits {
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    }
}

/// The read wakes the worker for an edit whose next attempt was to be the
/// recovery pass's.
#[tokio::test(start_paused = true)]
async fn a_read_that_works_wakes_the_worker() {
    let (h, e, rev, log) = delivering().await;
    let _worker = h.engine.start_delivery();
    h.fake.fail(Op::Apply, down());
    let m = projected(&h, &log, retitle(e, rev, "ours")).await;
    // Paused time moves only while nothing runs: the attempt ended, and the
    // recovery pass (15 s) is not due.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.fake.calls().apply, 1);
    assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
    reads(&h).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
}

/// The edits go out a few at a time, more only once those worked; one that
/// fails while reads work is not sent again by each read, but is by the first
/// one after its own delay ran out and a read failed too.
#[tokio::test]
async fn a_provider_that_is_back_gets_the_waiting_edits_gradually() {
    let (h, edits) = waiting(5).await;
    for n in [2, 2, 1, 0] {
        reads(&h).await;
        fails(&h, Op::Apply, n).await;
    }
    // The delay after the fourth failure runs out in the next outage.
    h.advance(Duration::from_secs(120));
    h.fake.fail(Op::Page, down());
    reads(&h).await;
    fails(&h, Op::Apply, 5).await;
    waits(&h).await;
    reads(&h).await;
    h.engine.deliver(TENANT).await.unwrap();
    for m in edits {
        assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    }
}

/// A write the provider refuses each time keeps its own delays while reads
/// fail and work in turn: beyond the one early attempt, none is added.
#[tokio::test]
async fn reads_failing_now_and_then_do_not_speed_up_a_refused_write() {
    let (h, edits) = waiting(1).await;
    for _ in 0..100 {
        h.fake.fail(Op::Apply, down());
    }
    let mut attempts = Vec::new();
    let start = h.clock_now();
    // An hour, a failed read and one that works every 20 s.
    for _ in 0..180 {
        h.fake.fail(Op::Page, down());
        reads(&h).await;
        reads(&h).await;
        let before = h.fake.calls().apply;
        h.engine.deliver(TENANT).await.unwrap();
        for _ in before..h.fake.calls().apply {
            attempts.push(h.clock_now().duration_since(start).as_secs());
        }
        h.advance(Duration::from_secs(20) - musubi_engine::COALESCE * 2);
    }
    // The early one, then after 120, 240, 480, 900, 900 and 900 s.
    assert_eq!(attempts, [0, 120, 360, 840, 1740, 2640, 3540]);
    assert_eq!(states(&h, edits[0]), vec![DeliveryState::Sent]);
}

/// A read that works does not shorten a `Retry-After`.
#[tokio::test]
async fn retry_after_wins_over_a_read_that_works() {
    let (h, edits) = waiting(1).await;
    reads(&h).await;
    let retry_after = Some(Duration::from_secs(5));
    h.fake.fail(Op::Apply, SyncError::RateLimited { retry_after });
    h.engine.deliver(TENANT).await.unwrap();
    reads(&h).await;
    h.advance(Duration::from_secs(4) - musubi_engine::COALESCE);
    waits(&h).await;
    h.advance(Duration::from_secs(1));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, edits[0]), vec![DeliveryState::Synced]);
}

/// A create `m` of `id` the provider stored as `srv`, its answer lost, and
/// the entity an ingest made of that object before we knew it is ours.
struct EchoCase {
    h: H,
    log: Log,
    id: EntityId,
    m: Pos,
    echo: EntityId,
}

impl EchoCase {
    async fn new() -> Self {
        let (h, _, _, log) = delivering().await;
        let id = EntityId::from_u128(0x5301);
        let created = single("new", h.clock_now());
        let create = Proposal {
            entity: id,
            kind: EntityKind::Event,
            op: MutationOp::Create { collection: h.col("cal1") },
            base_rev: None,
            patch: patch(serde_json::to_value(&created).unwrap()),
        };
        let m = projected(&h, &log, create).await;
        h.fake.script_apply(ApplyOutcome::Uncertain);
        let at = |k: &str| RemoteRef {
            collection: cal("cal1"),
            key: RemoteKey(k.into()),
        };
        h.fake.script_locate(Located::ambiguous(vec![at("srv"), at("other")]));
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
        h.put("cal1", "srv", "v1", &created, None);
        h.advance(h.config.poll_every_push + Duration::from_secs(1));
        h.engine.run_until_idle().await.unwrap();
        let echo = h.item("cal1", "srv").entity;
        assert_ne!(echo, id, "the ingest made its own entity");
        Self { h, log, id, m, echo }
    }

    fn edit(&self) -> Proposal {
        retitle(self.echo, stored(&self.h, self.echo).rev, "echo edit")
    }

    async fn adopt(&self) {
        let how = Resolve::Adopt(RemoteKey("srv".into()));
        let r = self.h.engine.resolve(TENANT, self.m, how).await;
        assert_eq!(r.unwrap(), Resolved::Done);
    }

    /// Passes until nothing more is due.
    async fn settle(&self) {
        for _ in 0..3 {
            self.h.engine.deliver(TENANT).await.unwrap();
        }
    }

    /// The edit landed, is reported so, and is on our entity, the only one.
    fn assert_rebased(&self, edit: Pos) {
        let h = &self.h;
        assert_eq!(states(h, edit), vec![DeliveryState::Synced]);
        assert_eq!(states(h, self.m), vec![DeliveryState::Synced]);
        assert_eq!(remote(h, "srv")["title"], "echo edit");
        assert_eq!(h.item("cal1", "srv").entity, self.id, "the key is ours");
        assert!(stored(h, self.echo).tombstone);
        let ours = stored(h, self.id);
        assert!(!ours.tombstone);
        assert_eq!(title(&ours), "echo edit");
        assert_eq!(h.fake.calls().apply, 2, "the create once, the edit once");
    }
}

#[tokio::test]
async fn an_edit_of_the_echo_lands_and_moves_to_our_entity() {
    let c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.adopt().await;
    assert!(!stored(&c.h, c.echo).tombstone, "its edit is on its way");
    c.settle().await;
    c.assert_rebased(edit);
}

/// The edit is accepted, but not projected, when the create is adopted.
#[tokio::test]
async fn an_unprojected_edit_of_the_echo_is_waited_for() {
    let c = EchoCase::new().await;
    let edit = c.h.engine.accept(TENANT, c.edit(), c.log.submit()).await.unwrap().pos;
    c.log.apply(&c.h);
    c.adopt().await;
    assert!(!stored(&c.h, c.echo).tombstone);
    c.h.engine.project(TENANT).await.unwrap();
    c.settle().await;
    c.assert_rebased(edit);
}

#[tokio::test]
async fn an_edit_of_the_echo_in_flight_lands_and_moves_to_our_entity() {
    let c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.h.fake.hold(Op::Apply);
    let engine = c.h.engine.clone();
    let sending = tokio::spawn(async move { engine.deliver(TENANT).await });
    c.h.fake.reached(Op::Apply, 1).await;
    c.adopt().await;
    assert!(!stored(&c.h, c.echo).tombstone);
    c.h.fake.release(Op::Apply);
    sending.await.unwrap().unwrap();
    c.settle().await;
    c.assert_rebased(edit);
}

/// The process ends while the create waits for the echo's edit: the next one
/// reads the object at its key and neither locates nor sends the create.
#[tokio::test]
async fn a_restart_while_the_create_waits_sends_nothing_twice() {
    let mut c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.adopt().await;
    let locates = c.h.fake.calls().locate;
    c.h.engine = c.h.restart();
    c.h.engine.record_log(records(&c.log, &c.h));
    c.settle().await;
    c.assert_rebased(edit);
    assert_eq!(c.h.fake.calls().locate, locates);
}

/// The reply to the edit is lost and the provider is down for a while: the
/// create waits until the edit is located, and is then recorded.
#[tokio::test]
async fn an_uncertain_edit_of_the_echo_is_located_first() {
    let c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.h.fake.lose_apply_reply();
    c.h.fake.fail(Op::Locate, down());
    c.h.engine.deliver(TENANT).await.unwrap();
    c.adopt().await;
    fails(&c.h, Op::Locate, 1).await;
    assert!(!stored(&c.h, c.echo).tombstone);
    c.h.advance(Duration::from_secs(30));
    c.settle().await;
    c.assert_rebased(edit);
}

/// A delete of the echo deletes the object, which is our entity's too.
#[tokio::test]
async fn a_delete_of_the_echo_deletes_our_entity() {
    let c = EchoCase::new().await;
    let mut p = c.edit();
    p.op = MutationOp::Delete;
    p.patch = serde_json::Map::new();
    let del = projected(&c.h, &c.log, p).await;
    c.adopt().await;
    c.settle().await;
    assert_eq!(states(&c.h, del), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert!(c.h.fake.object(&cal("cal1"), &RemoteKey("srv".into())).is_none());
    assert!(stored(&c.h, c.echo).tombstone);
    assert!(stored(&c.h, c.id).tombstone);
    assert_eq!(c.h.fake.calls().apply, 2, "the create is not sent again");
}

/// The edit has landed and is settled before the create is adopted.
#[tokio::test]
async fn a_landed_edit_of_the_echo_moves_to_our_entity() {
    let c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.settle().await;
    assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
    c.adopt().await;
    c.settle().await;
    c.assert_rebased(edit);
}

/// `locate` finds our create by its marker (People) after an edit of its
/// echo landed: it is our create, not someone else's object on our key. A
/// provider without markers sends the create the user asked for again.
#[tokio::test]
async fn a_create_located_after_its_echo_was_edited_is_ours() {
    let c = EchoCase::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.settle().await;
    let how = Resolve::Resend;
    assert_eq!(c.h.engine.resolve(TENANT, c.m, how).await.unwrap(), Resolved::Done);
    c.h.fake.script_apply(ApplyOutcome::Uncertain);
    let now = c.h.fake.object(&cal("cal1"), &RemoteKey("srv".into())).unwrap();
    c.h.fake.script_locate(Located::found(now));
    c.settle().await;
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
    if SECOND {
        // Without a marker the store tells: `srv` was there before the second
        // send, and the user said it is not ours.
        assert_eq!(c.h.item("cal1", "srv").entity, c.echo);
        assert!(!stored(&c.h, c.echo).tombstone);
        assert!(!stored(&c.h, c.id).tombstone);
        return;
    }
    assert_eq!(c.h.item("cal1", "srv").entity, c.id);
    assert_eq!(title(&stored(&c.h, c.id)), "echo edit");
    assert!(stored(&c.h, c.echo).tombstone);
}

/// A provider that names created objects itself and finds them by content
/// (Google Tasks) stored our create `m` of `id` at `key`; the answer is lost,
/// the first `locate` fails, and an ingest has made `echo` of the object.
struct LostCreate {
    h: H,
    log: Log,
    id: EntityId,
    m: Pos,
    key: RemoteKey,
    echo: EntityId,
}

impl LostCreate {
    async fn new() -> Self {
        let (h, _, _, log) = delivering().await;
        h.fake.name_objects();
        let id = EntityId::from_u128(0x5302);
        let create = Proposal {
            entity: id,
            kind: EntityKind::Event,
            op: MutationOp::Create { collection: h.col("cal1") },
            base_rev: None,
            patch: patch(serde_json::to_value(single("new", h.clock_now())).unwrap()),
        };
        let m = projected(&h, &log, create).await;
        h.fake.lose_apply_reply();
        h.fake.fail(Op::Locate, down());
        h.engine.deliver(TENANT).await.unwrap();
        assert_eq!(states(&h, m), vec![DeliveryState::Sent]);
        let mut c = Self { h, log, id, m, key: RemoteKey(String::new()), echo: id };
        let keys = c.created();
        assert_eq!(keys.len(), 1);
        c.key = keys[0].clone();
        c.h.advance(c.h.config.poll_every_push + Duration::from_secs(1));
        c.h.engine.run_until_idle().await.unwrap();
        c.echo = c.h.item("cal1", &c.key.0).entity;
        assert_ne!(c.echo, id, "the ingest made its own entity");
        c
    }

    /// The keys of the objects our creates made.
    fn created(&self) -> Vec<RemoteKey> {
        let all = self.h.fake.keys(&cal("cal1"));
        all.into_iter().filter(|k| k.0.starts_with("srv")).collect()
    }

    fn edit(&self) -> Proposal {
        retitle(self.echo, stored(&self.h, self.echo).rev, "echo edit")
    }

    /// The provider answers no `locate` for one more pass, then again.
    async fn settle(&self) {
        self.h.fake.fail(Op::Locate, down());
        self.h.engine.deliver(TENANT).await.unwrap();
        self.h.advance(Duration::from_secs(30));
        self.h.engine.deliver(TENANT).await.unwrap();
    }
}

/// The edit does not land before the create is located: it would hide the
/// object from the search by content, and the create would go out again.
#[tokio::test]
async fn an_edit_of_the_echo_of_a_lost_create_makes_no_second_object() {
    let c = LostCreate::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.settle().await;
    assert_eq!(c.created(), vec![c.key.clone()], "one object");
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
    assert_eq!(remote(&c.h, &c.key.0)["title"], "echo edit");
    assert_eq!(c.h.item("cal1", &c.key.0).entity, c.id, "the key is ours");
    assert_eq!(title(&stored(&c.h, c.id)), "echo edit");
    assert!(stored(&c.h, c.echo).tombstone);
}

/// Nor does a delete: the create would bring the deleted object back.
#[tokio::test]
async fn a_delete_of_the_echo_of_a_lost_create_stays_a_delete() {
    let c = LostCreate::new().await;
    let mut p = c.edit();
    p.op = MutationOp::Delete;
    p.patch = serde_json::Map::new();
    let del = projected(&c.h, &c.log, p).await;
    c.settle().await;
    assert_eq!(c.created(), vec![], "no object");
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, del), vec![DeliveryState::Synced]);
    assert!(stored(&c.h, c.id).tombstone);
}

/// A new process knows of the lost create from the outbox alone.
#[tokio::test]
async fn a_restart_does_not_let_the_edit_of_a_lost_create_out() {
    let mut c = LostCreate::new().await;
    let edit = projected(&c.h, &c.log, c.edit()).await;
    c.h.engine = c.h.restart();
    c.h.engine.record_log(records(&c.log, &c.h));
    c.settle().await;
    // The restart forgot the first failure: one more delay is not needed.
    c.h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(c.created(), vec![c.key.clone()], "one object");
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Synced]);
    assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
    assert_eq!(remote(&c.h, &c.key.0)["title"], "echo edit");
}

/// Only what may be the lost object waits, not the rest of the collection.
#[tokio::test]
async fn an_edit_of_another_object_does_not_wait_for_a_lost_create() {
    let c = LostCreate::new().await;
    let other = c.h.item("cal1", "a").entity;
    let edit = retitle(other, stored(&c.h, other).rev, "renamed");
    let edit = projected(&c.h, &c.log, edit).await;
    // The edit that works brings the create's `locate` forward once.
    for _ in 0..2 {
        c.h.fake.fail(Op::Locate, down());
    }
    c.h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&c.h, c.m), vec![DeliveryState::Sent]);
    assert_eq!(states(&c.h, edit), vec![DeliveryState::Synced]);
    assert_eq!(remote(&c.h, "a")["title"], "renamed");
}
