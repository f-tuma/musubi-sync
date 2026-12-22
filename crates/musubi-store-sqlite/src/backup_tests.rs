use jiff::Timestamp;
use musubi_model::ControlStore;

use super::*;
use crate::SqliteControl;
use crate::datadir::{RESTORE_IN_PROGRESS, RestoreError, Restored, restore};
use crate::outbox::Outbox;

const A: TenantId = TenantId::from_u128(0xA);
const B: TenantId = TenantId::from_u128(0xB);

/// The data directory `dir/node` with tenants A and B.
fn node(dir: &Path) -> (PathBuf, SqliteStorage) {
    let data = dir.join("node");
    let storage = SqliteStorage::new(&data, 1).unwrap();
    let control = SqliteControl::open(&data.join("control.db")).unwrap();
    for t in [A, B] {
        storage.create_tenant(t).unwrap();
        control.insert_tenant(t).unwrap();
    }
    (data, storage)
}

/// A complete backup of [`node`] in `dir/backup`, taken at log head 5.
fn complete(dir: &Path) -> PathBuf {
    let (data, storage) = node(dir);
    let to = dir.join("backup");
    assert_eq!(copy(&data, &storage, &to).unwrap().finish(5).unwrap(), 2);
    to
}

fn run_restore(data: &Path, from: &Path) -> std::result::Result<Restored, RestoreError> {
    let (lock, log) = (data.join("musubi.lock"), data.join("accept-log"));
    restore(data, &lock, from, &log, false, Timestamp::now())
}

/// Restores `from` into the interrupted restore `dir/data`, which must refuse
/// it and delete nothing.
fn refused(dir: &Path, from: &Path) -> BackupError {
    let data = dir.join("data");
    fs::create_dir_all(data.join("tenants")).unwrap();
    fs::write(data.join(RESTORE_IN_PROGRESS), "").unwrap();
    let e = run_restore(&data, from).unwrap_err();
    assert!(data.join("tenants").exists(), "nothing deleted: {e}");
    assert!(!data.join("accept-log").exists(), "no log started: {e}");
    fs::remove_dir_all(&data).unwrap();
    // An empty directory stays empty: no flag, no tenants.
    fs::create_dir(&data).unwrap();
    let e = run_restore(&data, from).unwrap_err();
    assert_eq!(fs::read_dir(&data).unwrap().count(), 0, "{e}");
    match e {
        RestoreError::Backup(e) => e,
        e => panic!("{e}"),
    }
}

fn tenant_dir(backup: &Path, t: TenantId) -> PathBuf {
    backup.join("tenants").join(t.to_string())
}

/// Sets a number in the `meta` table of the database at `db`.
fn set_meta(db: &Path, key: &str, v: i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)",
            rusqlite::params![key, v],
        )
        .unwrap();
}

/// Blocker B1 of the audit of 2026-12-22: `control.db` names A and B, only
/// A's `main.db` was copied. A restore brought B back without data and both
/// without their pending mutations, and reported success.
#[test]
fn a_backup_with_one_of_two_tenants_is_refused() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, _storage) = node(d.path());
    let from = d.path().join("backup");
    fs::create_dir_all(tenant_dir(&from, A)).unwrap();
    fs::copy(data.join("control.db"), from.join("control.db")).unwrap();
    fs::copy(
        tenant_dir(&data, A).join("main.db"),
        tenant_dir(&from, A).join("main.db"),
    )
    .unwrap();
    let e = refused(d.path(), &from);
    assert!(matches!(&e, BackupError::NoRecord(p) if *p == from), "{e}");
}

#[test]
fn a_complete_backup_restores_every_tenant() {
    let d = tempfile::TempDir::new().unwrap();
    let from = complete(d.path());
    assert!(!d.path().join("backup.partial").exists());
    let data = d.path().join("data");
    fs::create_dir(&data).unwrap();
    assert_eq!(run_restore(&data, &from).unwrap().tenants, 2);
    for t in [A, B] {
        assert!(tenant_dir(&data, t).join("main.db").exists());
        assert!(tenant_dir(&data, t).join("outbox.db").exists());
    }
    assert!(!data.join(RECORD).exists());
}

