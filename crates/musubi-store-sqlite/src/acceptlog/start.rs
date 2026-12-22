//! The start-up checks of the accept log (docs/plan/phase3.md 3.2 point 6 and
//! 8), made while recovery reads the log and before it cuts anything.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use musubi_model::TenantId;
use musubi_model::store::CmdKind;

use super::AcceptLogError;
use super::accept::outbox_path;
use super::recover::{Found, Record};
use crate::outbox::{IdemHit, Outbox, OutboxMeta};

/// What the start needs to know of a segment's records above the restore marker.
#[derive(Default)]
pub(super) struct SegUse {
    /// Their tenants.
    pub tenants: HashSet<TenantId>,
    /// One of them is not in its live tenant's outbox yet.
    pub replay: bool,
}

/// Sees every record of the log once, in order, and keeps none: of a record
/// still to be applied only its idempotency key and position.
pub(super) struct StartCheck<'a> {
    metas: &'a HashMap<TenantId, OutboxMeta>,
    tombs: &'a HashSet<TenantId>,
    /// The restore marker.
    r: u64,
    segs: HashMap<u64, SegUse>,
    keys: HashMap<TenantId, HashMap<String, u64>>,
    /// The first record that failed; nothing after it is looked at.
    error: Option<AcceptLogError>,
}

impl<'a> StartCheck<'a> {
    /// `metas` has every live tenant, `tombs` every deleted one with a tombstone.
    pub(super) fn new(
        metas: &'a HashMap<TenantId, OutboxMeta>,
        tombs: &'a HashSet<TenantId>,
        r: u64,
    ) -> Self {
        StartCheck {
            metas,
            tombs,
            r,
            segs: HashMap::new(),
            keys: HashMap::new(),
            error: None,
        }
    }

    /// The next record, of the segment starting at `seg`: above the marker
    /// its tenant is known, and a key still to be applied is unique in the log.
    pub(super) fn record(&mut self, seg: u64, rec: Record) {
        if self.error.is_some() || rec.pos.0 <= self.r {
            return;
        }
        let (tenant, pos) = (rec.cmd.tenant, rec.pos.0);
        let meta = self.metas.get(&tenant);
        if meta.is_none() && !self.tombs.contains(&tenant) {
            self.error = Some(AcceptLogError::UnknownTenant { tenant, pos });
            return;
        }
        let u = self.segs.entry(seg).or_default();
        u.tenants.insert(tenant);
        if meta.is_none_or(|m| pos <= m.applied) {
            return;
        }
        u.replay = true;
        if let CmdKind::Accept { idem_key, .. } = rec.cmd.kind {
            let keys = self.keys.entry(tenant).or_default();
            if let Some(&first) = keys.get(&idem_key) {
                self.error = Some(AcceptLogError::DuplicateIdemKey {
                    tenant,
                    key: idem_key,
                    first,
                    second: pos,
                });
                return;
            }
            keys.insert(idem_key, pos);
        }
    }

    /// The checks that need the whole log: positions against the outboxes and
    /// the marker, then the first record that failed, then the keys against
    /// the tenants' outboxes. Returns the use of each segment by first position.
    pub(super) fn finish(
        self,
        found: &Found,
        tenants: &Path,
    ) -> Result<HashMap<u64, SegUse>, AcceptLogError> {
        // Without a kept segment the new one starts the log.
        let first = found.segments.first().map_or(found.head + 1, |s| s.0);
        check_positions(self.metas, found.head, self.r, first)?;
        if let Some(e) = self.error {
            return Err(e);
        }
        for (tenant, keys) in self.keys {
            let path = outbox_path(tenants, tenant);
            // No outbox yet: it holds no key.
            if !path.exists() {
                continue;
            }
            let ob = Outbox::open(&path)?;
            for (key, second) in keys {
                if let Some(IdemHit::Mutation { pos, .. }) = ob.idem_lookup(&key)?
                    && pos.0 != second
                {
                    return Err(AcceptLogError::DuplicateIdemKey {
                        tenant,
                        key,
                        first: pos.0,
                        second,
                    });
                }
            }
        }
        Ok(self.segs)
    }
}

/// Plan 3.2 point 6 and 8 against the outboxes' `meta.applied`.
fn check_positions(
    metas: &HashMap<TenantId, OutboxMeta>,
    head: u64,
    r: u64,
    first: u64,
) -> Result<(), AcceptLogError> {
    let mut max_applied = 0;
    for (&tenant, m) in metas {
        if m.applied > head {
            return Err(AcceptLogError::OutboxAheadOfLog {
                tenant,
                applied: m.applied,
                head,
            });
        }
        // 0 is an outbox that never applied anything; the barrier raises every other one past each deleted segment.
        if m.applied > 0 && m.applied + 1 < first {
            return Err(AcceptLogError::OutboxBehindLog {
                tenant,
                applied: m.applied,
                first,
            });
        }
        max_applied = max_applied.max(m.applied);
    }
    if head < r {
        return Err(AcceptLogError::LogBehindRestore {
            head,
            restored_at_pos: r,
        });
    }
    let next = head.max(r).max(max_applied) + 1;
    if next != head + 1 {
        return Err(AcceptLogError::PositionInvariant { next, head });
    }
    Ok(())
}
