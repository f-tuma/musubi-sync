// The node and helpers both accept-log test binaries share (`include!`d).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use musubi_model::store::{AcceptBody, MutationOp, Pos};
use musubi_model::{ControlStore, EntityId, EntityKind, PlacementId, TenantId};
use musubi_store_sqlite::SqliteControl;
use musubi_store_sqlite::acceptlog::{AcceptLogError, Accepted, Acceptor, AcceptorOptions};
use musubi_store_sqlite::outbox::{Outbox, OutboxMeta};
use tempfile::TempDir;

const A: TenantId = TenantId::from_u128(0xA);
const B: TenantId = TenantId::from_u128(0xB);

/// A node directory: `control.db`, `tenants/<id>/`, `accept-log/`.
struct Node {
    dir: PathBuf,
    log: PathBuf,
    segment_bytes: u64,
    control: Arc<SqliteControl>,
    now: Arc<Mutex<Timestamp>>,
}

impl Node {
    fn new(dir: &Path, tenants: &[TenantId]) -> Node {
        std::fs::create_dir_all(dir).unwrap();
        let control = Arc::new(SqliteControl::open(&dir.join("control.db")).unwrap());
        for &t in tenants {
            control.insert_tenant(t).unwrap();
            let dir = dir.join("tenants").join(t.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            Outbox::create(&dir.join("outbox.db")).unwrap();
        }
        Node {
            dir: dir.to_owned(),
            log: dir.join("accept-log"),
            segment_bytes: 1,
            control,
            now: Arc::new(Mutex::new("2026-11-29T12:00:00Z".parse().unwrap())),
        }
    }

    /// By default one accept per segment: every batch after the first rotates.
    fn options(&self) -> AcceptorOptions {
        let mut o = AcceptorOptions::new(&self.log, self.dir.join("tenants"));
        o.log.segment_bytes = self.segment_bytes;
        o.log.commit_idle = Duration::from_secs(3600);
        let now = self.now.clone();
        o.clock = Arc::new(move || *now.lock().unwrap());
        o
    }

    fn open(&self) -> Result<Acceptor, AcceptLogError> {
        Acceptor::open(self.control.clone(), self.options())
    }

    fn outbox(&self, t: TenantId) -> PathBuf {
        self.dir
            .join("tenants")
            .join(t.to_string())
            .join("outbox.db")
    }

    fn meta(&self, t: TenantId) -> OutboxMeta {
        Outbox::read_meta(&self.outbox(t)).unwrap()
    }

    /// First positions of the segments on disk.
    fn segments(&self) -> Vec<u64> {
        let mut v: Vec<u64> = std::fs::read_dir(&self.log)
            .unwrap()
            .filter_map(|e| {
                let n = e.unwrap().file_name().into_string().unwrap();
                n.strip_prefix("seg-")?.strip_suffix(".log")?.parse().ok()
            })
            .collect();
        v.sort();
        v
    }

    /// Every file of the log with its bytes.
    fn log_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut v: Vec<_> = std::fs::read_dir(&self.log)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let n = e.file_name().into_string().unwrap();
                (n, std::fs::read(e.path()).unwrap())
            })
            .collect();
        v.sort();
        v
    }

    fn advance(&self, d: SignedDuration) {
        let mut n = self.now.lock().unwrap();
        *n += d;
    }

    /// Settles mutation `pos` of `t`: its one delivery `synced`.
    fn settle(&self, t: TenantId, pos: Pos) {
        rusqlite::Connection::open(self.outbox(t))
            .unwrap()
            .execute(
                "UPDATE deliveries SET state = 'synced' WHERE mutation = ?1",
                [pos.0 as i64],
            )
            .unwrap();
    }

    fn set_applied(&self, t: TenantId, v: u64) {
        rusqlite::Connection::open(self.outbox(t))
            .unwrap()
            .execute("UPDATE meta SET v = ?1 WHERE k = 'applied'", [v as i64])
            .unwrap();
    }
}

/// The body of an update delivered to one placement, at the node's start time.
fn body(key: &str) -> Vec<u8> {
    AcceptBody {
        entity: EntityId::from_u128(1),
        kind: EntityKind::Event,
        op: MutationOp::Update,
        base_rev: Some(1),
        patch: serde_json::value::to_raw_value(&serde_json::json!({ "title": key })).unwrap(),
        edits: None,
        placements: vec![PlacementId::from_u128(1)],
        at: "2026-11-29T12:00:00Z".parse().unwrap(),
    }
    .encode()
    .unwrap()
}

/// A new mutation (`true`) or the original answer to a repeated one.
fn put(a: &Acceptor, t: TenantId, key: &str, hash: u8) -> Result<(Pos, bool), AcceptLogError> {
    match a.accept(t, key.into(), [hash; 32], || {
        Ok::<_, AcceptLogError>(body(key))
    })? {
        Accepted::New(ticket) => Ok((ticket.wait()?, true)),
        Accepted::Duplicate(pos) => {
            a.log()?.wait_acked(pos)?;
            Ok((pos, false))
        }
    }
}

/// Returns once the applier has handled every batch acknowledged so far: a
/// prune request queues behind them.
fn applied(a: &Acceptor) -> usize {
    a.prune().unwrap()
}

/// Copies a node directory file by file, as a crash at this moment leaves it
/// (nothing writes while the applier is held). `-shm` files are skipped:
/// SQLite rebuilds them from the WAL, a copy of a live one is not valid.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else if !e.file_name().to_string_lossy().ends_with("-shm") {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}
