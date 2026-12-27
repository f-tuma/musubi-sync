//! Job rows written by a node of another version: a field added to a job
//! kind is stored only when set, so either node leases the other's rows.

mod common;

use std::time::Duration;

use common::{TempDir, t};
use musubi_model::control::{ControlStore, JobKind, JobSpec, Lane};
use musubi_model::{AccountId, CollectionId, TenantId};
use musubi_store_sqlite::SqliteControl;

const T1: TenantId = TenantId::from_u128(1);
const A1: AccountId = AccountId::from_u128(10);
const LEASE: Duration = Duration::from_secs(30);

fn job(kind: JobKind, dedup: &str) -> JobSpec {
    JobSpec {
        tenant: T1,
        lane: Lane::Sync,
        kind,
        priority: 0,
        due: t(0),
        dedup: Some(dedup.into()),
    }
}

/// A sync job as a node without `whole` stores and reads it.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OlderKind {
    Sync {
        account: AccountId,
        collection: CollectionId,
    },
}

/// A sync row written without `whole` leases as an ordinary sync, and a
/// whole read is stored so that a node without the field reads it as an
/// ordinary sync of the same collection rather than failing its lane.
#[test]
fn a_whole_read_is_stored_as_a_sync_an_older_node_runs() {
    let d = TempDir::new();
    let c = SqliteControl::open(&d.path().join("control.db")).unwrap();
    c.insert_tenant(T1).unwrap();
    let col = CollectionId::from_u128(5);
    let older = serde_json::to_string(&OlderKind::Sync {
        account: A1,
        collection: col,
    })
    .unwrap();
    let whole = JobKind::Sync {
        account: A1,
        collection: col,
        whole: true,
    };
    let plain = c.enqueue(&job(whole.clone(), "plain")).unwrap();
    let full = c.enqueue(&job(whole.clone(), "whole")).unwrap();
    let db = rusqlite::Connection::open(d.path().join("control.db")).unwrap();
    db.execute(
        "UPDATE jobs SET kind = ?1 WHERE id = ?2",
        rusqlite::params![older, plain.0 as i64],
    )
    .unwrap();
    let stored: String = db
        .query_row(
            "SELECT kind FROM jobs WHERE id = ?1",
            [full.0 as i64],
            |r| r.get(0),
        )
        .unwrap();
    let OlderKind::Sync {
        account,
        collection,
    } = serde_json::from_str(&stored).unwrap();
    assert_eq!((account, collection), (A1, col), "{stored}");
    let leased = c.lease_due(Lane::Sync, t(1), 10, LEASE).unwrap();
    let kind = |id| {
        let j = leased.iter().find(|j| j.id == id).expect("leased");
        j.spec.kind.clone()
    };
    assert_eq!(
        kind(plain),
        JobKind::Sync {
            account: A1,
            collection: col,
            whole: false,
        }
    );
    assert_eq!(kind(full), whole);
}
