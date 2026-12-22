//! The start-up checks of the accept log (docs/plan/phase3.md 3.2 point 6 and
//! 8), made while recovery reads the log and before it cuts anything.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use musubi_model::TenantId;
use musubi_model::store::CmdKind;

use super::AcceptLogError;
use super::accept::outbox_path;
use super::recover::{Found, Record};
use crate::lost::LostOutboxes;
use crate::outbox::{IdemHit, Outbox, OutboxMeta};

/// What the start needs to know of a segment's records above the restore marker.
#[derive(Default)]
pub(super) struct SegUse {
    /// Their tenants.
    pub tenants: HashSet<TenantId>,
    /// One of them is not in its live tenant's outbox yet.
    pub replay: bool,
}

/// The tenants to replay, and the use of each segment by first position.
type Checked = (HashMap<TenantId, OutboxMeta>, HashMap<u64, SegUse>);

/// Sees every record of the log once, in order, and keeps none: of a record
/// still to be applied only its idempotency key and position.
pub(super) struct StartCheck<'a> {
    metas: HashMap<TenantId, OutboxMeta>,
    live: &'a HashSet<TenantId>,
    tombs: &'a HashSet<TenantId>,
    /// The restore marker.
    r: u64,
    segs: HashMap<u64, SegUse>,
    keys: HashMap<TenantId, HashMap<String, u64>>,
    /// The first record that failed of each tenant, in log order; nothing of
    /// the tenant after it is looked at.
    failed: Vec<(TenantId, AcceptLogError)>,
}

impl<'a> StartCheck<'a> {
    /// `metas` has every tenant of `live` whose outbox is not lost, `tombs`
    /// every deleted one with a tombstone.
    pub(super) fn new(
        metas: HashMap<TenantId, OutboxMeta>,
        live: &'a HashSet<TenantId>,
        tombs: &'a HashSet<TenantId>,
        r: u64,
    ) -> Self {
        StartCheck {
            metas,
            live,
            tombs,
            r,
            segs: HashMap::new(),
            keys: HashMap::new(),
            failed: Vec::new(),
        }
    }

    /// The next record, of the segment starting at `seg`: above the marker
    /// its tenant is known, and a key still to be applied is unique in the log.
    pub(super) fn record(&mut self, seg: u64, rec: Record) {
        let (tenant, pos) = (rec.cmd.tenant, rec.pos.0);
        if pos <= self.r || self.failed.iter().any(|f| f.0 == tenant) {
            return;
        }
        let meta = self.metas.get(&tenant);
        if !self.live.contains(&tenant) && !self.tombs.contains(&tenant) {
            let e = AcceptLogError::UnknownTenant { tenant, pos };
            self.failed.push((tenant, e));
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
                let e = AcceptLogError::DuplicateIdemKey {
                    tenant,
                    key: idem_key,
                    first,
                    second: pos,
                };
                self.failed.push((tenant, e));
                return;
            }
            keys.insert(idem_key, pos);
        }
    }

    /// The checks that need the whole log: positions against the outboxes and
    /// the marker, then the first record that failed, then the keys against
    /// the tenants' outboxes. A tenant whose outbox turns out to be emptied
    /// ([`LostOutboxes::is_emptied`]) is left out.
    pub(super) fn finish(
        mut self,
        found: &Found,
        tenants: &Path,
        lost: &LostOutboxes,
    ) -> Result<Checked, AcceptLogError> {
        // Without a kept segment the new one starts the log.
        let first = found.segments.first().map_or(found.head + 1, |s| s.0);
        let kept = first..=found.head;
        let mut emptied = HashSet::new();
        self.metas.retain(|&t, m| {
            let main = tenants.join(t.to_string()).join("main.db");
            let gone = lost.is_emptied(t, &main, m.applied, &kept);
            if gone {
                emptied.insert(t);
            }
            !gone
        });
        check_positions(&self.metas, found.head, self.r, first)?;
        let mut failed = self.failed.into_iter();
        if let Some((_, e)) = failed.find(|(t, _)| !emptied.contains(t)) {
            return Err(e);
        }
        for (tenant, keys) in self.keys {
            if emptied.contains(&tenant) {
                continue;
            }
            let ob = Outbox::open(&outbox_path(tenants, tenant))?;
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
        Ok((self.metas, self.segs))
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
