//! Patches over canonical documents: the one function the projection and the
//! overlay of accepted mutations both apply (docs/plan/phase3.md 4.4), so a
//! read from the overlay is byte for byte what the projection writes; and
//! the three-way merge of an incoming change with ours (5.2).

use jiff::Timestamp;
use musubi_model::event::PatchObject;
use musubi_model::patch;
use musubi_model::store::{CanonicalJson, ConflictRow, MutationOp, Pos};
use musubi_model::{
    CalendarEvent, CalendarTask, ContactCard, EntityId, EntityKind, MutationError, PlacementId,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::series;

/// The stamp the provider (or the engine, on a create) sets on every
/// write, never a mutation: theirs stands, never a conflict.
pub(crate) const STAMP: &str = "updated";

/// The entity's canonical form after `op` with `patch` on `doc` (its form
/// before, `None` if it has none); `None` after a delete. An update or a
/// delete of an entity without a form does not apply (`UnsupportedField`).
pub(crate) fn apply_op(
    kind: EntityKind,
    op: MutationOp,
    doc: Option<&CanonicalJson>,
    patch: &PatchObject,
) -> Result<Option<CanonicalJson>, MutationError> {
    let gone = || MutationError::UnsupportedField { fields: Vec::new() };
    Ok(match op {
        MutationOp::Create { .. } => Some(apply_patch(kind, None, patch)?),
        MutationOp::Update => Some(apply_patch(kind, Some(doc.ok_or_else(gone)?), patch)?),
        MutationOp::Delete => {
            doc.ok_or_else(gone)?;
            None
        }
    })
}

/// `doc` (`None` for a create, which starts from `{}`) with `patch` applied,
/// in the canonical form of `kind`.
///
/// `patch` is a JSCalendar/JSContact `PatchObject` (RFC 8984 1.4.9): each key
/// is a JSON pointer without its leading `/`, its value replaces the target
/// and `null` removes it; the target's parent must be an object. A pointer
/// that cannot be applied or a field the canonical form would drop is
/// `UnsupportedField` with those pointers: no field is lost silently. A
/// result that is not a document of `kind` is `InvalidDocument` naming the
/// field.
pub(crate) fn apply_patch(
    kind: EntityKind,
    doc: Option<&CanonicalJson>,
    patch: &PatchObject,
) -> Result<CanonicalJson, MutationError> {
    let unsupported = |fields: Vec<String>| MutationError::UnsupportedField { fields };
    let mut v = match doc {
        Some(d) => serde_json::from_str(d.get()).map_err(|_| unsupported(Vec::new()))?,
        None => Value::Object(Default::default()),
    };
    for (path, value) in patch {
        set(&mut v, path, value).ok_or_else(|| unsupported(vec![path.clone()]))?;
    }
    let all = || patch.keys().cloned().collect();
    let dropped = |whole: &Value, part: &Value| {
        let at = |v: &Value, path: &str| -> Option<Value> {
            segments(path)
                .iter()
                .try_fold(v, |v, s| v.as_object()?.get(s))
                .cloned()
        };
        let kept = |k: &String| match (at(whole, k), at(part, k)) {
            (Some(w), Some(p)) => covers(&w, &p),
            (None, Some(p)) => empty(&p),
            (_, None) => true,
        };
        let lost: Vec<String> = patch.keys().filter(|k| !kept(k)).cloned().collect();
        // Dropped from what the patch did not touch: still a refusal names
        // what it refuses.
        if lost.is_empty() { all() } else { lost }
    };
    match kind {
        EntityKind::Event => canonical::<CalendarEvent>(v, dropped),
        EntityKind::Task => canonical::<CalendarTask>(v, dropped),
        EntityKind::Contact => canonical::<ContactCard>(v, dropped),
        // Contact groups are not writable in phase 3 (plan 5.4).
        _ => Err(unsupported(all())),
    }
}

/// `v` in the canonical form of `kind`, its defaults written out; `None` if
/// it is no document of `kind`.
pub(crate) fn normal(kind: EntityKind, v: Value) -> Option<Value> {
    fn of<T: Serialize + DeserializeOwned>(v: Value) -> Option<Value> {
        serde_json::to_value(serde_json::from_value::<T>(v).ok()?).ok()
    }
    match kind {
        EntityKind::Event => of::<CalendarEvent>(v),
        EntityKind::Task => of::<CalendarTask>(v),
        EntityKind::Contact => of::<ContactCard>(v),
        _ => None,
    }
}

/// Sets (or with `null` removes) the target of `path` in `doc`; `None` if the
/// pointer has an empty segment or its parent is not an object.
pub(crate) fn set(doc: &mut Value, path: &str, value: &Value) -> Option<()> {
    let segs = segments(path);
    if segs.iter().any(String::is_empty) {
        return None;
    }
    let (last, parents) = segs.split_last()?;
    let mut cur = doc;
    for s in parents {
        cur = cur.as_object_mut()?.get_mut(s)?;
    }
    let o = cur.as_object_mut()?;
    if value.is_null() {
        o.remove(last);
    } else {
        o.insert(last.clone(), value.clone());
    }
    Some(())
}

/// The unescaped segments of the JSON pointer `path` (without its leading `/`).
pub(crate) fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// `v` as canonical `T`. `InvalidDocument` naming the field if `v` is not
/// one (a required field missing, a value of the wrong type);
/// `UnsupportedField` with what `dropped` finds missing in the canonical form
/// (its first argument) of `v` if `T` drops a part of it.
fn canonical<T: Serialize + DeserializeOwned>(
    v: Value,
    dropped: impl Fn(&Value, &Value) -> Vec<String>,
) -> Result<CanonicalJson, MutationError> {
    let t: T =
        serde_path_to_error::deserialize(&v).map_err(|e| MutationError::InvalidDocument {
            reason: e.to_string(),
        })?;
    let invalid = |e: serde_json::Error| MutationError::InvalidDocument {
        reason: e.to_string(),
    };
    let back = serde_json::to_value(&t).map_err(invalid)?;
    if !covers(&back, &v) {
        let fields = dropped(&back, &v);
        return Err(MutationError::UnsupportedField { fields });
    }
    serde_json::value::to_raw_value(&t).map_err(invalid)
}

/// Every value of `part` is in `whole`, which may add defaults and leave out
/// empty values (`skip_serializing_if`).
fn covers(whole: &Value, part: &Value) -> bool {
    match (whole, part) {
        (Value::Object(w), Value::Object(p)) => p.iter().all(|(k, pv)| match w.get(k) {
            Some(wv) => covers(wv, pv),
            None => empty(pv),
        }),
        _ => whole == part,
    }
}

fn empty(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::Bool(true) => false,
    }
}

