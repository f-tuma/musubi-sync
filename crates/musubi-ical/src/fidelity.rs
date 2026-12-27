//! What CalDAV and CardDAV keep of each field per kind, derived from the
//! codecs' projections over the shared probes ([`musubi_model::fidelity`]).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use musubi_model::EntityKind;
use musubi_model::capability::Fidelity;
use musubi_model::fidelity::derive;

type Table = BTreeMap<String, Fidelity>;

/// The tables, derived once. A projection that cannot run the probes is a
/// defect of this crate, caught by the tests below.
static TABLES: LazyLock<[Table; 3]> = LazyLock::new(|| {
    let table = |t: Result<Table, String>| t.unwrap_or_else(|e| panic!("fidelity: {e}"));
    [
        table(derive(EntityKind::Event, crate::ical::project::event)),
        table(derive(EntityKind::Task, crate::ical::project::task)),
        table(derive(EntityKind::Contact, crate::vcard::project::contact)),
    ]
});

/// What a CalDAV (events, tasks) or CardDAV (contacts) server keeps of each
/// field of `kind`; empty for contact groups, which have no probes.
pub fn fidelity(kind: EntityKind) -> Table {
    match kind {
        EntityKind::Event => TABLES[0].clone(),
        EntityKind::Task => TABLES[1].clone(),
        EntityKind::Contact => TABLES[2].clone(),
        _ => Table::new(),
    }
}

#[cfg(test)]
mod tests {
    use musubi_model::capability::Fidelity::Approximate;

    use super::*;

    /// The fields each kind does not keep as they are; every other probed
    /// field is exact.
    fn lossy(kind: EntityKind, want: &[(&str, Fidelity)]) {
        let t = fidelity(kind);
        assert!(!t.is_empty(), "{kind:?}");
        let got: Vec<(&str, Fidelity)> = t
            .iter()
            .filter(|(_, f)| **f != Fidelity::Exact)
            .map(|(k, f)| (k.as_str(), *f))
            .collect();
        assert_eq!(got, want, "{kind:?}");
    }

    #[test]
    fn every_kind_derives_its_table() {
        // One location; email alerts and attendees who are also chairs are
        // not kept as sent.
        lossy(
            EntityKind::Event,
            &[
                ("alerts", Approximate),
                ("locations", Approximate),
                ("participants", Approximate),
            ],
        );
        // Never beside a due (RFC 5545 3.6.2): a pair stays as read.
        lossy(EntityKind::Task, &[("estimatedDuration", Approximate)]);
        // N of vCard 3.0 has no place for surname2 and generation.
        lossy(EntityKind::Contact, &[("name", Approximate)]);
        assert!(fidelity(EntityKind::ContactGroup).is_empty());
    }
}
