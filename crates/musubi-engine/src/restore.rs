//! The edit that brings back the losing value of a conflict
//! (docs/plan/phase3.md 5.2). An occurrence the provider keeps as an object of
//! its own is an entity of its own: its version goes there.

use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use musubi_model::event::PatchObject;
use musubi_model::patch::Map;
use musubi_model::series::Occurrences as Shape;
use musubi_model::store::{ConflictRow, EntityView, Include, ItemState, MutationOp, PlacementView};
use musubi_model::{CalendarEvent, EntityId, EntityKind, MutationError, Storage};
use musubi_model::{StoreError, TenantId, TenantStore};
use musubi_recurrence::expand;
use serde_json::Value;

use crate::accept::{PLACEMENTS, Proposal};
use crate::series::{OVERRIDES, object};
use crate::{Engine, EngineError, blocking, ingest, merge};

/// What a restored occurrence has of its series but for its override: what a
/// person sets on an event. The rest is the provider's or, as the
/// participants with their replies, other people's: only an override that
/// names it sets it.
const OWN: &[&str] = &[
    "title",
    "description",
    "locations",
    "start",
    "timeZone",
    "duration",
    "showWithoutTime",
    "status",
    "freeBusyStatus",
    "privacy",
    "alerts",
    "useDefaultAlerts",
];

/// How soon to ask again when nothing says how long it takes, as while a
/// deletion is on its way to the provider.
const SOON: Duration = Duration::from_secs(1);

/// The longest a restore is told to wait: a sync may show what the provider
/// has before the next check of the item.
const LONGEST: Duration = Duration::from_secs(60);

/// What a restore of the losing value of a conflict comes to.
#[derive(Debug)]
pub enum Restoring {
    /// This edit brings it back.
    Edit(Proposal),
    /// Not known yet: a deletion is on its way to the provider, or the
    /// provider has not shown since what it keeps. The same restore works, or
    /// turns out to be [`Restoring::Never`], once it is known: ask again after
    /// this long.
    Later(Duration),
    /// The entity is deleted, or its series no longer has the occurrence.
    Never,
}

