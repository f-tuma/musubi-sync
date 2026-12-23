//! The accept state per tenant (plan 3.3): the idempotency keys on their way
//! to the outboxes, one lock per tenant, and the readers for the rest.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use musubi_model::TenantId;
use musubi_model::store::Pos;

use super::AcceptLogError;
use super::accept::{lock, outbox_path};
use super::lru::Lru;
use crate::outbox::{IdemHit, Outbox};

/// Keys of submitted `Accept` records whose outbox commit is not done yet,
/// with their position and request hash.
pub(super) type Keys = HashMap<String, (Pos, [u8; 32])>;

pub(super) struct Slots {
    tenants: PathBuf,
    /// Only tenants with a pending key or a caller inside [`Slots::with`].
    slots: Mutex<HashMap<TenantId, Arc<Mutex<Keys>>>>,
    /// Read connections for [`Slots::lookup`].
    readers: Mutex<Lru>,
}

impl Slots {
    pub(super) fn new(tenants: PathBuf, open_outboxes: usize) -> Slots {
        Slots {
            tenants,
            slots: Mutex::default(),
            readers: Mutex::new(Lru::new(open_outboxes)),
        }
    }

    /// Runs `f` under the lock of `t`: callers of different tenants never
    /// wait for each other.
    pub(super) fn with<R>(&self, t: TenantId, f: impl FnOnce(&mut Keys) -> R) -> R {
        let slot = lock(&self.slots).entry(t).or_default().clone();
        let r = f(&mut lock(&slot));
        let mut slots = lock(&self.slots);
        // Two owners are the map and this call, and a third needs the map's
        // lock: nobody else holds or waits for the slot.
        if Arc::strong_count(&slot) == 2 && lock(&slot).is_empty() {
            slots.remove(&t);
        }
        // Before the map's lock goes, or the last caller still counts this one.
        drop(slot);
        r
    }

    /// Who holds `key` in the outbox of `t`. Called under the lock of `t`,
    /// which makes the reader this caller's alone while it is out of the LRU.
    pub(super) fn lookup(&self, t: TenantId, key: &str) -> Result<Option<IdemHit>, AcceptLogError> {
        let open = lock(&self.readers).take(t);
        let reader = match open {
            Some(r) => r,
            None => {
                let path = outbox_path(&self.tenants, t);
                // No outbox yet: nothing of the tenant was applied, its keys are all pending.
                if !path.exists() {
                    return Ok(None);
                }
                Outbox::open_reader(&path)?
            }
        };
        let hit = reader.idem_lookup(key)?;
        let evicted = lock(&self.readers).put(t, reader);
        drop(evicted);
        Ok(hit)
    }

    /// Closes the reader of `t`, after the calls that use it.
    pub(super) fn close_reader(&self, t: TenantId) {
        self.with(t, |_| {
            let open = lock(&self.readers).take(t);
            drop(open);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot lives while its tenant has a pending key or a caller, so a
    /// tenant nothing is accepted for costs no memory.
    #[test]
    fn a_slot_goes_with_its_last_key() {
        let s = Slots::new(PathBuf::new(), 1);
        let t = TenantId::from_u128(1);
        s.with(t, |_| {
            s.with(TenantId::from_u128(2), |_| ());
            assert_eq!(lock(&s.slots).len(), 1);
        });
        assert!(lock(&s.slots).is_empty());
        s.with(t, |keys| keys.insert("k".into(), (Pos(1), [0; 32])));
        s.with(t, |keys| assert!(keys.contains_key("k")));
        s.with(t, |keys| keys.remove("k"));
        assert!(lock(&s.slots).is_empty());
        // Callers leaving together: the last one out removes the slot.
        std::thread::scope(|th| {
            for _ in 0..8 {
                th.spawn(|| (0..5_000).for_each(|_| s.with(t, |_| ())));
            }
        });
        assert!(lock(&s.slots).is_empty());
    }
}
