//! The edit that brings back the losing value of a conflict
//! (docs/plan/phase3.md 5.2). An occurrence the provider keeps as an object of
//! its own is an entity of its own: its version goes there.

use musubi_model::event::PatchObject;
use musubi_model::patch::Map;
use musubi_model::store::{ConflictRow, EntityView, Include, MutationOp};
use musubi_model::{CalendarEvent, EntityId, EntityKind, Storage, StoreError, TenantId};
use musubi_model::{MutationError, TenantStore};
use serde_json::Value;

use crate::accept::Proposal;
use crate::series::{OVERRIDES, object};
use crate::{Engine, EngineError, ingest, merge};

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

impl<S: Storage + 'static> Engine<S> {
    /// The edit that brings back `ours` of the conflict `row`, over what the
    /// entity it goes to is now: the entity of the conflict or, for an
    /// occurrence that is an event of its own by now, that event.
    /// `None` when the entity it goes to is deleted: an edit of the series
    /// would only meet the deletion at the provider, as a conflict again.
    pub async fn restoring(
        &self,
        tenant: TenantId,
        row: &ConflictRow,
    ) -> Result<Option<Proposal>, EngineError> {
        let ours = match &row.ours {
            Some(v) => serde_json::from_str(v.get()).map_err(corrupt)?,
            None => Value::Null,
        };
        let Some((entity, doc)) = self.live(tenant, row.entity).await? else {
            return Ok(None);
        };
        let path = merge::segments(&row.field);
        if let (EntityKind::Event, [first, rid, rest @ ..]) = (entity.kind, path.as_slice())
            && first == OVERRIDES
            && let Some(own) = self.occurrence(tenant, row, &entity, rid).await?
        {
            let Some((own, now)) = self.live(tenant, own).await? else {
                return Ok(None);
            };
            let (op, patch) = apart(doc, rid, rest, ours, &now)?;
            return Ok(Some(proposal(&own, op, patch)));
        }
        let patch = placed(&doc, &path, ours);
        Ok(Some(proposal(&entity, MutationOp::Update, patch)))
    }

    /// The entity `id` and its document, unless it is deleted.
    async fn live(
        &self,
        tenant: TenantId,
        id: EntityId,
    ) -> Result<Option<(EntityView, Map)>, EngineError> {
        let e = self.entity(tenant, id).await?.filter(|e| !e.tombstone);
        let Some(e) = e else {
            return Ok(None);
        };
        let doc = e.canonical.as_ref().map(object).transpose()?;
        Ok(doc.map(|doc| (e, doc)))
    }

    /// The entity of the occurrence `rid` of `series` where the conflict `row`
    /// is, if the provider has or had it as an object of its own.
    async fn occurrence(
        &self,
        tenant: TenantId,
        row: &ConflictRow,
        series: &EntityView,
        rid: &str,
    ) -> Result<Option<EntityId>, EngineError> {
        let Some(doc) = &series.canonical else {
            return Ok(None);
        };
        let ev: CalendarEvent = serde_json::from_str(doc.get()).map_err(corrupt)?;
        let bad = |e: String| StoreError::Corrupt(format!("the occurrence {rid}: {e}"));
        let zone = ingest::zone(ev.time_zone.as_deref(), &ev.time_zones)
            .map_err(|e| bad(e.to_string()))?;
        let at = rid.parse().map_err(|e: jiff::Error| bad(e.to_string()))?;
        let at =
            musubi_recurrence::recurrence_id(at, zone.as_ref()).map_err(|e| bad(e.to_string()))?;
        let mine = |p: &musubi_model::PlacementId| row.placement.is_none_or(|r| r == *p);
        let items = series.placements.iter().filter(|p| mine(&p.id));
        let items: Vec<_> = items.map(|p| p.item).collect();
        self.read(tenant, move |s| {
            for item in items {
                let Some(master) = s.item(item, Include::default())? else {
                    continue;
                };
                if let Some(own) = s.exception_at(master.collection, &master.key, at)? {
                    return Ok(Some(own));
                }
            }
            Ok(None)
        })
        .await
    }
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
            if now.get("status").and_then(Value::as_str) == Some("cancelled") {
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
