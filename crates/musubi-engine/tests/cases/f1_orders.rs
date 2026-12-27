// Generated orders of what can happen to one event we write: the write, its
// answer or its loss, pages listed before it or by a lagging replica, an
// undo, foreign edits, restarts. Whatever the order, no edit is lost,
// `synced` is true, and the state converges (`musubi_engine::asof`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Do {
    /// We change the title.
    Edit,
    /// We delete the event.
    Delete,
    Deliver,
    /// Delivered; the answer and the first `locate` are lost.
    Lose,
    /// Written at the provider; the answer comes at `Answer`.
    Write,
    Answer,
    /// A page is listed; it comes in at `Arrive`.
    List,
    Arrive,
    /// Listings lag from now on.
    Lag,
    /// Listings and direct reads lag from now on.
    LagAll,
    CatchUp,
    /// Hours pass: a listing begun from now on is a late one.
    Hours,
    /// Listings go back to the state before the current one.
    Relapse,
    /// The provider's previous state is back, validator included.
    Undo,
    ForeignText,
    ForeignTitle,
    /// The provider stamps the event anew: only `updated` changes.
    Stamp,
    Sync,
    Restart,
}

/// What an order is drawn from, with weights. Steps drawn one by one rarely
/// line up to what Pilot A met, so those runs are drawn whole.
const RUNS: [(usize, &[Do]); 25] = [
    (3, &[Do::Edit]),
    (2, &[Do::Deliver]),
    (1, &[Do::Delete]),
    (1, &[Do::Lose]),
    (1, &[Do::Write]),
    (1, &[Do::Answer]),
    (1, &[Do::List]),
    (1, &[Do::Arrive]),
    (1, &[Do::Lag]),
    (1, &[Do::LagAll]),
    (1, &[Do::CatchUp]),
    (1, &[Do::Hours]),
    (1, &[Do::Relapse]),
    (1, &[Do::Undo]),
    (1, &[Do::ForeignText]),
    (1, &[Do::ForeignTitle]),
    (1, &[Do::Stamp]),
    (2, &[Do::Sync]),
    (1, &[Do::Restart]),
    // A page listed between two of our writes arrives after the second.
    (5, &[Do::Deliver, Do::List, Do::Edit, Do::Deliver, Do::Arrive]),
    (4, &[Do::Edit, Do::Deliver]),
    (2, &[Do::Delete, Do::Deliver]),
    (2, &[Do::Edit, Do::Stamp, Do::Deliver]),
    // A listing goes back hours after our write was confirmed.
    (2, &[Do::Deliver, Do::Sync, Do::Hours, Do::Relapse, Do::Sync, Do::Edit, Do::Deliver]),
    (1, &[Do::Deliver, Do::Sync, Do::Hours, Do::Relapse, Do::Sync, Do::Delete, Do::Deliver]),
];

/// The orders of Pilot A: a stale page and then a second edit, or a delete;
/// a change of `updated` alone under a waiting edit.
const PILOT: [&[Do]; 3] = [
    &[Do::Edit, Do::Deliver, Do::List, Do::Edit, Do::Deliver, Do::Arrive, Do::Edit, Do::Deliver],
    &[Do::Edit, Do::Deliver, Do::List, Do::Edit, Do::Deliver, Do::Arrive, Do::Delete, Do::Deliver],
    &[Do::Edit, Do::Stamp, Do::Deliver],
];

/// Orders that found a defect once.
#[rustfmt::skip]
const FOUND: [&[Do]; 6] = [
    &[Do::Edit, Do::Lose, Do::Restart, Do::ForeignText, Do::Lag, Do::Undo, Do::Edit, Do::Sync,
      Do::Edit, Do::List],
    &[Do::Edit, Do::Lose, Do::Restart, Do::Edit, Do::Undo, Do::ForeignText, Do::Answer, Do::Edit,
      Do::Sync, Do::Arrive, Do::Lag, Do::Undo],
    &[Do::Edit, Do::Lag, Do::CatchUp, Do::Arrive, Do::Lose, Do::Undo, Do::ForeignText, Do::Sync,
      Do::Undo, Do::ForeignTitle],
    &[Do::Edit, Do::Edit, Do::Lose, Do::Answer, Do::Sync, Do::Arrive, Do::Edit, Do::Lose,
      Do::ForeignTitle, Do::List, Do::List, Do::Undo],
    &[Do::Edit, Do::ForeignText, Do::Edit, Do::List, Do::Undo, Do::Lose],
    &[Do::Edit, Do::Deliver, Do::Sync, Do::Hours, Do::Relapse, Do::Sync, Do::Delete, Do::Deliver],
];

