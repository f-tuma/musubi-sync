//! The law of ordinary edits: every edit the forms of the app can make, on
//! every real shape, is written by every provider that can store the field,
//! and the written body reads back as the edited item. What a provider
//! refuses, and what it stores as something else, is listed here with the
//! field and the reason; anything not listed fails, and so does an entry
//! nothing needs any more.
//!
//! The path is the one an edit takes from accept to the body: accept checks
//! it and makes what follows from it ([`musubi_engine::edited`]), then the
//! codec encodes. A Google series with changed occurrences is no body of
//! its own, so the refusal to move one, or to repeat it by another rule, is
//! tested through the API (`tests/series_move.rs`).
//!
//! A second law: the end of a series follows its dates when it moves, however
//! it is written ([`ends`]). A third: no edit of a series brings
//! a cancelled occurrence back or takes a change from one that is still
//! there ([`exceptions`]).

mod edits;
mod ends;
mod exceptions;
mod shapes;

use std::collections::{BTreeMap, BTreeSet};

use musubi_engine::EngineError;
use musubi_model::MutationError;
use musubi_model::patch::{Map, apply, at, diff};
use serde_json::Value;
use shapes::Shape;

/// Any shape of the provider.
const ANY: &str = "*";

/// An edit a provider does not take.
struct Refusal {
    provider: &'static str,
    edit: &'static str,
    /// The files it is refused on, or [`ANY`].
    shapes: &'static [&'static str],
    /// The fields the refusal names; the time of an occurrence and the id of a participant are `*`.
    fields: &'static [&'static str],
    why: &'static str,
}

const NO_FIELD: &str = "the provider's API has no such field";
const ONE_NOTE: &str = "a Google contact has one biography";
const PROFILE: &str = "the value comes from the person's own Google profile, not from the contact";
const TIME_IN_ALL_DAY: &str = "an occurrence with a time or length of its own cannot be all-day";
const NOT_OWN: &str = "only the account's own reply is the user's to give";
const NO_ADDRESS: &str =
    "a CalDAV account has no own address yet, so no reply is known to be its own";
const CANCEL_DELETES: &str = "at Google a cancelled event is a deleted one";
const NO_MASTER: &str = "the object holds single occurrences without their series";