/// A losing value of a merge: `field` (a pointer, `""` for the whole
/// document) as ours, theirs and the base had it; `None` = absent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Lost {
    pub field: String,
    pub ours: Option<Value>,
    pub theirs: Option<Value>,
    pub base: Option<Value>,
}

impl Lost {
    /// The row of `conflicts` for `placement`; it settles the deliveries of
    /// `mutations` ([`ConflictRow::mutations`]).
    pub(crate) fn row(
        self,
        entity: EntityId,
        placement: Option<PlacementId>,
        at: Timestamp,
        mutations: &[Pos],
    ) -> ConflictRow {
        let json = |v: Option<Value>| v.and_then(|v| serde_json::value::to_raw_value(&v).ok());
        ConflictRow {
            entity,
            placement,
            field: self.field,
            ours: json(self.ours),
            theirs: json(self.theirs),
            base: json(self.base),
            at,
            mutations: mutations.to_vec(),
        }
    }
}

/// Whether the patch pointers `a` and `b` name the same value or one
/// inside the other (`""` is the whole document).
pub(crate) fn overlaps(a: &str, b: &str) -> bool {
    let within = |x: &str, y: &str| {
        x.is_empty()
            || y.strip_prefix(x)
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    };
    within(a, b) || within(b, a)
}

/// Whether two documents differ at most in the [`STAMP`].
pub(crate) fn same(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            let rest = |m: &patch::Map| {
                let mut m = m.clone();
                m.remove(STAMP);
                m
            };
            a == b || rest(a) == rest(b)
        }
        _ => a == b,
    }
}