impl<S: Storage + 'static> Engine<S> {
    /// How to bring back `ours` of the conflict `row`, over what the entity
    /// it goes to is now: the entity of the conflict or, for an occurrence
    /// that is an event of its own by now, that event.
    pub async fn restoring(
        &self,
        tenant: TenantId,
        row: &ConflictRow,
    ) -> Result<Restoring, EngineError> {
        let ours = match &row.ours {
            Some(v) => serde_json::from_str(v.get()).map_err(corrupt)?,
            None => Value::Null,
        };
        let (entity, settled) = self.settled(tenant, row.entity).await?;
        let Some(entity) = entity else {
            return Ok(Restoring::Never);
        };
        let Some(doc) = live(&entity)? else {
            return match entity.tombstone && settled {
                true => Ok(Restoring::Never),
                false => self.later(tenant, row, &entity, None).await,
            };
        };
        let path = merge::segments(&row.field);
        if let (EntityKind::Event, [first, rid, rest @ ..]) = (entity.kind, path.as_slice())
            && first == OVERRIDES
        {
            let (series, zone, at) = day(&entity, rid)?;
            if let Some(own) = self.occurrence(tenant, row, &entity, at).await? {
                let now = self.entity(tenant, own.entity).await?;
                let now = now.map(|e| Ok::<_, EngineError>((live(&e)?, e)));
                let now = now.transpose()?.and_then(|(doc, e)| Some((e, doc?)));
                if now.as_ref().is_none_or(|(_, doc)| cancelled(doc))
                    && !has(&series, zone, rid, at)?
                {
                    let gone = settled && (now.is_some() || own.tombstone);
                    return match gone {
                        true => Ok(Restoring::Never),
                        false => self.later(tenant, row, &entity, None).await,
                    };
                }
                if let Some((own, now)) = now {
                    let (op, patch) = apart(doc, rid, rest, ours, &now)?;
                    return Ok(Restoring::Edit(proposal(&own, op, patch)));
                }
                if !dropped(&own) {
                    // Before the deletion is there, a check is about what was.
                    let check = own.versions.filter(|_| own.tombstone);
                    let check = check.and_then(|v| v.check_at);
                    return self.later(tenant, row, &entity, check).await;
                }
            }
        }
        let patch = placed(&doc, &path, ours);
        Ok(Restoring::Edit(proposal(
            &entity,
            MutationOp::Update,
            patch,
        )))
    }

    /// [`Restoring::Later`] for the conflict `row` of `entity`: after `check`,
    /// the next check of what was deleted, and not while the provider has
    /// asked to wait, when nothing goes to it.
    async fn later(
        &self,
        tenant: TenantId,
        row: &ConflictRow,
        entity: &EntityView,
        check: Option<Timestamp>,
    ) -> Result<Restoring, EngineError> {
        let mut at = check;
        for p in placements(row, entity) {
            let col = self.collection(tenant, p.collection).await?;
            let Some(col) = col else { continue };
            if let Some(rec) = self.account(col.account).await? {
                at = at.max(self.rt(&rec).blocked_until);
            }
        }
        Ok(Restoring::Later(wait(at, self.now())))
    }

    /// The entity `id`, and whether no edit of it waits for the provider,
    /// whose refusal would change it back.
    async fn settled(
        &self,
        tenant: TenantId,
        id: EntityId,
    ) -> Result<(Option<EntityView>, bool), EngineError> {
        self.replay(tenant).await?;
        let ov = self.inner.overlays.of(tenant);
        let storage = self.inner.storage.clone();
        blocking(move || {
            let st = ov.lock();
            let s = storage.open(tenant)?;
            // Before the entity: an edit that ends in between is in it.
            let settled = st.last(id).is_none() && s.outstanding(id)?.is_empty();
            Ok((st.view(tenant, id, s.entity(id, PLACEMENTS)?), settled))
        })
        .await
    }

    /// The item of the occurrence `at` of `series` where the conflict `row`
    /// is, if the provider has or had it as an object of its own.
    async fn occurrence(
        &self,
        tenant: TenantId,
        row: &ConflictRow,
        series: &EntityView,
        at: Timestamp,
    ) -> Result<Option<ItemState>, EngineError> {
        let items: Vec<_> = placements(row, series).map(|p| p.item).collect();
        self.read(tenant, move |s| {
            for item in items {
                let Some(master) = s.item(item, Include::default())? else {
                    continue;
                };
                let col = master.collection;
                if let Some(key) = s.exception_at(col, &master.key, at)? {
                    return Ok(s.items_by_remote(col, &[key])?.pop());
                }
            }
            Ok(None)
        })
        .await
    }
}

/// The placements of `e` that the conflict `row` is about.
fn placements<'a>(row: &ConflictRow, e: &'a EntityView) -> impl Iterator<Item = &'a PlacementView> {
    let mine = row.placement;
    let all = e.placements.iter();
    all.filter(move |p| mine.is_none_or(|m| m == p.id))
}

/// The document of `e`, unless it is deleted or cannot be decoded.
fn live(e: &EntityView) -> Result<Option<Map>, MutationError> {
    let doc = e.canonical.as_ref().filter(|_| !e.tombstone);
    doc.map(object).transpose()
}

fn cancelled(doc: &Map) -> bool {
    doc.get("status").and_then(Value::as_str) == Some("cancelled")
}

/// Whether the provider has shown that it keeps nothing of the occurrence
/// `own`, which is the series' again then. After our deletion only an answer
/// without the object shows that ([`Versions::confirmed`]): a listing, even
/// one that ended since, may have begun before.
///
/// [`Versions::confirmed`]: musubi_model::store::Versions::confirmed
fn dropped(own: &ItemState) -> bool {
    own.tombstone && own.versions.as_ref().is_none_or(|v| v.confirmed)
}

/// How long from `now` until `at`, when the provider can next show what it has.
fn wait(at: Option<Timestamp>, now: Timestamp) -> Duration {
    let left = at.and_then(|at| Duration::try_from(at.duration_since(now)).ok());
    left.unwrap_or(SOON).clamp(SOON, LONGEST)
}

