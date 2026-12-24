//! How many tenant outboxes stay open, from the process's file descriptors.

use musubi_store_sqlite::acceptlog::{OPEN_OUTBOXES, WAITING_OUTBOXES};

use crate::config::Config;
use crate::{CONCURRENCY, OPEN_TENANTS};

/// One open outbox: the applier's writer and the accept path's reader, each
/// with the file, its `-wal` and its `-shm`.
const PER_OUTBOX: usize = 6;
/// One closed outbox that waits for its WAL to be folded: only the writer.
const PER_WAITING: usize = 3;
/// One tenant the storage keeps open: `main.db` with its writer and idle
/// readers, and a reader of the outbox.
const PER_TENANT: usize = 16;
/// Closing an outbox is cheap, so more than this only takes memory.
const MOST: usize = 1024;

/// `open_outboxes` of the configuration, else what the soft limit of open
/// files leaves beside the storage and the connections: from
/// [`OPEN_OUTBOXES`] (also when the limit is not known) to [`MOST`].
pub(crate) fn open_outboxes(c: &Config) -> usize {
    let limit = std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|l| soft_limit(&l));
    let (open, room) = choose(c.open_outboxes.map(|n| n.get()), limit);
    match room {
        Some(room) if open > room => tracing::warn!(
            open_outboxes = open,
            room,
            limit,
            "the open-files limit has no room for the outboxes kept open: raise it (nofile), or \
             a node with many tenants runs out of files"
        ),
        _ => tracing::info!(open_outboxes = open, "outboxes kept open"),
    }
    open
}

/// The number of outboxes, and how many `limit` has room for.
fn choose(configured: Option<usize>, limit: Option<usize>) -> (usize, Option<usize>) {
    let others = OPEN_TENANTS * PER_TENANT + 2 * CONCURRENCY + WAITING_OUTBOXES * PER_WAITING;
    let room = limit.map(|l| l.saturating_sub(others) / PER_OUTBOX);
    let fitting = room.map_or(OPEN_OUTBOXES, |r| r.clamp(OPEN_OUTBOXES, MOST));
    (configured.unwrap_or(fitting), room)
}

/// The soft limit in the text of `/proc/self/limits` (proc_pid_limits(5)).
fn soft_limit(limits: &str) -> Option<usize> {
    let row = limits
        .lines()
        .find_map(|l| l.strip_prefix("Max open files"))?;
    match row.split_whitespace().next()? {
        "unlimited" => Some(usize::MAX),
        n => n.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_of_open_files_sets_the_default() {
        for (limit, want, short) in [
            (256, 64, true),
            (1024, 64, true),
            (1946, 64, true),
            (1947, 64, false),
            (2048, 80, false),
            (4096, 422, false),
            (65_536, 1024, false),
            (usize::MAX, 1024, false),
        ] {
            let (open, room) = choose(None, Some(limit));
            assert_eq!(open, want, "limit {limit}");
            assert_eq!(open > room.unwrap(), short, "limit {limit}");
        }
        assert_eq!(choose(None, None), (64, None));
        assert_eq!(choose(Some(500), Some(4096)), (500, Some(422)));
    }

    #[test]
    fn soft_limit_is_read_from_proc() {
        let row = |v: &str| {
            format!(
                "Limit                     Soft Limit           Hard Limit           Units     \n\
                 Max processes             7                    8                    processes \n\
                 Max open files            {v}                 524288               files     \n"
            )
        };
        assert_eq!(soft_limit(&row("1024")), Some(1024));
        assert_eq!(soft_limit(&row("unlimited")), Some(usize::MAX));
        assert_eq!(soft_limit(&row("many")), None);
        assert_eq!(soft_limit("Max processes 7 8 processes\n"), None);
        #[cfg(target_os = "linux")]
        assert!(soft_limit(&std::fs::read_to_string("/proc/self/limits").unwrap()).is_some());
    }
}