/// The three-way merge of docs/plan/phase3.md 5.2: `theirs` (an incoming
/// change) with the changes of `ours` since `base` that do not overlap
/// theirs. Where both changed the same field differently, theirs wins and
/// ours is [`Lost`]. Both see per-entry changes of the maps with ids
/// ([`musubi_model::patch::diff`]: one exception per occurrence, one
/// participant, one alert); a list both changed (a contact's emails) merges
/// per element: theirs, without the elements ours removed, with those ours
/// added; not the rules of a series, which are one answer to when it is. A
/// change against a deletion loses the whole document (`""`).
///
/// Where ours moved a series with exceptions or with an end, the exceptions
/// and the end of theirs move with it ([`series::follow`]); where theirs
/// moved it elsewhere, theirs wins the whole move with our changes of the
/// exceptions.
pub(crate) fn merge3(
    kind: EntityKind,
    base: Option<&CanonicalJson>,
    ours: Option<&CanonicalJson>,
    theirs: Option<&CanonicalJson>,
) -> (Option<CanonicalJson>, Vec<Lost>) {
    let moved = match (base, ours, theirs) {
        (Some(b), Some(o), Some(t)) => merge_moved(kind, b, o, t),
        _ => None,
    };
    moved.unwrap_or_else(|| merge_members(kind, base, ours, theirs))
}

/// [`merge3`] where ours moved a series that has exceptions or an end;
/// `None` where it did not.
fn merge_moved(
    kind: EntityKind,
    base: &CanonicalJson,
    ours: &CanonicalJson,
    theirs: &CanonicalJson,
) -> Option<(Option<CanonicalJson>, Vec<Lost>)> {
    let (b, o, t) = (
        series::object(base).ok()?,
        series::object(ours).ok()?,
        series::object(theirs).ok()?,
    );
    let changed = series::times_of(&patch::diff(&b, &o));
    let follows = |m: &patch::Map| series::excepted(m) || series::bounded(m);
    if changed.is_empty() || b == t || ![&b, &o, &t].into_iter().any(follows) {
        return None;
    }
    let times = series::asked(kind, base, &o, &changed);
    let theirs_times = series::times_of(&patch::diff(&b, &t));
    let theirs_times = series::asked(kind, base, &t, &theirs_times);
    let agreed = |(k, v): (&String, &Value)| theirs_times.get(k).is_none_or(|tv| tv == v);
    let from = series::moved(kind, base, &times).ok();
    if let (true, Some(from), Ok(to)) = (
        times.iter().all(agreed),
        &from,
        series::along_with(kind, ours, &times, &theirs_times)
            .and_then(|times| series::moved(kind, theirs, &times)),
    ) {
        return Some(merge_members(kind, Some(from), Some(ours), Some(&to)));
    }
    // Our own changes of the exceptions, without the keys that only moved.
    let from = from.and_then(|f| series::object(&f).ok());
    let edits = series::override_edits(from.as_ref().unwrap_or(&b), &o);
    let lost = times.keys().chain(edits.keys()).map(|k| Lost {
        field: k.clone(),
        ours: patch::at(&o, k).cloned(),
        theirs: patch::at(&t, k).cloned(),
        base: patch::at(&b, k).cloned(),
    });
    let mut lost: Vec<Lost> = lost.collect();
    let mut rest = o.clone();
    for k in changed
        .keys()
        .map(String::as_str)
        .chain([series::OVERRIDES])
    {
        match b.get(k) {
            Some(v) => rest.insert(k.to_owned(), v.clone()),
            None => rest.remove(k),
        };
    }
    let rest = serde_json::value::to_raw_value(&rest).ok()?;
    let (doc, more) = merge_members(kind, Some(base), Some(&rest), Some(theirs));
    lost.extend(more);
    Some((doc, lost))
}