/// What a backup lost after it was complete is named, record or not.
#[test]
fn a_backup_with_something_missing_is_refused() {
    let d = tempfile::TempDir::new().unwrap();
    let from = complete(d.path());
    let aside = d.path().join("aside");
    let without = |path: &Path| {
        fs::rename(path, &aside).unwrap();
        let e = refused(d.path(), &from);
        fs::rename(&aside, path).unwrap();
        e
    };
    let e = without(&from.join(RECORD));
    assert!(matches!(&e, BackupError::NoRecord(p) if *p == from), "{e}");
    let e = without(&tenant_dir(&from, B));
    assert!(
        matches!(&e, BackupError::TenantWithoutData { tenant: B, path } if *path == tenant_dir(&from, B)),
        "{e}"
    );
    for file in [
        from.join("control.db"),
        tenant_dir(&from, A).join("main.db"),
        tenant_dir(&from, B).join("outbox.db"),
    ] {
        let e = without(&file);
        assert!(
            matches!(&e, BackupError::FileMissing(p) if *p == file),
            "{e}"
        );
    }
    let e = refused(d.path(), &d.path().join("nowhere"));
    assert!(matches!(e, BackupError::Io { .. }), "{e}");
    read(&from).unwrap();
}

/// A copy cut short in the middle of a file, one mixed from two backups and
/// one with a damaged byte.
#[test]
fn a_backup_that_is_not_what_its_record_says_is_refused() {
    let d = tempfile::TempDir::new().unwrap();
    let from = complete(d.path());
    for file in [
        from.join("control.db"),
        tenant_dir(&from, A).join("main.db"),
        tenant_dir(&from, B).join("outbox.db"),
    ] {
        let whole = fs::read(&file).unwrap();
        fs::write(&file, &whole[..whole.len() - 4096]).unwrap();
        let e = refused(d.path(), &from);
        assert!(
            matches!(&e, BackupError::Size { path, .. } if *path == file),
            "{e}"
        );
        let mut flipped = whole.clone();
        *flipped.last_mut().unwrap() ^= 1;
        fs::write(&file, flipped).unwrap();
        let e = refused(d.path(), &from);
        assert!(matches!(&e, BackupError::Content(p) if *p == file), "{e}");
        fs::write(&file, whole).unwrap();
    }

    // The same tenants a moment later, in files of the same size.
    let data = d.path().join("node");
    let storage = SqliteStorage::new(&data, 1).unwrap();
    set_meta(&tenant_dir(&data, A).join("main.db"), "projected", 0);
    let other = d.path().join("other");
    copy(&data, &storage, &other).unwrap().finish(5).unwrap();
    let main = tenant_dir(&from, A).join("main.db");
    let whole = fs::read(&main).unwrap();
    let mixed = fs::read(tenant_dir(&other, A).join("main.db")).unwrap();
    assert_eq!(mixed.len(), whole.len());
    fs::write(&main, mixed).unwrap();
    let e = refused(d.path(), &from);
    assert!(matches!(&e, BackupError::Content(p) if *p == main), "{e}");
    fs::write(&main, whole).unwrap();

    let stray = tenant_dir(&from, TenantId::from_u128(0xC));
    fs::create_dir(&stray).unwrap();
    let e = refused(d.path(), &from);
    assert!(
        matches!(&e, BackupError::UnlistedTenant(p) if *p == stray),
        "{e}"
    );
    fs::remove_dir(&stray).unwrap();

    let record = from.join(RECORD);
    let good = fs::read_to_string(&record).unwrap();
    let b = format!(",\"{B}\":");
    let cut = good.find(&b).unwrap();
    for bad in [
        String::new(),
        good[..good.len() / 2].to_owned(),
        good.replace("\"version\":1", "\"version\":2"),
        good.replace("\"version\":1", "\"version\":1,\"more\":0"),
        good.replace("\"backup_log_head\":5", "\"backup_log_head\":-5"),
        // Without B, and with another tenant than B.
        format!("{}}}}}}}", &good[..cut]),
        good.replace(&B.to_string(), &TenantId::from_u128(0xC).to_string()),
    ] {
        assert_ne!(bad, good);
        fs::write(&record, &bad).unwrap();
        let e = refused(d.path(), &from);
        assert!(
            matches!(&e, BackupError::BadRecord { path, .. } if *path == record),
            "{e}"
        );
    }
    fs::write(&record, good).unwrap();
    assert_eq!(read(&from).unwrap().backup_log_head, 5);
}

/// Until it is finished a backup does not have its name, and what is there
/// is refused. The next one to the same destination starts over.
#[test]
fn an_unfinished_backup_is_no_backup() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    let to = d.path().join("backups/new");
    let partial = d.path().join("backups/new.partial");
    let _killed = copy(&data, &storage, &to).unwrap();
    assert!(!to.exists());
    let e = refused(d.path(), &partial);
    assert!(matches!(e, BackupError::NoRecord(_)), "{e}");
    fs::write(partial.join(RECORD), "{").unwrap();
    copy(&data, &storage, &to).unwrap().finish(0).unwrap();
    assert!(!partial.exists());
    assert_eq!(read(&to).unwrap().tenants, [A, B]);
    let e = copy(&data, &storage, &to).unwrap_err();
    assert!(matches!(&e, BackupError::Exists(p) if *p == to), "{e}");
    assert!(!partial.exists());
}