/// Whether one of `conflicts` of the series `e` is about its occurrence `at`.
/// One whose occurrence cannot be told cannot be restored either.
pub(crate) fn about(e: &EntityView, conflicts: &[(u64, ConflictRow)], at: Timestamp) -> bool {
    conflicts.iter().any(|(_, row)| {
        let path = merge::segments(&row.field);
        let [first, rid, ..] = path.as_slice() else {
            return false;
        };
        first == OVERRIDES && day(e, rid).is_ok_and(|(_, _, d)| d == at)
    })
}

/// The series `e` with its zone, and the identity of its occurrence `rid`.
fn day(
    e: &EntityView,
    rid: &str,
) -> Result<(CalendarEvent, Option<TimeZone>, Timestamp), EngineError> {
    let bad = |e: String| StoreError::Corrupt(format!("the occurrence {rid}: {e}"));
    let doc = e
        .canonical
        .as_ref()
        .ok_or_else(|| bad("no series".into()))?;
    let ev: CalendarEvent = serde_json::from_str(doc.get()).map_err(corrupt)?;
    let zone =
        ingest::zone(ev.time_zone.as_deref(), &ev.time_zones).map_err(|e| bad(e.to_string()))?;
    let at = rid.parse().map_err(|e: jiff::Error| bad(e.to_string()))?;
    let at = musubi_recurrence::recurrence_id(at, zone.as_ref()).map_err(|e| bad(e.to_string()))?;
    Ok((ev, zone, at))
}

/// Whether `ev` has the occurrence `rid`, which is `at`, by its rules or as a
/// date of its own.
fn has(
    ev: &CalendarEvent,
    zone: Option<TimeZone>,
    rid: &str,
    at: Timestamp,
) -> Result<bool, MutationError> {
    // Those are occurrences whatever the rules say, wherever they moved.
    let mut named = ev.recurrence_overrides.iter();
    if let Some((_, o)) = named.find(|(k, _)| k.to_string() == rid) {
        return Ok(o.get("excluded") != Some(&Value::Bool(true)));
    }
    let refused = || MutationError::UnsupportedField {
        fields: vec![OVERRIDES.to_owned()],
    };
    // Some occurrences without their rules: the others are the item's own.
    if ingest::event_shape(ev) == Shape::Some {
        let own = ev.recurrence_id.map(|r| {
            let zone = ingest::zone(ev.recurrence_id_time_zone.as_deref(), &ev.time_zones);
            let zone = zone.map_err(|_| refused())?;
            musubi_recurrence::recurrence_id(r, zone.as_ref()).map_err(|_| refused())
        });
        return Ok(own.transpose()? == Some(at));
    }
    let mut series = ingest::event_series(ev, zone);
    series.overrides.clear();
    let after = at.checked_add(1.second()).unwrap_or(Timestamp::MAX);
    let all = expand(&series, at..after, usize::MAX);
    // Not to be told from a rule this cannot follow: nothing is decided.
    let all = all.map_err(|_| refused())?;
    Ok(all.iter().any(|i| i.recurrence_id == at))
}

/// The edit that brings `ours`, at `rest` of the override `rid` of `series`,
/// back to the event of that occurrence, which is `now`.
fn apart(
    series: Map,
    rid: &str,
    rest: &[String],
    ours: Value,
    now: &Map,
) -> Result<(MutationOp, PatchObject), EngineError> {
    let patch = match (rest, ours) {
        ([], v) if v.get("excluded") == Some(&Value::Bool(true)) => {
            // Deleted already: Google keeps such an occurrence, cancelled.
            if cancelled(now) {
                return Ok((MutationOp::Update, PatchObject::new()));
            }
            return Ok((MutationOp::Delete, PatchObject::new()));
        }
        ([], Value::Object(over)) => whole(series, rid, over, now)?,
        ([], _) => whole(series, rid, PatchObject::new(), now)?,
        (rest, v) => placed(now, rest, v),
    };
    Ok((MutationOp::Update, patch))
}

/// The patch that makes `own`, the event of the occurrence `rid` of `series`,
/// the occurrence as the series has it with the override `over`.
fn whole(series: Map, rid: &str, over: PatchObject, own: &Map) -> Result<PatchObject, EngineError> {
    let mut want = Value::Object(series);
    want["start"] = Value::String(rid.to_owned());
    let mut patch = PatchObject::new();
    for (k, v) in over {
        let first = merge::segments(&k).remove(0);
        if !OWN.contains(&first.as_str()) {
            patch.insert(k, v);
        } else if merge::set(&mut want, &k, &v).is_none() {
            return Err(MutationError::UnsupportedField { fields: vec![k] }.into());
        }
    }
    for k in OWN {
        if want.get(k) != own.get(*k) {
            patch.insert((*k).to_owned(), want.get(k).cloned().unwrap_or_default());
        }
    }
    Ok(patch)
}

