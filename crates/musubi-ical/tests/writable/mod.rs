//! The items a write sets in full.

use musubi_model::contact::NameComponentKind;
use musubi_model::{CalendarTask, ContactCard};

/// `c` without the `N` components a vCard keeps as read but no write sets:
/// surname2 and generation, past the five of vCard 3.0.
pub fn contact(mut c: ContactCard) -> ContactCard {
    if let Some(n) = &mut c.name {
        n.components.retain(|p| {
            !matches!(
                p.kind,
                NameComponentKind::Surname2 | NameComponentKind::Generation
            )
        });
    }
    c
}

/// `t` without an effort beside its due: a VTODO holds `DUE` or `DURATION`,
/// not both (RFC 5545 3.6.2), and a write never makes the pair.
pub fn task(mut t: CalendarTask) -> CalendarTask {
    if t.due.is_some() {
        t.estimated_duration = None;
    }
    t
}
