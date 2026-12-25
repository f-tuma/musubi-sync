//! Tenant files as earlier binaries left them, for upgrade tests.

use std::path::Path;

/// Turns a tenant's `main.db` into the `MAIN_V4` file a binary before risk
/// R10's fix had: no `conflict_mutations`, so no conflict row names the
/// mutations it settles (docs/plan/phase3.md R10), no item versions, no
/// confirmed or refused deliveries, no pending exceptions, schema 4.
/// The next open migrates it to the last version.
///
/// # Panics
/// If the file cannot be opened or changed.
fn downgrade_to_main_v4(main_db: &Path) {
    let c = rusqlite::Connection::open(main_db).expect("open main.db");
    c.execute_batch(
        "DROP TABLE refused_deliveries;
         DROP TABLE pending_exceptions;
         DROP TABLE settled_deliveries;
         DROP INDEX items_check;
         ALTER TABLE items DROP COLUMN check_at;
         ALTER TABLE items DROP COLUMN versions;
         DROP TABLE conflict_mutations;
         UPDATE meta SET v = 4 WHERE k = 'schema';",
    )
    .expect("downgrade to MAIN_V4");
}

/// Turns a tenant's `main.db` into the `MAIN_V3` file a binary without writes
/// had: [`downgrade_to_main_v4`], then no projection watermark, provisional
/// items, delivered hashes or conflicts, schema 3. The next open migrates it
/// to the last version (docs/plan/phase3.md 4.2).
///
/// # Panics
/// If the file cannot be opened or changed.
pub fn downgrade_to_main_v3(main_db: &Path) {
    downgrade_to_main_v4(main_db);
    let c = rusqlite::Connection::open(main_db).expect("open main.db");
    c.execute_batch(
        "DROP TABLE conflicts;
         ALTER TABLE items DROP COLUMN provisional;
         ALTER TABLE placements DROP COLUMN delivered_hash;
         DELETE FROM meta WHERE k = 'projected';
         UPDATE meta SET v = 3 WHERE k = 'schema';",
    )
    .expect("downgrade to MAIN_V3");
}

/// Turns a tenant's `main.db` into the `MAIN_V2` file a binary without task
/// occurrences (K11) had: [`downgrade_to_main_v3`], then no task rows or
/// series spans, no `done` or `kind` column and their indexes, schema 2. The
/// next open migrates it to the last version (docs/plan/phase2.md 12.4).
///
/// # Panics
/// If the file cannot be opened or changed.
pub fn downgrade_to_main_v2(main_db: &Path) {
    downgrade_to_main_v3(main_db);
    let c = rusqlite::Connection::open(main_db).expect("open main.db");
    c.execute_batch(
        "DELETE FROM occurrences WHERE entity IN (SELECT id FROM entities WHERE kind = 'task');
         UPDATE entities SET series_first = NULL, series_last = NULL, indexed_until = NULL
           WHERE kind = 'task';
         DROP INDEX occurrences_kind_time;
         DROP INDEX occurrences_kind_long;
         ALTER TABLE occurrences DROP COLUMN kind;
         ALTER TABLE occurrences DROP COLUMN done;
         UPDATE meta SET v = 2 WHERE k = 'schema';",
    )
    .expect("downgrade to MAIN_V2");
}