const REFUSED: &[Refusal] = &[
    Refusal {
        provider: "Google Tasks",
        edit: "set priority",
        shapes: &[ANY],
        fields: &["priority"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google Tasks",
        edit: "set start",
        shapes: &[ANY],
        fields: &["start"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google Tasks",
        edit: "status in-process",
        shapes: &[ANY],
        fields: &["progress"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google Tasks",
        edit: "status cancelled",
        shapes: &[ANY],
        fields: &["progress"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google Tasks",
        edit: "at a time",
        shapes: &[ANY],
        fields: &["timeZone"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google People",
        edit: "add to onlineServices",
        shapes: &[ANY],
        fields: &["onlineServices"],
        why: NO_FIELD,
    },
    Refusal {
        provider: "Google People",
        edit: "add to notes",
        shapes: &["full.json", "person.json", "two_sources.json"],
        fields: &["notes"],
        why: ONE_NOTE,
    },
    Refusal {
        provider: "Google People",
        edit: "change address in emails",
        shapes: &["two_sources.json"],
        fields: &["emails"],
        why: PROFILE,
    },
    Refusal {
        provider: "Google People",
        edit: "change type in phones",
        shapes: &["person.json"],
        fields: &["phones/2"],
        why: "a mobile at work made private: Google has `workMobile` and no type for a mobile \
              at home",
    },
    Refusal {
        provider: "Google People",
        edit: "change type in emails",
        shapes: &["two_sources.json"],
        fields: &["emails"],
        why: PROFILE,
    },
    Refusal {
        provider: "Google People",
        edit: "remove from emails",
        shapes: &["two_sources.json"],
        fields: &["emails"],
        why: PROFILE,
    },
    Refusal {
        provider: "Google People",
        edit: "remove from notes",
        shapes: &["two_sources.json"],
        fields: &["notes"],
        why: PROFILE,
    },
    Refusal {
        provider: "Google People",
        edit: "clear birthday",
        shapes: &["two_sources.json"],
        fields: &["anniversaries"],
        why: PROFILE,
    },
    Refusal {
        provider: "Google Calendar",
        edit: "cancel the series",
        shapes: &[ANY],
        fields: &["status"],
        why: CANCEL_DELETES,
    },
    Refusal {
        provider: "Google Calendar",
        edit: "reply for another",
        shapes: &[ANY],
        fields: &["participants/*/participationStatus"],
        why: NOT_OWN,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "reply for another",
        shapes: &[ANY],
        fields: &["participants/*/participationStatus"],
        why: NO_ADDRESS,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "all day",
        shapes: &[
            "apps_api_src_handlers_event_capabilities_integration_test_ts_44dce692465e.ics",
            "apps_api_src_sync_adapters_caldav_test_ts_72a557f52957.ics",
            "davx5_meeting.ics",
            "exceptions_only.ics",
            "google_event_meet.ics",
            "outlook_recurring_exception.ics",
            "rdate_moved.ics",
            "rfc5545_recurring_overrides.ics",
            "series.ics",
        ],
        fields: &["recurrenceOverrides/*/start"],
        why: TIME_IN_ALL_DAY,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "all day",
        shapes: &["rdate_period.ics"],
        fields: &["recurrenceOverrides/*/duration"],
        why: TIME_IN_ALL_DAY,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "a day later",
        shapes: &["exceptions_only.ics"],
        fields: &["recurrenceOverrides", "start"],
        why: NO_MASTER,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "an hour later",
        shapes: &["exceptions_only.ics"],
        fields: &["recurrenceOverrides", "start"],
        why: NO_MASTER,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "in another zone",
        shapes: &["exceptions_only.ics"],
        fields: &["recurrenceOverrides", "timeZone"],
        why: NO_MASTER,
    },
    Refusal {
        provider: "iCalendar event",
        edit: "floating",
        shapes: &["exceptions_only.ics"],
        fields: &["timeZone"],
        why: NO_MASTER,
    },
];

/// Values a provider takes and keeps as something else: provider, edit,
/// field, what it stores. Google gives every event with a time a zone, so a
/// floating one keeps its wall time in UTC (the capability `timeZone` of
/// Google Calendar is approximate).
const STORED_AS: &[(&str, &str, &str, &str)] =
    &[("Google Calendar", "floating", "timeZone", "\"Etc/UTC\"")];

/// How an edit of a shape ends.
enum Outcome {
    /// Written, with the values stored as something else.
    Written(Vec<(String, String)>),
    Refused(Vec<String>),
}

/// The patch `edit` is accepted as, or the fields it is refused for.
fn accepted(s: &Shape, edit: &Map) -> Result<Result<Map, Vec<String>>, String> {
    let doc = serde_json::value::to_raw_value(&s.doc).map_err(|e| e.to_string())?;
    let (own, apart) = (|| Ok(s.attendance()), || Ok(s.apart()));
    Ok(
        match musubi_engine::edited(s.kind, &doc, edit, own, apart) {
            Ok((patch, _)) => Ok(patch),
            Err(EngineError::Mutation(
                MutationError::UnsupportedField { fields }
                | MutationError::NotOwnAttendee { fields },
            )) => Err(fields),
            Err(e) => return Err(format!("not accepted: {e:?}")),
        },
    )
}

fn outcome(s: &Shape, edit: &Map) -> Result<Outcome, String> {
    let patch = match accepted(s, edit)? {
        Ok(patch) => patch,
        Err(fields) => return Ok(Outcome::Refused(fields)),
    };
    let mut want = Value::Object(s.doc.clone());
    apply(&mut want, &patch).map_err(|e| e.to_string())?;
    let out = match (s.encode)(&s.raw, patch) {
        Ok(out) => out,
        Err(e) => return Ok(Outcome::Refused(e.fields)),
    };
    let want = (s.stored)(want);
    let got = (s.read)(&out).ok_or("the written body is not read")?;
    let wrong = diff(&want, &(s.stored)(got.into()));
    if !wrong.is_empty() {
        let body = String::from_utf8_lossy(&out.body);
        return Err(format!("reads back with {wrong:?}\n{body}"));
    }
    // What the user typed is what is stored.
    let plain = |v: Option<&Value>| match v {
        None | Some(Value::Null | Value::Bool(false)) => Value::Null,
        Some(v) => v.clone(),
    };
    // A removed entry may leave its key to the next one: alerts are numbered.
    let typed = edit.iter().filter(|(k, v)| {
        let gone = v.is_null() && k.contains('/');
        !gone && !v.is_array() && !v.is_object()
    });
    let other = typed.filter_map(|(k, v)| {
        let kept = plain(at(&want, k));
        (kept != plain(Some(v))).then(|| (k.clone(), kept.to_string()))
    });
    Ok(Outcome::Written(other.collect()))
}

/// `field` with `*` for the time of an occurrence or the id of a participant.
fn general(field: &str) -> String {
    let mut steps: Vec<&str> = field.split('/').collect();
    if ["recurrenceOverrides", "participants"].contains(&steps[0]) && steps.len() > 1 {
        steps[1] = "*";
    }
    steps.join("/")
}

/// Fewest shapes of each provider the law must see.
const SHAPES: &[(&str, usize)] = &[
    ("Google Calendar", 15),
    ("Google Tasks", 16),
    ("Google People", 7),
    ("iCalendar event", 64),
    ("iCalendar task", 15),
    ("vCard", 7),
];

#[test]
fn every_edit_of_the_forms_is_written_or_its_refusal_is_listed() {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut wrong = Vec::new();
    // The entries something needs: (index, file) and an index.
    let mut refused: BTreeSet<(usize, String)> = BTreeSet::new();
    let mut stored: BTreeSet<usize> = BTreeSet::new();
    for s in shapes::all() {
        *seen.entry(s.provider).or_default() += 1;
        for (name, edit) in s.edits() {
            let told = format!("{} | {name} | {}", s.provider, s.name);
            match outcome(&s, &edit) {
                Err(e) => wrong.push(format!("{told}: {e}")),
                Ok(Outcome::Refused(fields)) => {
                    let fields: Vec<String> = fields.iter().map(|f| general(f)).collect();
                    let listed = REFUSED.iter().position(|r| {
                        let here = |f: &&str| *f == ANY || *f == s.name;
                        (r.provider, r.edit) == (s.provider, &*name)
                            && r.shapes.iter().any(here)
                            && r.fields == fields
                    });
                    match listed {
                        Some(i) if REFUSED[i].shapes == [ANY] => {
                            refused.insert((i, ANY.to_owned()));
                        }
                        Some(i) => {
                            refused.insert((i, s.name.clone()));
                        }
                        None => wrong.push(format!("{told}: refused for {fields:?}")),
                    }
                }
                Ok(Outcome::Written(other)) => {
                    for (field, kept) in other {
                        let it = (s.provider, &*name, &*field, &*kept);
                        match STORED_AS.iter().position(|a| *a == it) {
                            Some(i) => {
                                stored.insert(i);
                            }
                            None => wrong.push(format!("{told}: {field} is stored as {kept}")),
                        }
                    }
                }
            }
        }
    }
    for (i, r) in REFUSED.iter().enumerate() {
        for f in r.shapes {
            if !refused.contains(&(i, (*f).to_owned())) {
                let (p, e, why) = (r.provider, r.edit, r.why);
                wrong.push(format!("{p} | {e} | {f}: listed ({why}), never refused"));
            }
        }
    }
    for (i, a) in STORED_AS.iter().enumerate() {
        if !stored.contains(&i) {
            wrong.push(format!("{a:?}: listed, never stored so"));
        }
    }
    for (provider, least) in SHAPES {
        let n = seen.get(provider).copied().unwrap_or(0);
        if n < *least {
            wrong.push(format!("{provider}: {n} shapes of at least {least}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
