// What an operation costs in commits, exactly: a commit more is a slower
// operation on every disk, which a benchmark sees only through its noise
// (docs/plan/phase1.md 6.5).

/// Counts the commits in the WAL of one database.
struct WalCommits {
    wal: PathBuf,
    /// Its open read keeps every commit after the next one in the WAL: either it
    /// reads the WAL, which then is not reset, or only the database file, and
    /// then no checkpoint can move anything, so the WAL is reset once at most.
    _reader: rusqlite::Connection,
}

impl WalCommits {
    /// Of the database `db`. Counts are comparable after its next commit.
    fn open(db: &std::path::Path) -> Self {
        let c = rusqlite::Connection::open(db).unwrap();
        c.execute_batch("BEGIN; SELECT count(*) FROM sqlite_schema").unwrap();
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        Self {
            wal: wal.into(),
            _reader: c,
        }
    }

    /// Commit frames since the last reset (<https://sqlite.org/fileformat2.html#the_write_ahead_log>).
    fn count(&self) -> usize {
        let b = std::fs::read(&self.wal).unwrap();
        let word = |at: usize| u32::from_be_bytes(b[at..at + 4].try_into().unwrap());
        let salt = &b[16..24];
        b[32..]
            .chunks_exact(24 + word(8) as usize)
            .take_while(|f| f[8..16] == *salt)
            .filter(|f| f[4..8] != [0; 4])
            .count()
    }
}

/// The commits of `control.db` and `main.db`.
struct Cost {
    control: WalCommits,
    main: WalCommits,
}

impl Cost {
    fn of(h: &H) -> Self {
        let tenant = h._dir.0.join("tenants/tenants").join(TENANT.to_string());
        Self {
            control: WalCommits::open(&h._dir.0.join("control.db")),
            main: WalCommits::open(&tenant.join("main.db")),
        }
    }

    fn now(&self) -> (usize, usize) {
        (self.control.count(), self.main.count())
    }

    /// The (`control.db`, `main.db`) commits since `before`.
    fn since(&self, before: (usize, usize)) -> (usize, usize) {
        let now = self.now();
        (now.0 - before.0, now.1 - before.1)
    }
}

/// A delivered edit: the projection and the provider's answer in `main.db`,
/// `Sent` and the outcome in the log, and nothing in `control.db` when the
/// provider's notification already queued the sync that checks the item.
#[tokio::test]
async fn a_delivered_edit_costs_two_commits_and_two_log_records() {
    let (h, e, _, log) = delivering().await;
    let cost = Cost::of(&h);
    edited(&h, &log, e, "first").await;
    sync(&h).await;
    let channel = h.control.channels(TENANT, None).unwrap().remove(0);
    h.engine.on_push(&channel).await.unwrap();

    let (before, records) = (cost.now(), log.0.lock().unwrap().len());
    edited(&h, &log, e, "second").await;
    assert_eq!(cost.since(before), (0, 2), "commits of control.db, main.db");
    // The accept, `Sent` and the outcome.
    assert_eq!(log.0.lock().unwrap().len() - records, 3);
}

/// A notification is one commit, the next ones of the same collection none.
#[tokio::test]
async fn a_burst_of_notifications_costs_one_commit() {
    let (h, e, _, log) = delivering().await;
    let cost = Cost::of(&h);
    edited(&h, &log, e, "first").await;
    sync(&h).await;
    let channel = h.control.channels(TENANT, None).unwrap().remove(0);
    let before = cost.now();
    for _ in 0..3 {
        h.engine.on_push(&channel).await.unwrap();
    }
    assert_eq!(cost.since(before), (1, 0), "commits of control.db, main.db");
}

/// A sync leases its job, completes it and queues the next one in
/// `control.db`; `main.db` gets one commit for a change and none without one.
#[tokio::test]
async fn a_sync_costs_three_commits_and_one_more_with_a_change() {
    let (h, e, _, log) = delivering().await;
    let cost = Cost::of(&h);
    edited(&h, &log, e, "first").await;
    sync(&h).await;

    let before = cost.now();
    sync(&h).await;
    assert_eq!(cost.since(before), (3, 0), "commits of control.db, main.db");

    change_remote(&h, "a", "v7", |d| d["title"] = json!("theirs"));
    let before = cost.now();
    sync(&h).await;
    assert_eq!(title(&stored(&h, e)), "theirs");
    assert_eq!(cost.since(before), (3, 1), "commits of control.db, main.db");
}