/// Which sequences an order went through with nobody else changing the event:
/// those of Pilot A, with no lagging replica, and a listing that goes back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Seen {
    /// A write of ours reached the provider after a stale page came in and
    /// before any other: an edit, a delete.
    edit: bool,
    delete: bool,
    /// An edit went over a change of `updated` alone made while it waited.
    stamp: bool,
    /// A write of ours reached the provider after a late listing showed a
    /// version it had replaced before.
    late: bool,
}

/// A change we accepted: its title (`None`: the delete) and how many states
/// the provider had gone through by then.
struct Own {
    pos: Pos,
    title: Option<String>,
    at: usize,
}

struct Order {
    h: H,
    e: EntityId,
    log: Log,
    own: Vec<Own>,
    page: Option<Syncing>,
    write: Option<tokio::task::JoinHandle<()>>,
    /// Someone else changed the event too.
    contested: bool,
    n: usize,
    seen: Seen,
    /// A replica lagged at some time.
    lagged: bool,
    /// How many states the event had when a page was last listed.
    listed: usize,
    /// The held page lists the event.
    shows: bool,
    /// The last page to come in was older than our last write.
    stale: bool,
    /// The next page, or the last one, is a late one that went back.
    back: bool,
    shown_back: bool,
}

fn field(o: &musubi_model::RemoteObject, name: &str) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_slice(&o.raw.body).unwrap();
    doc[name].as_str().map(str::to_owned)
}

impl Order {
    fn key() -> RemoteKey {
        RemoteKey("a".into())
    }

    fn there(&self) -> Option<musubi_model::RemoteObject> {
        self.h.fake.object(&cal("cal1"), &Self::key())
    }

    fn history(&self) -> Vec<Option<musubi_model::RemoteObject>> {
        self.h.fake.history(&cal("cal1"), &Self::key())
    }

    fn foreign(&mut self, name: &str) {
        self.n += 1;
        let text = format!("theirs {}", self.n);
        if self.there().is_some() {
            self.contested = true;
            change_remote(&self.h, "a", &format!("f{}", self.n), |d| d[name] = json!(text));
        }
    }

    async fn own(&mut self, delete: bool) {
        let now = stored(&self.h, self.e);
        if now.tombstone {
            return;
        }
        self.n += 1;
        let title = (!delete).then(|| format!("ours {}", self.n));
        let p = match &title {
            Some(t) => retitle(self.e, now.rev, t),
            None => removal(self.e, now.rev),
        };
        let at = self.history().len();
        let pos = projected(&self.h, &self.log, p).await;
        self.own.push(Own { pos, title, at });
    }

    async fn answer(&mut self) {
        self.h.fake.release(Op::Locate);
        if let Some(w) = self.write.take() {
            w.await.unwrap();
        }
    }

    async fn arrive(&mut self) {
        if let Some(p) = self.page.take() {
            page_arrives(&self.h, p).await;
            self.stale = self.shows && self.history().len() > self.listed;
        }
    }

    /// Notes which sequence of Pilot A the deliveries since `n` states ended.
    fn note(&mut self, n: usize, waited: bool) {
        let history = self.history();
        self.seen.late |= self.shown_back && !self.contested && history.len() > n;
        if self.contested || self.lagged || history.len() == n {
            return;
        }
        let deleted = history.last().is_some_and(Option::is_none);
        self.seen.edit |= self.stale && !deleted;
        self.seen.delete |= self.stale && deleted;
        let over = history[n - 1].as_ref();
        let stamped = over.is_some_and(|o| o.validator.0.starts_with('s'));
        self.seen.stamp |= waited && stamped && !deleted;
        self.stale = false;
    }

