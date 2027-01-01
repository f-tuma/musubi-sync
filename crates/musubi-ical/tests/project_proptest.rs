//! `project`, `encode` and `lift` of the iCalendar and vCard codecs (CalDAV,
//! CardDAV and iCloud) keep the laws of `musubi_testkit::laws::Laws`
//! for any canonical document: what `project` keeps, `encode` writes, and a
//! read lifts to exactly the change.

use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::{Contact, Event, Task};
use musubi_testkit::canonical;
use musubi_testkit::laws::Laws;
use proptest::prelude::*;

mod writable;

fn events() -> Laws<Event, IcalCodec> {
    Laws::new(|raw| raw)
}

fn tasks() -> Laws<Task, IcalCodec> {
    Laws::new(|raw| raw)
}

fn contacts() -> Laws<Contact, VCardCodec> {
    Laws::new(|raw| raw)
}

proptest! {
    #[test]
    fn event_project_is_idempotent(c in canonical::event()) {
        events().idempotent(&c)?;
    }

    #[test]
    fn event_create_is_total(c in canonical::event()) {
        events().create(&c)?;
    }

    #[test]
    fn event_update_is_total(a in canonical::event(), mut b in canonical::event()) {
        b.uid = a.uid.clone();
        // A moved series with an override that stays as it was is refused:
        // it is keyed by an old occurrence time (`patch_golden.rs`).
        let overrides = |e: &musubi_model::CalendarEvent| {
            <IcalCodec as musubi_model::write::CodecWrite<Event>>::project(e).recurrence_overrides
        };
        let again = overrides(&b);
        prop_assume!(overrides(&a).iter().all(|(k, v)| again.get(k) != Some(v)));
        events().update(&a, &b)?;
    }

    #[test]
    fn task_project_is_idempotent(c in canonical::task()) {
        tasks().idempotent(&c)?;
    }

    #[test]
    fn task_create_is_total(c in canonical::task().prop_map(writable::task)) {
        tasks().create(&c)?;
    }

    #[test]
    fn task_update_is_total(
        a in canonical::task().prop_map(writable::task),
        mut b in canonical::task().prop_map(writable::task),
    ) {
        b.uid = a.uid.clone();
        let overrides = |t: &musubi_model::CalendarTask| {
            <IcalCodec as musubi_model::write::CodecWrite<Task>>::project(t).recurrence_overrides
        };
        let again = overrides(&b);
        prop_assume!(overrides(&a).iter().all(|(k, v)| again.get(k) != Some(v)));
        tasks().update(&a, &b)?;
    }

    #[test]
    fn contact_project_is_idempotent(c in canonical::contact()) {
        contacts().idempotent(&c)?;
    }

    #[test]
    fn contact_create_is_total(c in canonical::contact().prop_map(writable::contact)) {
        contacts().create(&c)?;
    }

    #[test]
    fn contact_update_is_total(
        a in canonical::contact().prop_map(writable::contact),
        mut b in canonical::contact().prop_map(writable::contact),
    ) {
        b.uid = a.uid.clone();
        contacts().update(&a, &b)?;
    }
}
