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
    /// The provider's previous state is back, validator included.
    Undo,
    ForeignText,
    ForeignTitle,
    Sync,
    Restart,
}

const STEPS: [Do; 20] = [
    Do::Edit,
    Do::Edit,
    Do::Edit,
    Do::Deliver,
    Do::Deliver,
    Do::Delete,
    Do::Lose,
    Do::Write,
    Do::Answer,
    Do::List,
    Do::Arrive,
    Do::Lag,
    Do::LagAll,
    Do::CatchUp,
    Do::Undo,
    Do::ForeignText,
    Do::ForeignTitle,
    Do::Sync,
    Do::Sync,
    Do::Restart,
];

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
        }
    }

    async fn step(&mut self, d: Do) {
        let col = cal("cal1");
        match d {
            Do::Edit => self.own(false).await,
            Do::Delete => self.own(true).await,
            Do::Deliver => {
                self.answer().await;
                self.h.engine.deliver(TENANT).await.unwrap();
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
                self.page = Some(page_listed_now(&self.h).await);
            }
            Do::Arrive => self.arrive().await,
            Do::Lag => self.h.fake.lag(&col, false),
            Do::LagAll => self.h.fake.lag(&col, true),
            Do::CatchUp => self.h.fake.catch_up(&col),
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
            Do::Sync => {
                self.arrive().await;
                sync(&self.h).await;
            }
            Do::Restart => {
                self.answer().await;
                self.arrive().await;
                self.h.engine = self.h.restart();
                self.h.engine.record_log(records(&self.log, &self.h));
            }
        }
    }

    /// Everything under way ends and the provider's reads catch up.
    async fn settle(&mut self) {
        for d in [Do::Answer, Do::Arrive, Do::CatchUp] {
            self.step(d).await;
        }
        for _ in 0..8 {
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

    async fn run(steps: Vec<Do>) {
        let (h, e, _, log) = delivering().await;
        let mut o = Order {
            h,
            e,
            log,
            own: Vec::new(),
            page: None,
            write: None,
            contested: false,
            n: 0,
        };
        for d in steps {
            o.step(d).await;
        }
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
    }
}

/// Order `seed`: 4 to 11 steps of a fixed pseudo-random sequence (splitmix64).
fn order(seed: u64) -> Vec<Do> {
    let mut x = seed;
    let mut next = |n: usize| {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    };
    let n = 4 + next(8);
    std::iter::once(Do::Edit)
        .chain((0..n).map(|_| STEPS[next(STEPS.len())]))
        .collect()
}

/// `MUSUBI_ORDERS=<from>..<to>` runs other seeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn no_order_loses_an_edit_or_reports_one_synced_that_is_not() {
    let seeds: Vec<u64> = match std::env::var("MUSUBI_ORDERS") {
        Ok(v) => {
            let (a, b) = v.split_once("..").expect("<from>..<to>");
            (a.parse().unwrap()..b.parse().unwrap()).collect()
        }
        // The first ones, and later ones that found a defect.
        Err(_) => (0..300).chain([543, 890, 1006, 1349, 1787]).collect(),
    };
    let mut failed = Vec::new();
    for seeds in seeds.chunks(3) {
        let runs: Vec<_> = seeds
            .iter()
            .map(|&s| (s, tokio::spawn(Order::run(order(s)))))
            .collect();
        for (seed, run) in runs {
            if run.await.is_err() {
                eprintln!("ORDER {seed} {:?}", order(seed));
                failed.push((seed, order(seed)));
            }
        }
    }
    assert!(failed.is_empty(), "{} orders fail: {failed:#?}", failed.len());
}