/// The merge of [`merge3`] member by member.
fn merge_members(
    kind: EntityKind,
    base: Option<&CanonicalJson>,
    ours: Option<&CanonicalJson>,
    theirs: Option<&CanonicalJson>,
) -> (Option<CanonicalJson>, Vec<Lost>) {
    let val =
        |d: Option<&CanonicalJson>| d.and_then(|d| serde_json::from_str::<Value>(d.get()).ok());
    let (b, o, t) = (val(base), val(ours), val(theirs));
    if same(&o, &b) || o == t {
        return (theirs.cloned(), Vec::new());
    }
    // A stamp alone is no edit a deletion of ours would lose to.
    if t == b || (o.is_none() && same(&t, &b)) {
        return (ours.cloned(), Vec::new());
    }
    let (Some(Value::Object(bm)), Some(Value::Object(om)), Some(Value::Object(tm))) = (&b, &o, &t)
    else {
        let lost = Lost {
            field: String::new(),
            ours: o,
            theirs: t,
            base: b,
        };
        return (theirs.cloned(), vec![lost]);
    };
    // A map both sides started (the first exception, participant or alert)
    // merges per member, as if the base had it empty.
    let mut bm = bm.clone();
    for (k, v) in om {
        if v.is_object() && tm.get(k).is_some_and(Value::is_object) {
            bm.entry(k.clone())
                .or_insert_with(|| Value::Object(Default::default()));
        }
    }
    let bm = &bm;
    let (op, tp) = (patch::diff(bm, om), patch::diff(bm, tm));
    let at = |doc: &Value, k: &str| doc.pointer(&format!("/{k}")).cloned();
    let mut keep = PatchObject::new();
    let mut lost = Vec::new();
    for (k, ov) in op.into_iter().filter(|(k, _)| k != STAMP) {
        let overlap = |tk: &String| overlaps(tk, &k);
        if tp.get(&k) == Some(&ov) {
            continue; // the same change on both sides
        }
        match (bm.get(&k), om.get(&k), tm.get(&k)) {
            (Some(Value::Array(ba)), Some(Value::Array(oa)), Some(Value::Array(ta)))
                if tp.contains_key(&k) && !series::TIMES.contains(&k.as_str()) =>
            {
                let mut merged: Vec<Value> = ta
                    .iter()
                    .filter(|v| !ba.contains(v) || oa.contains(v))
                    .cloned()
                    .collect();
                merged.extend(
                    oa.iter()
                        .filter(|v| !ba.contains(v) && !ta.contains(v))
                        .cloned(),
                );
                keep.insert(k, Value::Array(merged));
            }
            _ if tp.keys().any(overlap) => lost.push(Lost {
                ours: at(o.as_ref().expect("object"), &k),
                theirs: at(t.as_ref().expect("object"), &k),
                base: at(b.as_ref().expect("object"), &k),
                field: k,
            }),
            _ => {
                keep.insert(k, ov);
            }
        }
    }
    // One pointer at a time: one that no longer fits theirs is lost alone.
    let mut doc = theirs.cloned();
    for (k, v) in keep {
        let one = PatchObject::from_iter([(k.clone(), v)]);
        match apply_patch(kind, doc.as_ref(), &one) {
            Ok(d) => doc = Some(d),
            Err(_) => lost.push(Lost {
                ours: at(o.as_ref().expect("object"), &k),
                theirs: at(t.as_ref().expect("object"), &k),
                base: at(b.as_ref().expect("object"), &k),
                field: k,
            }),
        }
    }
    (doc, lost)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn patch(v: Value) -> PatchObject {
        v.as_object().expect("object").clone()
    }

    fn event() -> CanonicalJson {
        apply_patch(
            EntityKind::Event,
            None,
            &patch(json!({
                "uid": "u1",
                "title": "Standup",
                "start": "2026-12-01T09:00:00",
                "duration": "PT30M",
                "timeZone": "Europe/Prague",
            })),
        )
        .expect("create")
    }

    #[test]
    fn a_stamp_alone_is_no_edit() {
        let ev = event();
        let with = |p: Value| apply_patch(EntityKind::Event, Some(&ev), &patch(p)).expect("patch");
        let stamped = with(json!({ "updated": "2026-12-22T10:00:00Z" }));
        let later = with(json!({ "updated": "2026-12-22T11:00:00Z" }));
        let merge = |b, o, t| {
            let (doc, lost) = merge3(EntityKind::Event, b, o, t);
            (doc.map(|d| d.get().to_owned()), lost.len())
        };
        // Theirs: our deletion stands.
        assert_eq!(merge(Some(&ev), None, Some(&stamped)), (None, 0));
        // Ours: a deletion of theirs stands, and theirs' stamp.
        assert_eq!(merge(Some(&ev), Some(&stamped), None), (None, 0));
        let theirs = Some(later.get().to_owned());
        assert_eq!(merge(Some(&ev), Some(&stamped), Some(&later)), (theirs, 0));
        // An edit is one.
        let edited = with(json!({ "title": "Retro" }));
        assert_eq!(merge(Some(&ev), None, Some(&edited)).1, 1);
    }

    #[test]
    fn overlapping_pointers_are_equal_or_nested() {
        assert!(overlaps("title", "title"));
        assert!(overlaps("alerts", "alerts/1/trigger"));
        assert!(overlaps("alerts/1/trigger", "alerts"));
        assert!(overlaps("", "title"));
        assert!(!overlaps("title", "titles"));
        assert!(!overlaps("alerts/1", "alerts/10"));
    }

    #[test]
    fn pointers_set_and_remove_fields() {
        let ev = event();
        let out = apply_patch(
            EntityKind::Event,
            Some(&ev),
            &patch(json!({ "title": "Retro", "timeZone": null, "description": "" })),
        )
        .expect("patch");
        let v: Value = serde_json::from_str(out.get()).expect("json");
        assert_eq!(v["title"], "Retro");
        assert!(v["timeZone"].is_null(), "{v}");
        // The same inputs give the same bytes.
        let again = apply_patch(
            EntityKind::Event,
            Some(&ev),
            &patch(json!({ "title": "Retro", "timeZone": null, "description": "" })),
        )
        .expect("patch");
        assert_eq!(out.get(), again.get());
    }

    #[test]
    fn unknown_fields_and_bad_pointers_are_refused() {
        let ev = event();
        for (p, field) in [
            (json!({ "noSuchField": 1 }), "noSuchField"),
            (json!({ "missing/child": 1 }), "missing/child"),
            (json!({ "/title": "x" }), "/title"),
            (json!({ "title/x": "x" }), "title/x"),
        ] {
            match apply_patch(EntityKind::Event, Some(&ev), &patch(p)) {
                Err(MutationError::UnsupportedField { fields }) => {
                    assert_eq!(fields, vec![field.to_owned()]);
                }
                other => panic!("{field}: {other:?}"),
            }
        }
        assert!(
            apply_patch(EntityKind::ContactGroup, None, &PatchObject::new()).is_err(),
            "contact groups are not writable"
        );
    }

    /// K11 8.5: a create without `uid` named every field as unsupported.
    #[test]
    fn an_invalid_document_names_its_field() {
        let no_uid = json!({ "title": "Standup", "start": "2026-12-01T09:00:00",
                             "duration": "PT30M", "timeZone": "Europe/Prague" });
        for (kind, p, reason) in [
            (EntityKind::Event, no_uid, "missing field `uid`"),
            (
                EntityKind::Task,
                json!({ "title": "x" }),
                "missing field `uid`",
            ),
            (
                EntityKind::Event,
                json!({ "uid": "u1", "title": 5 }),
                "title: invalid type: integer `5`, expected a string",
            ),
        ] {
            match apply_patch(kind, None, &patch(p)) {
                Err(MutationError::InvalidDocument { reason: r }) => assert_eq!(r, reason),
                other => panic!("{reason}: {other:?}"),
            }
        }
    }

    fn doc(kind: EntityKind, v: Value) -> CanonicalJson {
        apply_patch(kind, None, &patch(v)).expect("create")
    }

    fn ev(extra: Value) -> CanonicalJson {
        let mut v = json!({
            "uid": "u1", "title": "Standup", "start": "2026-12-01T09:00:00",
            "duration": "PT30M", "timeZone": "Europe/Prague",
        });
        v.as_object_mut().unwrap().extend(patch(extra));
        doc(EntityKind::Event, v)
    }

    fn json_of(d: &Option<CanonicalJson>) -> Value {
        serde_json::from_str(d.as_ref().expect("a document").get()).unwrap()
    }

    #[test]
    fn different_fields_both_stay() {
        let base = ev(json!({}));
        let ours = ev(json!({ "title": "Retro" }));
        let theirs = ev(json!({ "description": "room 2" }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        let v = json_of(&d);
        assert_eq!(
            (v["title"].as_str(), v["description"].as_str()),
            (Some("Retro"), Some("room 2"))
        );
        assert!(lost.is_empty());
    }

    #[test]
    fn the_stamp_is_theirs_and_never_a_conflict() {
        let base = ev(json!({ "updated": "2026-11-01T00:00:00Z" }));
        let ours = ev(json!({ "updated": "2026-11-02T00:00:00Z", "title": "Retro" }));
        let theirs = ev(json!({ "updated": "2026-11-03T00:00:00Z", "description": "room 2" }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        let v = json_of(&d);
        assert_eq!(v[STAMP], "2026-11-03T00:00:00Z");
        assert_eq!(v["title"], "Retro");
        assert!(lost.is_empty(), "{lost:?}");
    }

    #[test]
    fn the_same_field_keeps_theirs_and_loses_ours() {
        let base = ev(json!({}));
        let ours = ev(json!({ "title": "Retro" }));
        let theirs = ev(json!({ "title": "Planning" }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        assert_eq!(json_of(&d)["title"], "Planning");
        assert_eq!(lost.len(), 1);
        let l = &lost[0];
        assert_eq!(l.field, "title");
        assert_eq!(
            (l.ours.clone(), l.theirs.clone(), l.base.clone()),
            (
                Some(json!("Retro")),
                Some(json!("Planning")),
                Some(json!("Standup"))
            )
        );
    }

    #[test]
    fn an_update_against_a_delete_loses_the_whole_document() {
        let base = ev(json!({}));
        let ours = ev(json!({ "title": "Retro" }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), None);
        assert!(d.is_none(), "the deletion wins");
        assert_eq!(lost.len(), 1);
        assert_eq!(
            (lost[0].field.as_str(), lost[0].theirs.is_none()),
            ("", true)
        );
        // And ours deleted against their update.
        let theirs = ev(json!({ "title": "Planning" }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), None, Some(&theirs));
        assert_eq!(json_of(&d)["title"], "Planning");
        assert_eq!((lost[0].field.as_str(), lost[0].ours.is_none()), ("", true));
    }

    #[test]
    fn contact_lists_merge_per_element() {
        let card = |emails: &[&str]| {
            let emails: Vec<Value> = emails.iter().map(|a| json!({ "address": a })).collect();
            doc(
                EntityKind::Contact,
                json!({ "uid": "c1", "emails": emails }),
            )
        };
        let base = card(&["a@x", "b@x"]);
        let ours = card(&["a@x", "c@x"]); // removed b, added c
        let theirs = card(&["a@x", "b@x", "d@x"]); // added d
        let (d, lost) = merge3(EntityKind::Contact, Some(&base), Some(&ours), Some(&theirs));
        let v = json_of(&d);
        let got: Vec<&str> = v["emails"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["address"].as_str().unwrap())
            .collect();
        assert_eq!(got, ["a@x", "d@x", "c@x"]);
        assert!(lost.is_empty());
    }

    #[test]
    fn exceptions_merge_per_occurrence() {
        let base = ev(json!({ "recurrenceRules": ["FREQ=DAILY"] }));
        let with =
            |o: Value| ev(json!({ "recurrenceRules": ["FREQ=DAILY"], "recurrenceOverrides": o }));
        let ours = with(json!({ "2026-12-02T09:00:00": { "title": "Ours" } }));
        let theirs = with(json!({ "2026-12-03T09:00:00": { "title": "Theirs" } }));
        let (d, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        let o = &json_of(&d)["recurrenceOverrides"];
        assert_eq!(o["2026-12-02T09:00:00"]["title"], "Ours");
        assert_eq!(o["2026-12-03T09:00:00"]["title"], "Theirs");
        assert!(lost.is_empty());
    }

    /// The standup of [`event`] every day with 3 Dec renamed, after `edits`.
    fn series(edits: Value) -> CanonicalJson {
        let made = json!({
            "recurrenceRules": ["FREQ=DAILY;COUNT=5"],
            "recurrenceOverrides": { "2026-12-03T09:00:00": { "title": "Demo" } },
        });
        let doc = apply_patch(EntityKind::Event, Some(&event()), &patch(made)).expect("series");
        series::moved(EntityKind::Event, &doc, &patch(edits)).expect("edit")
    }

    /// An exception the provider changed meanwhile moves with our series.
    #[test]
    fn exceptions_of_theirs_move_with_our_series() {
        let base = series(json!({}));
        let ours = series(json!({ "start": "2026-12-01T10:00:00" }));
        let theirs = json!({
            "recurrenceOverrides/2026-12-03T09:00:00/title": "Review",
            "recurrenceOverrides/2026-12-04T09:00:00": { "excluded": true },
        });
        let theirs = apply_patch(EntityKind::Event, Some(&base), &patch(theirs)).expect("theirs");
        let (doc, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        assert!(lost.is_empty(), "{lost:?}");
        let doc = json_of(&doc);
        assert_eq!(doc["start"], "2026-12-01T10:00:00");
        assert_eq!(
            doc["recurrenceOverrides"],
            json!({
                "2026-12-03T10:00:00": { "title": "Review" },
                "2026-12-04T10:00:00": { "excluded": true },
            })
        );
    }

    /// Moved on both sides: theirs stands whole, never their series with
    /// exceptions at our times; our other edits stay.
    #[test]
    fn a_series_moved_on_both_sides_is_theirs() {
        let base = series(json!({}));
        let ours = series(json!({ "start": "2026-12-01T10:00:00" }));
        let ours = apply_patch(
            EntityKind::Event,
            Some(&ours),
            &patch(json!({ "description": "Room 2" })),
        )
        .expect("ours");
        let theirs = series(json!({ "start": "2026-12-01T11:00:00" }));
        let (doc, lost) = merge3(EntityKind::Event, Some(&base), Some(&ours), Some(&theirs));
        let fields: Vec<_> = lost.iter().map(|l| l.field.as_str()).collect();
        assert_eq!(fields, ["start"]);
        let doc = json_of(&doc);
        assert_eq!(doc["start"], "2026-12-01T11:00:00");
        assert_eq!(doc["description"], "Room 2");
        assert_eq!(
            doc["recurrenceOverrides"],
            json!({ "2026-12-03T11:00:00": { "title": "Demo" } })
        );
    }

    /// Every day at 9:00 of the zone-less [`event`]'s day until `until`.
    fn until(until: &str) -> CanonicalJson {
        let rule = format!("FREQ=DAILY;UNTIL={until}");
        let made = json!({ "timeZone": "Etc/UTC", "recurrenceRules": [rule] });
        apply_patch(EntityKind::Event, Some(&event()), &patch(made)).expect("series")
    }

    /// The start and the rules of the merge, and the lost fields.
    fn merged(
        base: &CanonicalJson,
        ours: &CanonicalJson,
        theirs: &CanonicalJson,
    ) -> (Value, Value, Vec<String>) {
        let (doc, lost) = merge3(EntityKind::Event, Some(base), Some(ours), Some(theirs));
        let doc = json_of(&doc);
        let lost = lost.into_iter().map(|l| l.field).collect();
        (doc["start"].clone(), doc["recurrenceRules"].clone(), lost)
    }

    /// One side moves the series, the other ends it later: both hold, and
    /// the last occurrence of the new end is in.
    #[test]
    fn an_end_changed_meanwhile_moves_with_the_series() {
        let base = until("20261205T090000Z");
        let edit = |v| series::moved(EntityKind::Event, &base, &patch(v)).expect("edit");
        let moved = edit(json!({ "start": "2026-12-01T10:00:00" }));
        let longer = edit(json!({ "recurrenceRules": ["FREQ=DAILY;UNTIL=20261208T090000Z"] }));
        for (ours, theirs) in [(&moved, &longer), (&longer, &moved)] {
            let (start, rules, lost) = merged(&base, ours, theirs);
            assert_eq!(start, "2026-12-01T10:00:00");
            assert_eq!(rules, json!(["FREQ=DAILY;UNTIL=20261208T100000Z"]));
            assert!(lost.is_empty(), "{lost:?}");
        }
        // Moved on both sides: theirs, with its own end.
        let theirs = edit(json!({ "start": "2026-12-01T11:00:00" }));
        let (start, rules, lost) = merged(&base, &moved, &theirs);
        assert_eq!(start, "2026-12-01T11:00:00");
        assert_eq!(rules, json!(["FREQ=DAILY;UNTIL=20261205T110000Z"]));
        assert_eq!(lost, ["start"]);
    }

    /// Two rules are not both the user's: theirs stands and ours is told.
    #[test]
    fn a_rule_changed_on_both_sides_is_theirs() {
        let with = |r: &str| ev(json!({ "recurrenceRules": [r] }));
        let (start, rules, lost) = merged(
            &with("FREQ=DAILY"),
            &with("FREQ=WEEKLY"),
            &with("FREQ=MONTHLY"),
        );
        assert_eq!(start, json_of(&Some(event()))["start"]);
        assert_eq!(rules, json!(["FREQ=MONTHLY"]));
        assert_eq!(lost, ["recurrenceRules"]);
    }
}