/// What no backup wrote is not deleted, whatever its name.
#[test]
fn a_foreign_partial_directory_is_kept() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    let partial = d.path().join("backup.partial");
    let refuse = || {
        let e = copy(&data, &storage, &d.path().join("backup")).unwrap_err();
        assert!(
            matches!(&e, BackupError::PartialExists(p) if *p == partial),
            "{e}"
        );
    };
    fs::create_dir_all(partial.join("tenants")).unwrap();
    fs::write(partial.join("notes"), "mine").unwrap();
    refuse();
    assert_eq!(fs::read(partial.join("notes")).unwrap(), b"mine");
    fs::remove_dir_all(&partial).unwrap();
    std::os::unix::fs::symlink(&data, &partial).unwrap();
    refuse();
    assert!(data.join("control.db").exists());
}

/// A batch is applied before it is acknowledged, so a copied outbox can be
/// past the head read after it. The record covers it, and a restore without
/// the log starts above both.
#[test]
fn an_outbox_past_the_acknowledged_head_raises_the_backups_head() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    set_meta(&tenant_dir(&data, B).join("outbox.db"), "applied", 9);
    let to = d.path().join("backup");
    copy(&data, &storage, &to).unwrap().finish(5).unwrap();
    assert_eq!(read(&to).unwrap().backup_log_head, 9);
    let restored = d.path().join("data");
    fs::create_dir(&restored).unwrap();
    let done = run_restore(&restored, &to).unwrap();
    assert_eq!(done.marker.r.0, 9 + crate::acceptlog::RESTORE_GAP);
}

#[test]
fn a_destination_that_cannot_name_a_backup_is_refused() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    for to in [
        PathBuf::from("relative"),
        PathBuf::from("/"),
        d.path().join("x.partial"),
    ] {
        let e = copy(&data, &storage, &to).unwrap_err();
        assert!(matches!(e, BackupError::BadPath { .. }), "{e}");
    }
}

/// A live tenant without data fails the backup; the directory of a deleted
/// or half-created one is left out.
#[test]
fn a_backup_holds_exactly_the_tenants_of_control_db() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    storage.create_tenant(TenantId::from_u128(0xC)).unwrap();
    let to = d.path().join("backup");
    assert_eq!(copy(&data, &storage, &to).unwrap().finish(0).unwrap(), 2);
    assert_eq!(fs::read_dir(to.join("tenants")).unwrap().count(), 2);

    fs::remove_dir_all(tenant_dir(&data, B)).unwrap();
    let to = d.path().join("second");
    let e = copy(&data, &storage, &to).unwrap_err();
    assert!(
        matches!(&e, BackupError::TenantWithoutData { tenant: B, path } if *path == tenant_dir(&data, B)),
        "{e}"
    );
    assert!(!to.exists());
}

/// A tenant from before phase 3 never had an outbox and gets an empty one; one
/// whose outbox was lost fails the backup, also when an empty one replaced it.
#[test]
fn a_missing_outbox_is_not_skipped() {
    let d = tempfile::TempDir::new().unwrap();
    let (data, storage) = node(d.path());
    fs::remove_file(tenant_dir(&data, B).join("outbox.db")).unwrap();
    let lost = |name: &str| {
        let e = copy(&data, &storage, &d.path().join(name)).unwrap_err();
        assert!(
            matches!(
                &e,
                BackupError::Store {
                    source: StoreError::Corrupt(_),
                    ..
                }
            ) && e.to_string().contains("outbox.db was lost"),
            "{e}"
        );
    };
    lost("missing");
    let main = tenant_dir(&data, B).join("main.db");
    set_meta(&main, "projected", 3);
    Outbox::create(&tenant_dir(&data, B).join("outbox.db")).unwrap();
    lost("recreated");

    fs::remove_file(tenant_dir(&data, B).join("outbox.db")).unwrap();
    musubi_testkit::store::downgrade_to_main_v3(&main);
    let to = d.path().join("backup");
    copy(&data, &storage, &to).unwrap().finish(0).unwrap();
    let copied = Outbox::read_meta(&tenant_dir(&to, B).join("outbox.db")).unwrap();
    assert_eq!(copied.applied, 0);
}
