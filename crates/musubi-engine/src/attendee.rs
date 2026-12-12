//! What a mutation may write of participants (docs/plan/phase3.md 5.5, K8).
//! Only the account's own attendee's reply: phase 3 has no local attendees,
//! so writing anyone else's would answer on their behalf (O6, T9 step 4).
//! And new attendees only where the provider delivers the invitations.

use std::collections::{BTreeMap, BTreeSet};

use musubi_model::event::{Participant, ParticipantRole, ParticipationStatus, PatchObject};
use musubi_model::store::CanonicalJson;
use musubi_model::{MutationError, StoreError};
use serde_json::{Value, json};

use crate::{EngineError, merge};

/// What the account may write of participants in an entity's collections.
pub(crate) struct Attendance {
    /// Addresses the account answers invitations under.
    pub(crate) own: Vec<String>,
    /// Every collection has a provider that delivers invitations.
    pub(crate) channel: bool,
}

/// The patch may change a participant (a check is needed): of the master or
/// of an overridden occurrence.
pub(crate) fn touches(patch: &PatchObject) -> bool {
    patch.keys().any(|k| {
        matches!(
            k.split('/').next(),
            Some("participants" | "recurrenceOverrides")
        )
    })
}

/// Refuses `after` when it sets the reply of a participant other than the
/// account's own attendee differently from `before` (a new participant had
/// none, which is `needs-action`), or adds an attendee without a channel.
/// The master and every occurrence whose override names participants are
/// checked alike, each against its participants before and after.
/// The own attendee is an attendee (required or optional) whose e-mail is
/// one of `own`, case-insensitively, before and after the change.
// shortcut: only a new attendee needs the channel; a change of an existing meeting in a collection without one is written and its attendees hear of it only if the server schedules on its own. CalDAV collections have no channel until RFC 6638 support is discovered per collection (plan 5.5); refuse such changes too once it is.
pub(crate) fn check(
    before: Option<&CanonicalJson>,
    after: Option<&CanonicalJson>,
    who: &Attendance,
) -> Result<(), EngineError> {
    let (before, after) = (scopes(before)?, scopes(after)?);
    let empty = BTreeMap::new();
    let mut fields = Vec::new();
    let mut invited = false;
    for scope in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        let (b, a) = (of(&before, scope, &empty), of(&after, scope, &empty));
        invited |= a
            .iter()
            .any(|(k, p)| attends(p) && !b.get(k).is_some_and(attends));
        fields.extend(
            a.iter()
                .filter(|(k, p)| {
                    let was = b.get(*k);
                    let status =
                        was.map_or(ParticipationStatus::NeedsAction, |w| w.participation_status);
                    p.participation_status != status
                        && !(is_own(p, &who.own) && was.is_some_and(|w| is_own(w, &who.own)))
                })
                .map(|(k, _)| format!("{scope}participants/{k}/participationStatus")),
        );
    }
    if invited && !who.channel {
        return Err(MutationError::NoSchedulingChannel.into());
    }
    if fields.is_empty() {
        Ok(())
    } else {
        Err(MutationError::NotOwnAttendee { fields }.into())
    }
}

/// The participants of `scope`: an occurrence without an override of its
/// own has the master's.
fn of<'a>(
    s: &'a Scopes,
    scope: &str,
    empty: &'a BTreeMap<String, Participant>,
) -> &'a BTreeMap<String, Participant> {
    s.get(scope).or_else(|| s.get("")).unwrap_or(empty)
}

fn attends(p: &Participant) -> bool {
    [ParticipantRole::Attendee, ParticipantRole::Optional]
        .iter()
        .any(|r| p.roles.get(r) == Some(&true))
}

fn is_own(p: &Participant, own: &[String]) -> bool {
    attends(p)
        && p.email
            .as_deref()
            .is_some_and(|e| own.iter().any(|o| o.eq_ignore_ascii_case(e)))
}

/// Participants by scope: `""` the master's, `recurrenceOverrides/<id>/`
/// those of an occurrence whose override names participants (the master's
/// with the override applied).
type Scopes = BTreeMap<String, BTreeMap<String, Participant>>;

