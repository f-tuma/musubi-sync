//! What a mutation may write of participants (docs/plan/phase3.md 5.5, K8).
//! Only the account's own attendee's reply: phase 3 has no local attendees,
//! so writing anyone else's would answer on their behalf (O6, T9 step 4).
//! And new attendees only where the provider delivers the invitations.

use std::collections::BTreeMap;

use musubi_model::event::{Participant, ParticipantRole, ParticipationStatus, PatchObject};
use musubi_model::store::CanonicalJson;
use musubi_model::{MutationError, StoreError};
use serde::Deserialize;

use crate::EngineError;

/// What the account may write of participants in an entity's collections.
pub(crate) struct Attendance {
    /// Addresses the account answers invitations under.
    pub(crate) own: Vec<String>,
    /// Every collection has a provider that delivers invitations.
    pub(crate) channel: bool,
}

/// The patch may change a participant (a check is needed).
pub(crate) fn touches(patch: &PatchObject) -> bool {
    patch
        .keys()
        .any(|k| k.split('/').next() == Some("participants"))
}

/// Refuses `after` when it sets the reply of a participant other than the
/// account's own attendee differently from `before` (a new participant had
/// none, which is `needs-action`), or adds an attendee without a channel.
/// The own attendee is an attendee (required or optional) whose e-mail is
/// one of `own`, case-insensitively.
// shortcut: only a new attendee needs the channel; a change of an existing meeting in a collection without one is written and its attendees hear of it only if the server schedules on its own. CalDAV collections have no channel until RFC 6638 support is discovered per collection (plan 5.5); refuse such changes too once it is.
pub(crate) fn check(
    before: Option<&CanonicalJson>,
    after: Option<&CanonicalJson>,
    who: &Attendance,
) -> Result<(), EngineError> {
    let (before, after) = (participants(before)?, participants(after)?);
    let own = &who.own;
    let invited = after
        .iter()
        .any(|(k, p)| attends(p) && !before.get(k).is_some_and(attends));
    if invited && !who.channel {
        return Err(MutationError::NoSchedulingChannel.into());
    }
    let fields: Vec<String> = after
        .iter()
        .filter(|(k, p)| {
            let was = before
                .get(*k)
                .map_or(ParticipationStatus::NeedsAction, |b| b.participation_status);
            p.participation_status != was && !is_own(p, own)
        })
        .map(|(k, _)| format!("participants/{k}/participationStatus"))
        .collect();
    if fields.is_empty() {
        Ok(())
    } else {
        Err(MutationError::NotOwnAttendee { fields }.into())
    }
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

#[derive(Deserialize)]
struct Doc {
    #[serde(default)]
    participants: BTreeMap<String, Participant>,
}

fn participants(doc: Option<&CanonicalJson>) -> Result<BTreeMap<String, Participant>, EngineError> {
    let Some(doc) = doc else {
        return Ok(BTreeMap::new());
    };
    let d: Doc = serde_json::from_str(doc.get())
        .map_err(|e| StoreError::Corrupt(format!("participants of a canonical form: {e}")))?;
    Ok(d.participants)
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
}