    async fn step(&mut self, d: Do) {
        let col = cal("cal1");
        match d {
            Do::Edit => self.own(false).await,
            Do::Delete => self.own(true).await,
            Do::Deliver => {
                self.answer().await;
                let (n, own) = (self.history().len(), self.own.last());
                let waited = own.is_some_and(|o| o.at < n);
                self.h.engine.deliver(TENANT).await.unwrap();
                self.note(n, waited);
            }
            Do::Lose => {
                self.answer().await;
                sent_and_unresolved(&self.h).await;
                self.h.fake.unscript();
            }
            Do::Write => {
                self.answer().await;
                self.h.fake.lose_apply_reply();
                self.h.fake.hold(Op::Locate);
                let engine = self.h.engine.clone();
                let mut run = tokio::spawn(async move {
                    engine.deliver(TENANT).await.unwrap();
                });
                tokio::select! {
                    () = self.h.fake.reached(Op::Locate, 1) => self.write = Some(run),
                    // Nothing was due.
                    r = &mut run => {
                        r.unwrap();
                        self.h.fake.unscript();
                        self.h.fake.release(Op::Locate);
                    }
                }
            }
            Do::Answer => self.answer().await,
            Do::List => {
                self.arrive().await;
                let n = self.history().len();
                self.page = Some(page_listed_now(&self.h).await);
                (self.shows, self.listed, self.stale) = (n > self.listed, n, false);
            }
            Do::Arrive => self.arrive().await,
            Do::Lag | Do::LagAll => {
                self.lagged = true;
                self.h.fake.lag(&col, d == Do::LagAll);
            }
            Do::CatchUp => {
                self.h.fake.catch_up(&col);
                (self.back, self.shown_back) = (false, false);
            }
            Do::Hours => self.h.advance(Duration::from_secs(2 * 60 * 60)),
            Do::Relapse => {
                let history = self.history();
                let Some(n) = history.len().checked_sub(2) else { return };
                let was = history[n].as_ref().map_or("", |o| &o.validator.0);
                let hour = SignedDuration::from_hours(1);
                self.back = marks(&self.h).is_some_and(|v| {
                    let late = v.at.is_none_or(|at| at + hour <= self.h.clock_now());
                    v.confirmed && late && v.past.iter().any(|p| p.0 == was)
                });
                self.lagged = true;
                self.h.fake.relapse(&col, &Self::key(), 1);
            }
            Do::Undo => {
                let now = self.there();
                let mut past = self.history().into_iter().rev().flatten();
                if let Some(o) = past.find(|o| Some(o) != now.as_ref()) {
                    let doc = ev(serde_json::from_slice(&o.raw.body).unwrap());
                    self.h.put("cal1", "a", &o.validator.0, &doc, None);
                    self.contested = true;
                }
            }
            Do::ForeignText => self.foreign("description"),
            Do::ForeignTitle => self.foreign("title"),
            Do::Stamp => {
                self.n += 1;
                if self.there().is_some() {
                    let at = format!("2026-01-02T09:00:{:02}Z", self.n);
                    change_remote(&self.h, "a", &format!("s{}", self.n), |d| d["updated"] = json!(at));
                }
            }
            Do::Sync => {
                self.arrive().await;
                sync(&self.h).await;
                (self.listed, self.stale) = (self.history().len(), false);
                self.shown_back = std::mem::take(&mut self.back);
            }
            Do::Restart => {
                self.answer().await;
                self.arrive().await;
                self.h.engine = self.h.restart();
                self.h.engine.record_log(records(&self.log, &self.h));
            }
        }
    }

    /// Everything under way ends and the provider's reads catch up; then hours
    /// pass, as every direct read and retry needs.
    async fn settle(&mut self) {
        for d in [Do::Answer, Do::Arrive, Do::CatchUp] {
            self.step(d).await;
        }
        for _ in 0..8 {
            self.h.advance(Duration::from_secs(60 * 60));
            sync(&self.h).await;
            self.h.engine.deliver(TENANT).await.unwrap();
        }
    }

    fn check(&self) {
        let history = self.history();
        let titles: Vec<Option<String>> = history
            .iter()
            .map(|o| o.as_ref().and_then(|o| field(o, "title")))
            .collect();
        for (i, own) in self.own.iter().enumerate() {
            let states = states(&self.h, own.pos);
            match states[..] {
                // It or a later one of ours that carried it was there.
                [DeliveryState::Synced] => assert!(
                    self.own[i..].iter().any(|o| titles.contains(&o.title)),
                    "{:?} is synced and the provider never had it",
                    own.title
                ),
                [DeliveryState::Conflict] => {
                    assert!(self.contested, "{:?} conflicts with nobody", own.title);
                    assert!(conflicts(&self.h, self.e) > 0, "{:?} has no conflict", own.title);
                }
                _ => panic!("{:?} ended {states:?}", own.title),
            }
        }
        for (i, w) in history.windows(2).enumerate() {
            let [Some(was), Some(new)] = w else { continue };
            if !new.validator.0.starts_with('w') || history[..=i].contains(&w[1]) {
                continue;
            }
            assert_eq!(
                field(was, "description"),
                field(new, "description"),
                "our write lost a foreign edit"
            );
            let first = titles.iter().position(|t| *t == titles[i]).unwrap();
            let over = self.own.iter().find(|o| o.title == titles[i + 1]).unwrap();
            let theirs = titles[i].as_ref().is_some_and(|t| t.starts_with("theirs"));
            assert!(
                !theirs || first < over.at,
                "{:?} overwrote {:?} unseen",
                over.title,
                titles[i]
            );
        }
        let e = stored(&self.h, self.e);
        match self.there() {
            Some(o) => {
                assert!(!e.tombstone, "the provider has the event");
                let doc: serde_json::Value =
                    serde_json::from_str(e.canonical.as_ref().unwrap().get()).unwrap();
                for f in ["title", "description"] {
                    assert_eq!(doc[f].as_str(), field(&o, f).as_deref(), "{f} converges");
                }
                assert_eq!(self.h.item("cal1", "a").validator, o.validator);
            }
            None => assert!(e.tombstone, "the provider has no event"),
        }
    }

