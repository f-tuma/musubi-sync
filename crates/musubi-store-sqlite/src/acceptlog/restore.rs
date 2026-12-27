//! The log side of `musubi-syncd restore` (docs/plan/phase3.md 3.5): the
//! restore marker `R`, the keys the restore loses and the log the node goes
//! on with.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use musubi_model::TenantId;
use musubi_model::store::{CmdKind, Pos};

use super::{AcceptLog, AcceptLogError, Options, Record, recover};

/// The gap above every position a backup knows when the log is missing: it
/// covers what the node acknowledged after the backup.
// shortcut: a node that acknowledged more than 2^40 positions after the backup it is restored from (3.5 years at 10,000 accepts a second) could hand out one of them again, and nothing detects it; replace the gap with a restore epoch in the high bits of `Pos` (plan 3.5) once a node accepts at a rate that makes that interval plausible.
pub const RESTORE_GAP: u64 = 1 << 40;

/// What the restore knows.
pub struct Restore {
    /// The node's accept-log directory.
    pub dir: PathBuf,
    /// The backup's `backup_log_head` ([`crate::backup`]).
    pub backup_log_head: u64,
    /// Every restored tenant with its outbox's `meta.applied`.
    pub applied: Vec<(TenantId, u64)>,
    /// Set a log behind the backup aside instead of failing.
    pub discard_log: bool,
    /// Names the discarded directory.
    pub now: Timestamp,
}

/// The marker to write.
#[derive(Debug)]
pub struct RestoreMarker {
    /// `R`: `meta.restored_at_pos` and the restored outboxes' `applied`.
    pub r: Pos,
    /// `meta.accept_log_id` the node goes on with.
    pub log_id: u64,
    /// Per tenant, the `Accept` keys with positions in (`restored_from`, `R`]
    /// that are still in the log: a key whose record went with a deleted
    /// segment is not known, and a retry of it is a new mutation.
    pub lost: HashMap<TenantId, Vec<(String, Pos)>>,
    /// The first position `lost` covers: the log's first record, `r + 1`
    /// without a record or a log. Below it, whose a position was is not known.
    pub known_from: Pos,
    /// `lost` has every key accepted since the backup: the log reaches back to
    /// what each restored outbox had applied.
    pub keys_complete: bool,
    /// Where a log behind the backup went.
    pub discarded: Option<PathBuf>,
}

/// The id and head of the log in `dir`, read without writing anything; `None`
/// without a segment.
pub fn log_head(dir: &Path) -> Result<Option<(u64, Pos)>, AcceptLogError> {
    recover::log_id_of(dir)?
        .map(|id| {
            let opening = AcceptLog::read(Options::new(dir, id), &mut |_, _| {})?;
            Ok((id, Pos(opening.found.head)))
        })
        .transpose()
}

/// What the log has of one tenant ([`log_keys`]).
pub(crate) struct LogKeys {
    /// The first position the log still has, `head + 1` without a record.
    pub first: u64,
    /// The last position, 0 for a node without a log.
    pub head: u64,
    /// The tenant's `Accept` keys.
    pub keys: Vec<(String, Pos)>,
}

/// The keys of tenant `t` in the log `id` in `dir`. Recovery is finished
/// first, so the head is durable before anything is written that names it.
pub(crate) fn log_keys(
    dir: &Path,
    id: Option<u64>,
    t: TenantId,
) -> Result<LogKeys, AcceptLogError> {
    if recover::list_segments(dir)?.is_empty() {
        return Ok(LogKeys {
            first: 1,
            head: 0,
            keys: Vec::new(),
        });
    }
    let id = id.ok_or_else(|| AcceptLogError::UnnamedLog(dir.to_owned()))?;
    let mut first = None;
    let mut keys = Vec::new();
    let mut visit = |_, r: Record| {
        first.get_or_insert(r.pos.0);
        if r.cmd.tenant == t
            && let CmdKind::Accept { idem_key, .. } = r.cmd.kind
        {
            keys.push((idem_key, r.pos));
        }
    };
    let (log, rec) = AcceptLog::read(Options::new(dir, id), &mut visit)?.start(None)?;
    log.close()?;
    Ok(LogKeys {
        first: first.unwrap_or(rec.head + 1),
        head: rec.head,
        keys,
    })
}

