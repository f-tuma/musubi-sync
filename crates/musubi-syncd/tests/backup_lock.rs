//! What waits for a running backup, what is refused and what is left alone:
//! the node is parked in the middle of one (crash point `backup`).

mod common;

use std::path::Path;
use std::time::Duration;

use common::whole::World;
use musubi_testkit::google;
use musubi_testkit::harness::{ADMIN_KEY, Api, CRASH_MARK};
use serde_json::{Value, json};

/// The limit of what has to happen while the backup runs.
const LIMIT: Duration = Duration::from_secs(20);

async fn admin(api: &Api, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    api.call(method, path, Some(ADMIN_KEY), body)
        .await
        .expect("admin request")
}

/// The names in the directory `dir`.
fn names(dir: &Path) -> Vec<String> {
    let mut n: Vec<_> = std::fs::read_dir(dir)
        .expect("directory")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
        .collect();
    n.sort();
    n
}

fn tenants(w: &World) -> (i64, Vec<String>) {
    let rows = w
        .control_db()
        .query_row("SELECT count(*) FROM tenants", [], |r| r.get(0))
        .expect("tenants");
    (rows, names(&w.data().join("tenants")))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_backup_keeps_its_tenants_and_its_directory() {
    let mut w = World::start(google::Config::default(), &[]).await;
    let (s, v) = admin(&w.api, "POST", "/v1/admin/tenants", None).await;
    assert_eq!(s, 201, "{v}");
    let spare = format!("/v1/admin/tenants/{}", v["id"].as_str().expect("id"));
    let before = tenants(&w);

    w.serve(&[("MUSUBI_CRASH_AT", "backup".into())]);
    let to = w.dir.path().join("backups/day");
    let partial = w.dir.path().join("backups/day.partial");
    let body = json!({ "to": to });
    let (api, b) = (w.api.clone(), body.clone());
    // Ends with the node; its answer does not matter.
    tokio::spawn(async move {
        let _ = api
            .call("POST", "/v1/admin/backup", Some(ADMIN_KEY), Some(b))
            .await;
    });
    let mark = format!("{CRASH_MARK}backup");
    w.node()
        .wait_any_async(&[&mark], Duration::from_secs(20))
        .await
        .expect("the backup is parked");

    // Refused at once, with nothing created then or later.
    let (s, v) = tokio::time::timeout(LIMIT, admin(&w.api, "POST", "/v1/admin/tenants", None))
        .await
        .expect("an answer while the backup runs");
    assert_eq!((s, &v["error"]), (409, &json!("backup_running")), "{v}");

    // A deletion and a second backup to the same directory wait: the node says
    // so once each found the lock held.
    let waits = async {
        for lock in ["tenant-set-read", "tenant-set-write"] {
            let mark = format!("{CRASH_MARK}{lock}");
            let seen = w.node().wait_any_async(&[&mark], LIMIT).await;
            seen.unwrap_or_else(|| panic!("no request waits: {lock}"));
        }
    };
    let delete = admin(&w.api, "DELETE", &spare, None);
    let again = admin(&w.api, "POST", "/v1/admin/backup", Some(body.clone()));
    tokio::select! {
        r = delete => panic!("deleted during the backup: {r:?}"),
        r = again => panic!("a second backup during the first: {r:?}"),
        () = waits => {}
    }
    assert_eq!(
        names(&partial),
        ["control.db"],
        "the running backup's files"
    );
    assert_eq!(tenants(&w), before);

    // The node dies in the backup. The next one starts over in its place.
    w.kill();
    assert_eq!(tenants(&w), before);
    w.serve(&[]);
    let (s, v) = admin(&w.api, "POST", "/v1/admin/backup", Some(body)).await;
    assert_eq!((s, &v["tenants"]), (201, &json!(before.0)), "{v}");
    assert_eq!(names(&w.dir.path().join("backups")), ["day"]);
    let (s, v) = admin(&w.api, "POST", "/v1/admin/tenants", None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(tenants(&w).0, before.0 + 1);
}