/// The patch that sets `path` of `doc` to `value`, with the objects around it
/// that `doc` no longer has.
fn placed(doc: &Map, path: &[String], mut value: Value) -> PatchObject {
    let has = |n: usize| {
        let mut parts = path[..n].iter();
        let first = parts.next().and_then(|s| doc.get(s));
        parts.fold(first, |v, s| v?.get(s)).is_some()
    };
    let mut n = path.len();
    while n > 1 && !has(n - 1) {
        n -= 1;
        // Removed with what was around it.
        if !value.is_null() {
            value = Value::Object(Map::from_iter([(path[n].clone(), value)]));
        }
    }
    if n < path.len() && value.is_null() {
        return PatchObject::new();
    }
    PatchObject::from_iter([(pointer(&path[..n]), value)])
}

/// The JSON pointer of `path`, without its leading `/`.
fn pointer(path: &[String]) -> String {
    let esc = |s: &String| s.replace('~', "~0").replace('/', "~1");
    path.iter().map(esc).collect::<Vec<_>>().join("/")
}

fn proposal(e: &EntityView, op: MutationOp, patch: PatchObject) -> Proposal {
    Proposal {
        entity: e.id,
        kind: e.kind,
        op,
        base_rev: Some(e.rev),
        patch,
    }
}

