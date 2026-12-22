//! `project`, `encode` and `lift` of the three Google codecs keep the laws
//! of `musubi_testkit::laws::Laws` for any canonical document: what
//! `project` keeps, `encode` writes, and a read lifts to exactly the change.

use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_model::patch::Map;
use musubi_model::remote::MediaType;
use musubi_model::{CalendarEvent, Contact, Event, Raw, Task};
use musubi_testkit::canonical;
use musubi_testkit::laws::Laws;
use proptest::prelude::*;
use serde_json::json;

/// The body of a create with the id Google assigns (events: the one the
/// adapter sends); nothing decodes without one.
fn with_id(raw: Raw, field: &str) -> Raw {
    let mut m: Map = serde_json::from_slice(&raw.body).expect("a JSON body");
    m.entry(field).or_insert_with(|| json!("assigned"));
    Raw {
        media_type: MediaType::Json,
        body: serde_json::to_vec(&m).expect("JSON"),
    }
}

/// A changed occurrence is an event of its own, the series' instance: it is
/// written once the series exists, so a create carries the series with its
/// excluded and added dates, and the changed occurrences follow.
fn series_alone(c: &CalendarEvent) -> CalendarEvent {
    let mut c = c.clone();
    c.recurrence_overrides
        .retain(|_, o| o.is_empty() || (o.len() == 1 && o.get("excluded") == Some(&json!(true))));
    c
}

fn events() -> Laws<Event, GoogleCodec> {
    let mut laws = Laws::new(|raw| with_id(raw, "id"));
    laws.first = series_alone;
    laws
}

fn tasks() -> Laws<Task, TasksCodec> {
    Laws::new(|raw| with_id(raw, "id"))
}

fn contacts() -> Laws<Contact, PeopleCodec> {
    Laws::new(|raw| with_id(raw, "resourceName"))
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
        events().update(&a, &b)?;
    }

    #[test]
    fn task_project_is_idempotent(c in canonical::task()) {
        tasks().idempotent(&c)?;
    }

    #[test]
    fn task_create_is_total(c in canonical::task()) {
        tasks().create(&c)?;
    }

    #[test]
    fn task_update_is_total(a in canonical::task(), b in canonical::task()) {
        tasks().update(&a, &b)?;
    }

    #[test]
    fn contact_project_is_idempotent(c in canonical::contact()) {
        contacts().idempotent(&c)?;
    }

    #[test]
    fn contact_create_is_total(c in canonical::contact()) {
        contacts().create(&c)?;
    }

    #[test]
    fn contact_update_is_total(a in canonical::contact(), b in canonical::contact()) {
        contacts().update(&a, &b)?;
    }
}
