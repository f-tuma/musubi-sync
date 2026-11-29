//! Patches over canonical documents: the one function the projection and the
//! overlay of accepted mutations both apply (docs/plan/phase3.md 4.4), so a
//! read from the overlay is byte for byte what the projection writes.

use musubi_model::event::PatchObject;
use musubi_model::store::{CanonicalJson, MutationOp};
use musubi_model::{CalendarEvent, CalendarTask, ContactCard, EntityKind, MutationError};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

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
/// that cannot be applied, a result that is not a document of `kind`, or a
/// field the canonical form would drop is `UnsupportedField` with those
/// pointers: no field is lost silently.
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
    match kind {
        EntityKind::Event => canonical::<CalendarEvent>(v),
        EntityKind::Task => canonical::<CalendarTask>(v),
        EntityKind::Contact => canonical::<ContactCard>(v),
        // Contact groups are not writable in phase 3 (plan 5.4).
        _ => None,
    }
    .ok_or_else(|| unsupported(all()))
}

/// Sets (or with `null` removes) the target of `path` in `doc`; `None` if the
/// pointer has an empty segment or its parent is not an object.
fn set(doc: &mut Value, path: &str, value: &Value) -> Option<()> {
    let segs: Vec<String> = path
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect();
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

/// `v` as canonical `T`; `None` if it is not one or if `T` drops a part of it.
fn canonical<T: Serialize + DeserializeOwned>(v: Value) -> Option<CanonicalJson> {
    let t: T = serde_json::from_value(v.clone()).ok()?;
    let back = serde_json::to_value(&t).ok()?;
    covers(&back, &v).then_some(())?;
    serde_json::value::to_raw_value(&t).ok()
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
}
