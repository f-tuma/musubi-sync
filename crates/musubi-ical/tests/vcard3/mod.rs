//! The contacts a vCard write sets in full.

use musubi_model::ContactCard;
use musubi_model::contact::NameComponentKind;

/// `c` without the `N` components a vCard keeps as read but no write sets:
/// surname2 and generation, past the five of vCard 3.0.
pub fn writable(mut c: ContactCard) -> ContactCard {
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
