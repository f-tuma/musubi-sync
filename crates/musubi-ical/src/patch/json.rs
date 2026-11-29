//! Patches as JSON: applying a `PatchObject` to a canonical item, and the
//! patch between two items.

use musubi_model::event::PatchObject;
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::{Res, refuse, refuse_fields};

pub(crate) type Map = serde_json::Map<String, Value>;

/// Applies a JSCalendar/JSContact `PatchObject` to `doc` (RFC 8984 1.4.9):
/// each key is a JSON pointer without the leading `/`, `null` removes.
/// Every part before the last must exist, and no pointer may be a prefix of
/// another; either is `invalidPatch`, refused with the pointers.
pub(crate) fn apply(doc: &mut Value, patch: &PatchObject) -> Res<()> {
    for a in patch.keys() {
        if let Some(b) = patch.keys().find(|b| b.starts_with(&format!("{a}/"))) {
            return refuse_fields(vec![a.clone(), b.clone()], "overlapping pointers");
        }
    }
    for (pointer, value) in patch {
        let invalid = |reason: &str| refuse_fields(vec![pointer.clone()], reason);
        let tokens: Vec<String> = pointer
            .split('/')
            .map(|t| t.replace("~1", "/").replace("~0", "~"))
            .collect();
        let Some((last, path)) = tokens.split_last() else {
            continue;
        };
        let mut at = &mut *doc;
        for t in path {
            at = match at {
                Value::Object(m) => match m.get_mut(t) {
                    Some(v) => v,
                    None => return invalid("the pointer's parent does not exist"),
                },
                Value::Array(a) => match t.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                    Some(v) => v,
                    None => return invalid("no such array item"),
                },
                _ => return invalid("pointer into a scalar"),
            };
        }
        match (at, value) {
            (Value::Object(m), Value::Null) => {
                m.remove(last);
            }
            (Value::Object(m), v) => {
                m.insert(last.clone(), v.clone());
            }
            (Value::Array(a), v) => match last.parse::<usize>() {
                Ok(i) if i < a.len() && v.is_null() => {
                    a.remove(i);
                }
                Ok(i) if i < a.len() => a[i] = v.clone(),
                Ok(i) if i == a.len() && !v.is_null() => a.push(v.clone()),
                _ => return invalid("no such array item"),
            },
            _ => return invalid("pointer into a scalar"),
        }
    }
    Ok(())
}

/// Members whose entries [`diff`] patches one by one: maps keyed by id.
/// Contact lists are arrays without ids, so they are patched whole.
const DEEP: &[&str] = &["recurrenceOverrides", "participants", "alerts"];

/// The patch from `base` to `current` (canonical JSON of one item of any
/// kind): top-level members, and one pointer per entry of the members whose
/// entries have ids (overrides, participants, alerts), so that a three-way
/// merge sees per-entry changes. The codecs' `lift` and the engine's merge
/// share it.
pub fn diff(base: &Map, current: &Map) -> PatchObject {
    diff_in(base, current, DEEP)
}

fn diff_in(base: &Map, current: &Map, deep: &[&str]) -> PatchObject {
    let mut patch = PatchObject::new();
    let keys: std::collections::BTreeSet<&String> = base.keys().chain(current.keys()).collect();
    for k in keys {
        let (b, c) = (base.get(k), current.get(k));
        if b == c {
            continue;
        }
        if let (true, Some(Value::Object(b)), Some(Value::Object(c))) =
            (deep.contains(&k.as_str()), b, c)
        {
            for (id, v) in diff_in(b, c, &[]) {
                patch.insert(
                    format!("{k}/{}", id.replace('~', "~0").replace('/', "~1")),
                    v,
                );
            }
        } else {
            patch.insert(k.clone(), c.cloned().unwrap_or(Value::Null));
        }
    }
    patch
}

/// The canonical JSON object of `item`.
pub(crate) fn obj<T: serde::Serialize>(item: &T) -> Res<Map> {
    match serde_json::to_value(item) {
        Ok(Value::Object(m)) => Ok(m),
        _ => refuse("canonical form is not an object"),
    }
}

/// A string member, `""` when absent.
pub(crate) fn str_of(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).unwrap_or("")
}

/// The top-level members where `got` and `want` differ.
pub(crate) fn differing(got: &Map, want: &Map) -> Vec<String> {
    let keys: std::collections::BTreeSet<&String> = got.keys().chain(want.keys()).collect();
    keys.into_iter()
        .filter(|k| got.get(*k) != want.get(*k))
        .cloned()
        .collect()
}

/// The top-level members a patch touches.
pub(crate) fn members(patch: &PatchObject) -> Vec<String> {
    let top = patch
        .keys()
        .map(|k| k.split('/').next().unwrap_or("").to_owned());
    top.collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// `u` naming `fields` when it names none, so a refusal always says which
/// members it is about.
pub(crate) fn naming(mut u: Unsupported, fields: impl FnOnce() -> Vec<String>) -> Unsupported {
    if u.fields.is_empty() {
        u.fields = fields();
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers() {
        let mut doc = serde_json::json!({"title": "a", "list": [1, 2], "m": {}});
        let patch: PatchObject = serde_json::from_str(
            r#"{"title": null, "list/1": 3, "list/2": 4, "m/x~1y": {"excluded": true}}"#,
        )
        .unwrap();
        apply(&mut doc, &patch).unwrap();
        assert_eq!(
            doc,
            serde_json::json!({"list": [1, 3, 4], "m": {"x/y": {"excluded": true}}})
        );
        for (bad, fields) in [
            (r#"{"m/a/excluded": true}"#, vec!["m/a/excluded"]),
            (r#"{"q/a": 1}"#, vec!["q/a"]),
            (r#"{"m": {}, "m/x~1y": null}"#, vec!["m", "m/x~1y"]),
            (r#"{"list/7": 1}"#, vec!["list/7"]),
        ] {
            let mut d = doc.clone();
            let err = apply(&mut d, &serde_json::from_str(bad).unwrap()).unwrap_err();
            assert_eq!(err.fields, fields, "{bad}");
        }
        let back = diff_in(
            serde_json::json!({"title": "a", "m": {}})
                .as_object()
                .unwrap(),
            doc.as_object().unwrap(),
            &["m"],
        );
        assert_eq!(
            Value::Object(back),
            serde_json::json!({"title": null, "list": [1, 3, 4], "m/x~1y": {"excluded": true}})
        );
    }
}