/// Computes `R` (plan 3.5). An existing log is first read, writing nothing:
/// behind the backup it is `LogBehindBackup`, or with `discard_log` it is
/// renamed aside to `<dir>.discarded-<seconds>` and counts as missing, as
/// does a log damaged beyond the crash model with `discard_log` (without it
/// the damage is the error). Otherwise recovery is finished (cut, seal, new
/// segment: the head is durable before `R` is written) and `R` = its head. A
/// missing log gives `R` = max(`backup_log_head`, every `applied`) +
/// [`RESTORE_GAP`] and a new log whose first segment starts at `R + 1`.
pub fn restore_log(o: &Restore) -> Result<RestoreMarker, AcceptLogError> {
    let needed = o
        .applied
        .iter()
        .map(|&(_, a)| a)
        .fold(o.backup_log_head, u64::max);
    let from: HashMap<TenantId, u64> = o.applied.iter().copied().collect();
    let mut first = None;
    let mut lost: HashMap<TenantId, Vec<(String, Pos)>> = HashMap::new();
    let mut visit = |_, r: Record| {
        first.get_or_insert(r.pos);
        if let (Some(&applied), CmdKind::Accept { idem_key, .. }) =
            (from.get(&r.cmd.tenant), r.cmd.kind)
            && r.pos.0 > applied
        {
            lost.entry(r.cmd.tenant)
                .or_default()
                .push((idem_key, r.pos));
        }
    };
    let read = recover::log_id_of(&o.dir).and_then(|id| {
        id.map(|id| Ok((id, AcceptLog::read(Options::new(&o.dir, id), &mut visit)?)))
            .transpose()
    });
    let behind = match read {
        Ok(None) => None,
        Ok(Some((log_id, opening))) if opening.found.head >= needed => {
            let (log, rec) = opening.start(None)?;
            log.close()?;
            let known_from = first.unwrap_or(Pos(rec.head + 1));
            return Ok(RestoreMarker {
                r: Pos(rec.head),
                log_id,
                lost,
                known_from,
                keys_complete: o.applied.iter().all(|&(_, a)| known_from.0 <= a + 1),
                discarded: None,
            });
        }
        Ok(Some((_, opening))) => Some(AcceptLogError::LogBehindBackup {
            head: opening.found.head,
            needed,
        }),
        Err(
            e @ (AcceptLogError::DamagedSegment { .. }
            | AcceptLogError::DamagedAckedBatch { .. }
            | AcceptLogError::TailTooLong { .. }
            | AcceptLogError::Gap { .. }
            | AcceptLogError::Version { .. }
            | AcceptLogError::ForeignLog { .. }),
        ) => Some(e),
        Err(e) => return Err(e),
    };
    let mut discarded = None;
    if let Some(e) = behind {
        if !o.discard_log {
            return Err(e);
        }
        tracing::warn!("setting the accept log aside: {e}");
        let mut name = o.dir.file_name().unwrap_or_default().to_owned();
        name.push(format!(".discarded-{}", o.now.as_second()));
        let aside = o.dir.with_file_name(name);
        std::fs::rename(&o.dir, &aside)?;
        if let Some(parent) = o.dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::sync_dir(parent)?;
        }
        discarded = Some(aside);
    }
    let r = needed + RESTORE_GAP;
    let log_id = super::random_id()?;
    let mut lo = Options::new(&o.dir, log_id);
    lo.first_pos = Pos(r + 1);
    AcceptLog::open(lo)?.0.close()?;
    Ok(RestoreMarker {
        r: Pos(r),
        log_id,
        lost: HashMap::new(),
        known_from: Pos(r + 1),
        keys_complete: false,
        discarded,
    })
}
