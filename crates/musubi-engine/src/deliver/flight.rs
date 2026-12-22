//! The writes on their way: what a page may list of our own before their
//! answers are recorded.

use std::collections::HashMap;

use musubi_model::patch;
use musubi_model::store::{DeliveryState, DueDelivery, Mutation, Pos};
use musubi_model::{PlacementId, Storage, StoreError, TenantId, TenantStore};

use super::{Seen, SentWrite, lock};
use crate::Engine;

/// The deliveries of a tenant this process knows more of than the outbox
/// may show: the target of a write on its way, `None` where none is.
pub(crate) struct InFlight(HashMap<(Pos, PlacementId), Option<patch::Map>>);

impl InFlight {
    /// What the write last sent for `outs` to one of `placements`, not known
    /// to be refused or answered, makes of the object ([`super::Sent`]), and
    /// the last mutation it carried; `None` for a delete or without such a
    /// write.
    pub(crate) fn target<T: TenantStore>(
        &self,
        s: &T,
        placements: &[PlacementId],
        outs: &[Mutation],
    ) -> Result<Option<(patch::Map, Pos)>, StoreError> {
        let mut last: Option<DueDelivery> = None;
        let mut mine: Option<&patch::Map> = None;
        let mut through = Pos(0);
        for m in outs {
            for r in s.deliveries_of(m.pos)? {
                if !placements.contains(&r.placement) {
                    continue;
                }
                match self.0.get(&(r.mutation, r.placement)) {
                    Some(Some(target)) => {
                        mine = mine.or(Some(target));
                        through = through.max(m.pos);
                        continue;
                    }
                    Some(None) => continue,
                    None => {}
                }
                let open = matches!(r.state, DeliveryState::Sent | DeliveryState::Uncertain);
                if !open || r.sent.is_none() {
                    continue;
                }
                through = through.max(m.pos);
                if last.as_ref().is_none_or(|l| l.sent_at < r.sent_at) {
                    last = Some(r);
                }
            }
        }
        if let Some(target) = mine {
            return Ok(Some((target.clone(), through)));
        }
        let Some((r, json)) = last.as_ref().and_then(|r| Some((r, r.sent.as_ref()?))) else {
            return Ok(None);
        };
        let w: SentWrite = serde_json::from_str(json).map_err(|e| {
            StoreError::Corrupt(format!("the `Sent` to placement {}: {e}", r.placement))
        })?;
        Ok(w.target.map(|t| (t, through)))
    }
}

impl<S: Storage + 'static> Engine<S> {
    /// The writes of `tenant` on their way now. Taken after the provider
    /// gave a page, it has every write that page can list.
    pub(crate) fn in_flight(&self, tenant: TenantId) -> InFlight {
        let seen = lock(&self.inner.delivery.seen);
        let mine = seen.iter().filter(|((t, ..), _)| *t == tenant);
        InFlight(
            mine.filter_map(|((_, m, p), s)| {
                let target = match s {
                    Seen::Sent {
                        clean: false,
                        write: Some(w),
                    } => w.target.clone(),
                    // It may have gone through: the outbox keeps the write.
                    Seen::Done(DeliveryState::Uncertain) => return None,
                    _ => None,
                };
                Some(((*m, *p), target))
            })
            .collect(),
        )
    }
}
