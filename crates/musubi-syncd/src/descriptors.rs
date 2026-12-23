//! How many tenant outboxes stay open, from the process's file descriptors.

use musubi_store_sqlite::acceptlog::OPEN_OUTBOXES;

use crate::config::Config;
use crate::{CONCURRENCY, OPEN_TENANTS};

/// One open outbox: the applier's writer and the accept path's reader, each
/// with the file, its `-wal` and its `-shm`.
const PER_OUTBOX: usize = 6;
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
    let fitting = limit.map_or(OPEN_OUTBOXES, fitting);
    let open = c.open_outboxes.map_or(fitting, |n| n.get());
    if open > fitting {
        tracing::warn!(
            open_outboxes = open,
            fitting,
            "open_outboxes is more than the open-files limit leaves room for: raise the limit"
        );
    } else {
        tracing::info!(open_outboxes = open, "outboxes kept open");
    }
    open
}

fn fitting(limit: usize) -> usize {
    let others = OPEN_TENANTS * PER_TENANT + 2 * CONCURRENCY;
    (limit.saturating_sub(others) / PER_OUTBOX).clamp(OPEN_OUTBOXES, MOST)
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
        for (limit, want) in [
            (256, 64),
            (1024, 64),
            (2048, 85),
            (4096, 426),
            (65_536, 1024),
            (usize::MAX, 1024),
        ] {
            assert_eq!(fitting(limit), want, "limit {limit}");
        }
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