fn scopes(doc: Option<&CanonicalJson>) -> Result<Scopes, EngineError> {
    let Some(doc) = doc else {
        return Ok(Scopes::new());
    };
    let corrupt = |e: String| StoreError::Corrupt(format!("participants of a canonical form: {e}"));
    let d: Value = serde_json::from_str(doc.get()).map_err(|e| corrupt(e.to_string()))?;
    let master = json!({ "participants": d.get("participants").cloned().unwrap_or(json!({})) });
    let parse = |v: &Value| {
        serde_json::from_value(v["participants"].clone()).map_err(|e| corrupt(e.to_string()))
    };
    let mut out = Scopes::from([(String::new(), parse(&master)?)]);
    let overrides = d.get("recurrenceOverrides").and_then(Value::as_object);
    for (id, patch) in overrides.into_iter().flatten() {
        let patch = patch
            .as_object()
            .ok_or_else(|| corrupt(format!("override {id}")))?;
        let keys = patch
            .iter()
            .filter(|(k, _)| k.split('/').next() == Some("participants"));
        let mut v = master.clone();
        let mut named = false;
        for (k, val) in keys {
            named = true;
            merge::set(&mut v, k, val).ok_or_else(|| MutationError::UnsupportedField {
                fields: vec![format!("recurrenceOverrides/{id}/{k}")],
            })?;
        }
        if named {
            out.insert(format!("recurrenceOverrides/{id}/"), parse(&v)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(v: serde_json::Value) -> CanonicalJson {
        serde_json::value::to_raw_value(&v).unwrap()
    }

    fn event(me: &str, other: &str) -> CanonicalJson {
        doc(json!({ "participants": {
            "me": { "email": "Me@Example.test", "roles": { "attendee": true }, "participationStatus": me },
            "org": { "email": "org@example.test", "roles": { "owner": true }, "participationStatus": other },
        }}))
    }

    fn who(own: &[&str]) -> Attendance {
        Attendance {
            own: own.iter().map(|s| (*s).to_owned()).collect(),
            channel: true,
        }
    }

    fn refused(r: Result<(), EngineError>) -> Vec<String> {
        match r {
            Err(EngineError::Mutation(MutationError::NotOwnAttendee { fields })) => fields,
            Ok(()) => Vec::new(),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn only_the_own_attendees_reply_changes() {
        let own = who(&["me@example.test"]);
        let base = event("needs-action", "accepted");
        let mine = event("declined", "accepted");
        assert!(refused(check(Some(&base), Some(&mine), &own)).is_empty());
        let theirs = event("needs-action", "declined");
        assert_eq!(
            refused(check(Some(&base), Some(&theirs), &own)),
            ["participants/org/participationStatus"]
        );
        // Without an own address nobody's reply may change.
        assert_eq!(
            refused(check(Some(&base), Some(&mine), &who(&[]))),
            ["participants/me/participationStatus"]
        );
    }

    #[test]
    fn a_new_participant_starts_without_a_reply() {
        let own = who(&["me@example.test"]);
        let before = doc(json!({}));
        let invited = doc(json!({ "participants": {
            "x": { "email": "x@example.test", "roles": { "attendee": true } },
        }}));
        assert!(refused(check(Some(&before), Some(&invited), &own)).is_empty());
        let answered = doc(json!({ "participants": {
            "x": { "email": "x@example.test", "roles": { "attendee": true }, "participationStatus": "accepted" },
        }}));
        assert_eq!(
            refused(check(None, Some(&answered), &own)),
            ["participants/x/participationStatus"]
        );
        // A delete writes no reply.
        assert!(refused(check(Some(&answered), None, &own)).is_empty());
        // Without a channel nobody is invited; an existing attendee stays.
        let silent = Attendance {
            own: own.own,
            channel: false,
        };
        assert!(matches!(
            check(Some(&before), Some(&invited), &silent),
            Err(EngineError::Mutation(MutationError::NoSchedulingChannel))
        ));
        assert!(refused(check(Some(&invited), Some(&invited), &silent)).is_empty());
    }

    #[test]
    fn the_owner_entry_is_not_an_attendee() {
        let own = who(&["org@example.test"]);
        let base = event("needs-action", "accepted");
        let changed = event("needs-action", "declined");
        assert_eq!(
            refused(check(Some(&base), Some(&changed), &own)),
            ["participants/org/participationStatus"]
        );
    }

    #[test]
    fn an_overridden_occurrence_is_checked_like_the_master() {
        let own = who(&["me@example.test"]);
        let base = event("needs-action", "accepted");
        let with = |o: serde_json::Value| {
            let mut v: serde_json::Value = serde_json::from_str(base.get()).unwrap();
            v["recurrenceOverrides"] = json!({ "2026-12-08T09:00:00": o });
            doc(v)
        };
        let theirs = with(json!({ "participants/org/participationStatus": "declined" }));
        assert_eq!(
            refused(check(Some(&base), Some(&theirs), &own)),
            ["recurrenceOverrides/2026-12-08T09:00:00/participants/org/participationStatus"]
        );
        let mine = with(json!({ "participants/me/participationStatus": "declined" }));
        assert!(refused(check(Some(&base), Some(&mine), &own)).is_empty());
        // An override without participants inherits the master's reply.
        let titled = with(json!({ "title": "Moved" }));
        assert!(refused(check(Some(&base), Some(&titled), &own)).is_empty());
        let invited = with(json!({
            "participants/x": { "email": "x@example.test", "roles": { "attendee": true } },
        }));
        let silent = Attendance {
            own: own.own.clone(),
            channel: false,
        };
        assert!(matches!(
            check(Some(&base), Some(&invited), &silent),
            Err(EngineError::Mutation(MutationError::NoSchedulingChannel))
        ));
        assert!(refused(check(Some(&base), Some(&invited), &own)).is_empty());
    }

    #[test]
    fn taking_over_another_attendees_address_is_not_an_own_reply() {
        let own = who(&["me@example.test"]);
        let base = event("needs-action", "accepted");
        let mut v: serde_json::Value = serde_json::from_str(base.get()).unwrap();
        v["participants"]["x"] =
            json!({ "email": "x@example.test", "roles": { "attendee": true } });
        let before = doc(v.clone());
        v["participants"]["x"]["email"] = json!("me@example.test");
        v["participants"]["x"]["participationStatus"] = json!("accepted");
        assert_eq!(
            refused(check(Some(&before), Some(&doc(v)), &own)),
            ["participants/x/participationStatus"]
        );
    }
}