fn corrupt(e: serde_json::Error) -> StoreError {
    StoreError::Corrupt(format!("a conflict: {e}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn map(v: Value) -> Map {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn an_occurrence_is_one_of_the_rule_or_a_date_of_its_own() {
        let ev: CalendarEvent = serde_json::from_value(json!({
            "uid": "s", "title": "S", "start": "2026-11-02T09:00:00", "timeZone": "Etc/UTC",
            "duration": "PT30M", "recurrenceRules": ["FREQ=WEEKLY;COUNT=3"],
            "recurrenceOverrides": {
                "2026-11-09T09:00:00": { "excluded": true },
                "2026-11-16T09:00:00": { "start": "2026-12-24T09:00:00" },
                "2026-11-20T09:00:00": {},
            },
        }))
        .unwrap();
        let has = |rid: &str| {
            let at = musubi_recurrence::recurrence_id(rid.parse().unwrap(), Some(&TimeZone::UTC));
            has(&ev, Some(TimeZone::UTC), rid, at.unwrap()).unwrap()
        };
        for (rid, want) in [
            ("2026-11-02T09:00:00", true),
            ("2026-11-09T09:00:00", false),
            ("2026-11-16T09:00:00", true),
            ("2026-11-20T09:00:00", true),
            ("2026-11-23T09:00:00", false),
            ("2026-11-02T09:00:01", false),
        ] {
            assert_eq!(has(rid), want, "{rid}");
        }
    }

    #[test]
    fn a_restore_waits_until_the_provider_can_be_asked() {
        let now = Timestamp::UNIX_EPOCH + 1.hour();
        let secs = |at: Option<i64>| wait(at.map(|s| now + s.seconds()), now).as_secs();
        assert_eq!(secs(Some(30)), 30);
        assert_eq!(secs(Some(600)), 60);
        assert_eq!(secs(Some(0)), 1);
        assert_eq!(secs(Some(-5)), 1);
        assert_eq!(secs(None), 1);
    }

    #[test]
    fn a_conflict_is_about_the_occurrence_whose_override_it_names() {
        let doc = json!({ "uid": "s", "title": "S", "start": "2026-11-02T09:00:00",
            "timeZone": "Europe/Prague", "recurrenceRules": ["FREQ=WEEKLY"] });
        let series = EntityView {
            id: EntityId::from_u128(1),
            kind: EntityKind::Event,
            rev: 1,
            seq: musubi_model::Seq(1),
            tombstone: false,
            canonical: Some(serde_json::value::to_raw_value(&doc).unwrap()),
            placements: Vec::new(),
        };
        let at = |field: &str| {
            let row = ConflictRow {
                entity: series.id,
                placement: None,
                field: field.to_owned(),
                ours: None,
                theirs: None,
                base: None,
                at: Timestamp::UNIX_EPOCH,
                mutations: Vec::new(),
            };
            about(
                &series,
                &[(1, row)],
                "2026-11-23T08:00:00Z".parse().unwrap(),
            )
        };
        assert!(at("recurrenceOverrides/2026-11-23T09:00:00"));
        assert!(at("recurrenceOverrides/2026-11-23T09:00:00/title"));
        assert!(!at("recurrenceOverrides/2026-11-23T08:00:00"));
        assert!(!at("recurrenceOverrides/2026-11-16T09:00:00"));
        assert!(!at("title"));
        assert!(!at(""));
    }

    #[test]
    fn a_field_comes_back_with_the_objects_around_it() {
        let at = |doc: Value, value: Value| {
            let path = merge::segments("recurrenceOverrides/2026-11-23T09:00:00/title");
            Value::Object(placed(&map(doc), &path, value))
        };
        let day = "2026-11-23T09:00:00";
        let whole = json!({ "recurrenceOverrides": { day: { "location": "x" } } });
        assert_eq!(
            at(whole, json!("Demo")),
            json!({ "recurrenceOverrides/2026-11-23T09:00:00/title": "Demo" })
        );
        assert_eq!(
            at(json!({ "recurrenceOverrides": {} }), json!("Demo")),
            json!({ "recurrenceOverrides/2026-11-23T09:00:00": { "title": "Demo" } })
        );
        assert_eq!(
            at(json!({}), json!("Demo")),
            json!({ "recurrenceOverrides": { day: { "title": "Demo" } } })
        );
        assert_eq!(at(json!({}), Value::Null), json!({}));
    }

    #[test]
    fn an_occurrence_is_the_series_with_our_override() {
        let series = json!({ "title": "Daily", "start": "2026-11-02T09:00:00",
            "locations": { "1": { "name": "Hall" } }, "status": "confirmed" });
        let own = json!({ "title": "Theirs", "start": "2026-11-23T15:00:00", "description": "d",
            "locations": { "1": { "name": "Hall" } }, "status": "cancelled", "sequence": 3 });
        let over = json!({ "title": "Demo", "locations/1/name": "Room",
            "participants/a/participationStatus": "accepted" });
        let got = whole(map(series), "2026-11-23T09:00:00", map(over), &map(own)).unwrap();
        let want = json!({ "title": "Demo", "start": "2026-11-23T09:00:00", "description": null,
            "locations": { "1": { "name": "Room" } }, "status": "confirmed",
            "participants/a/participationStatus": "accepted" });
        assert_eq!(Value::Object(got), want);
    }

    #[test]
    fn what_was_ours_of_an_occurrence_goes_to_its_event() {
        let series = || map(json!({ "title": "Daily", "start": "2026-11-02T09:00:00" }));
        let now = map(json!({ "title": "Theirs", "start": "2026-11-23T09:00:00" }));
        let at = |rest: &[&str], ours: Value| {
            let rest: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
            let (op, patch) = apart(series(), "2026-11-23T09:00:00", &rest, ours, &now).unwrap();
            (op, Value::Object(patch))
        };
        let update = |patch: Value| (MutationOp::Update, patch);
        assert_eq!(
            at(&[], json!({ "excluded": true })),
            (MutationOp::Delete, json!({}))
        );
        let cancelled = map(json!({ "title": "", "status": "cancelled" }));
        let ours = json!({ "excluded": true });
        let got = apart(series(), "2026-11-23T09:00:00", &[], ours, &cancelled).unwrap();
        assert_eq!((got.0, Value::Object(got.1)), update(json!({})));
        assert_eq!(
            at(&[], json!({ "title": "Demo" })),
            update(json!({ "title": "Demo" }))
        );
        assert_eq!(at(&[], Value::Null), update(json!({ "title": "Daily" })));
        assert_eq!(
            at(&["title"], json!("Demo")),
            update(json!({ "title": "Demo" }))
        );
    }
}
