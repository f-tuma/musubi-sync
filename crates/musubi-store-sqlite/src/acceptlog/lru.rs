//! Open outbox connections, bounded (plan 3.3): the applier keeps its writers
//! in one, the accept path its readers in another.

use std::collections::HashMap;

use musubi_model::TenantId;

use crate::outbox::Outbox;

/// Up to `cap` open outboxes (at least one); one more closes the least
/// recently used.
pub(super) struct Lru {
    cap: usize,
    tick: u64,
    open: HashMap<TenantId, (u64, Outbox)>,
}

impl Lru {
    pub(super) fn new(cap: usize) -> Lru {
        Lru {
            cap: cap.max(1),
            tick: 0,
            open: HashMap::new(),
        }
    }

    pub(super) fn get(&mut self, t: TenantId) -> Option<&mut Outbox> {
        self.tick += 1;
        let (used, o) = self.open.get_mut(&t)?;
        *used = self.tick;
        Some(o)
    }

    pub(super) fn contains(&self, t: TenantId) -> bool {
        self.open.contains_key(&t)
    }

    pub(super) fn take(&mut self, t: TenantId) -> Option<Outbox> {
        self.open.remove(&t).map(|(_, o)| o)
    }

    /// Keeps `o` open for `t`. Returns the outbox it pushed out, for the
    /// caller to close outside its lock, and its tenant.
    #[must_use]
    pub(super) fn put(&mut self, t: TenantId, o: Outbox) -> Option<(TenantId, Outbox)> {
        self.tick += 1;
        self.open.insert(t, (self.tick, o));
        if self.open.len() <= self.cap {
            return None;
        }
        let oldest = self.open.iter().min_by_key(|(_, (used, _))| *used);
        let oldest = oldest.map(|(&t, _)| t)?;
        self.take(oldest).map(|o| (oldest, o))
    }
}
