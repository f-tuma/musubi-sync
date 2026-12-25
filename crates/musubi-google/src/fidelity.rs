//! What CalDAV and CardDAV keep of each field per kind, derived from the
//! codecs' projections over the shared probes ([`musubi_model::fidelity`]).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use musubi_model::capability::Fidelity;
use musubi_model::fidelity::derive;
use musubi_model::write::CodecWrite;
use musubi_model::{Contact, EntityKind, Event, Task};

use crate::{GoogleCodec, PeopleCodec, TasksCodec};

type Table = BTreeMap<String, Fidelity>;

/// The tables, derived once. A projection that cannot run the probes is a
/// defect of this crate, caught by the tests below.
static TABLES: LazyLock<[Table; 3]> = LazyLock::new(|| {
    let table = |t: Result<Table, String>| t.unwrap_or_else(|e| panic!("fidelity: {e}"));
    [
        table(derive(
            EntityKind::Event,
            <GoogleCodec as CodecWrite<Event>>::project,
        )),
        table(derive(
            EntityKind::Task,
            <TasksCodec as CodecWrite<Task>>::project,
        )),
        table(derive(
            EntityKind::Contact,
            <PeopleCodec as CodecWrite<Contact>>::project,
        )),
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
    use musubi_model::capability::Fidelity::{Approximate, Missing};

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
        lossy(
            EntityKind::Event,
            &[
                // Relative to the start, popup or e-mail.
                ("alerts", Approximate),
                // One free-text location.
                ("locations", Approximate),
                // Only "optional"; no chair or informational roles, no delegation.
                ("participants", Approximate),
                // `private` and `confidential` are both Private; no Secret.
                ("privacy", Approximate),
                // A time in a gap of the zone moves to its valid time.
                ("start", Approximate),
                // A cancelled event is a deleted one.
                ("status", Approximate),
                // No floating times: a floating timed event gets a zone.
                ("timeZone", Approximate),
            ],
        );
        lossy(
            EntityKind::Task,
            &[
                ("alerts", Missing),
                // A due day, no time.
                ("due", Approximate),
                ("estimatedDuration", Missing),
                ("keywords", Missing),
                ("locations", Missing),
                ("percentComplete", Missing),
                ("priority", Missing),
                // Needs action or completed.
                ("progress", Approximate),
                ("recurrenceOverrides", Missing),
                ("recurrenceRules", Missing),
                // The parent is set by a call of its own (a move).
                ("relatedTo", Missing),
                ("showWithoutTime", Missing),
                ("start", Missing),
                ("timeZone", Missing),
            ],
        );
        lossy(
            EntityKind::Contact,
            &[
                // One birthday; other anniversaries are dropped.
                ("anniversaries", Approximate),
                // People marks the primary entry itself: no `pref`.
                ("emails", Approximate),
                // A person, no organisation or location cards.
                ("kind", Missing),
                // Five name parts; no second surname or generation.
                ("name", Approximate),
                // One note.
                ("notes", Approximate),
                ("onlineServices", Missing),
                // One department.
                ("organizations", Approximate),
                // Google's own phone types.
                ("phones", Approximate),
                // Uploaded by a call of their own.
                ("photos", Missing),
            ],
        );
    }
}