    async fn run(steps: Vec<Do>) -> Seen {
        let (h, e, log) = delivering_polled(4, None).await;
        let mut o = Order {
            h,
            e,
            log,
            own: Vec::new(),
            page: None,
            write: None,
            contested: false,
            n: 0,
            seen: Seen::default(),
            lagged: false,
            listed: 0,
            shows: false,
            stale: false,
            back: false,
            shown_back: false,
        };
        o.listed = o.history().len();
        for d in steps {
            o.step(d).await;
        }
        let seen = o.seen;
        o.settle().await;
        o.check();
        let fetched = o.h.fake.calls().fetch;
        sync(&o.h).await;
        assert_eq!(o.h.fake.calls().fetch, fetched, "nothing is left to read directly");
        if o.there().is_some() {
            o.own(true).await;
            o.h.engine.deliver(TENANT).await.unwrap();
            assert_eq!(states(&o.h, o.own.last().unwrap().pos), [DeliveryState::Synced]);
            o.settle().await;
            assert!(o.there().is_none(), "no event after a confirmed delete");
            assert!(stored(&o.h, o.e).tombstone);
        }
        seen
    }
}

/// Order `seed`: an edit and 3 to 8 weighted [`RUNS`] of a fixed pseudo-random
/// sequence (splitmix64).
fn order(seed: u64) -> Vec<Do> {
    let mut x = seed;
    let mut next = |n: usize| {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    };
    let runs: Vec<&[Do]> = RUNS.iter().flat_map(|&(w, r)| std::iter::repeat_n(r, w)).collect();
    let mut steps = vec![Do::Edit];
    for _ in 0..3 + next(6) {
        steps.extend(runs[next(runs.len())]);
    }
    steps
}

/// Runs `orders`, three at a time; what each went through.
async fn all(orders: Vec<Vec<Do>>) -> Vec<Seen> {
    let (mut seen, mut failed) = (Vec::new(), Vec::new());
    for orders in orders.chunks(3) {
        let runs = orders.iter().map(|o| (o, tokio::spawn(Order::run(o.clone()))));
        for (order, run) in runs.collect::<Vec<_>>() {
            match run.await {
                Ok(s) => seen.push(s),
                Err(_) => failed.push(order.clone()),
            }
        }
    }
    assert!(failed.is_empty(), "{} orders fail: {failed:?}", failed.len());
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_orders_of_pilot_a_and_those_that_found_a_defect_hold() {
    let seen = all(PILOT.iter().chain(&FOUND).map(|o| o.to_vec()).collect()).await;
    let none = Seen::default();
    let pilot = [
        Seen { edit: true, ..none },
        Seen { delete: true, ..none },
        Seen { stamp: true, ..none },
    ];
    assert_eq!(seen[..3], pilot);
    assert_eq!(seen.last(), Some(&Seen { late: true, ..none }));
}

/// `MUSUBI_ORDERS=<from>..<to>` runs other seeds. The default ones go through
/// each sequence of [`Seen`] often enough to guard it.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn no_order_loses_an_edit_or_reports_one_synced_that_is_not() {
    let given = std::env::var("MUSUBI_ORDERS").ok();
    let seeds = given.as_deref().unwrap_or("0..300");
    let (a, b) = seeds.split_once("..").expect("<from>..<to>");
    let seeds = a.parse::<u64>().unwrap()..b.parse().unwrap();
    let seen = all(seeds.map(order).collect()).await;
    let count = |f: fn(&Seen) -> bool| seen.iter().filter(|s| f(s)).count();
    let (edit, delete, stamp) = (count(|s| s.edit), count(|s| s.delete), count(|s| s.stamp));
    let late = count(|s| s.late);
    let all = seen.len();
    println!("of {all}: stale page, edit {edit}, delete {delete}; stamp {stamp}; late {late}");
    if given.is_none() {
        let enough = edit >= 20 && delete >= 5 && stamp >= 20 && late >= 20;
        assert!(enough, "{edit} {delete} {stamp} {late}");
    }
}
