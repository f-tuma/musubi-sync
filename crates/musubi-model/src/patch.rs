//! Patches between canonical JSON documents of any kind: applying a
//! JSCalendar/JSContact `PatchObject`, and the patch between two documents.
//! The one implementation of both: `musubi-ical` (codecs' `encode` and
//! `lift`), the engine (three-way merge) and the test kit share it
//! (docs/plan/phase3.md K7).

use serde_json::Value;

use crate::event::PatchObject;
use crate::write::Unsupported;

/// A JSON object: a canonical document of any kind.
pub type Map = serde_json::Map<String, Value>;

fn refuse_fields<T>(fields: Vec<String>, reason: &str) -> Result<T, Unsupported> {
    let mut u = Unsupported::new(reason);
    u.fields = fields;
    Err(u)
}

/// Applies a JSCalendar/JSContact `PatchObject` to `doc` (RFC 8984 1.4.9):
/// each key is a JSON pointer without the leading `/`, `null` removes.
/// Every part before the last must exist, and no pointer may be a prefix of
/// another; either is `invalidPatch`, refused with the pointers.
pub fn apply(doc: &mut Value, patch: &PatchObject) -> Result<(), Unsupported> {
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

/// The value at JSON pointer `pointer` (without its leading `/`) of `doc`;
/// `None` when a part of the path is missing.
pub fn at<'a>(doc: &'a Map, pointer: &str) -> Option<&'a Value> {
    let mut steps = pointer
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"));
    let mut v = doc.get(&steps.next()?)?;
    for t in steps {
        v = match v {
            Value::Object(m) => m.get(&t)?,
            Value::Array(a) => a.get(t.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(v)
}

/// What a provider does not store of a document as it is, as JSON pointers
/// into the document (without the leading `/`): the by-product of a
/// codec's `project`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lost {
    /// Values the projection holds in another form (a due time as its
    /// date): a change of one shows in the projection, unless only the
    /// part the provider lacks changed.
    pub changed: Vec<String>,
    /// Values the projection leaves out: no change of one shows in it.
    pub dropped: Vec<String>,
}

impl Lost {
    /// Records `pointer` as held in another form.
    pub fn change(&mut self, pointer: impl Into<String>) {
        self.changed.push(pointer.into());
    }

    /// Records `pointer` as left out.
    pub fn drop(&mut self, pointer: impl Into<String>) {
        self.dropped.push(pointer.into());
    }

    /// Nothing is lost.
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.dropped.is_empty()
    }

    /// The pointers a patch from document `old` (which loses `before`) to
    /// `new` (which loses `self`) must be refused for, sorted: a value the
    /// patch sets that the provider would not store as it is, and a value
    /// it changes or removes that the projection of `old` left out, since
    /// the provider would never see that edit. A lost value that stays as
    /// it is, is not listed, nor is the removal of one held in another form.
    pub fn refused(&self, before: &Lost, old: &Map, new: &Map) -> Vec<String> {
        let differs = |f: &&String| at(old, f) != at(new, f);
        let set = self.changed.iter().chain(&self.dropped).filter(differs);
        let unseen = before.dropped.iter().filter(differs);
        let replaced = before
            .changed
            .iter()
            .filter(|f| differs(f) && at(new, f).is_some());
        let mut out: Vec<String> = set.chain(unseen).chain(replaced).cloned().collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Members whose entries [`diff`] patches one by one: maps keyed by id.
/// Contact lists are arrays without ids, so they are patched whole.
const DEEP: &[&str] = &["recurrenceOverrides", "participants", "alerts"];

/// The patch from `base` to `current` (canonical JSON of one item of any
/// kind): top-level members, and one pointer per entry of the members whose
/// entries have ids (overrides, participants, alerts), so that a three-way
/// merge sees per-entry changes. The codecs' `lift` and the engine's merge
/// share it (`musubi_ical::diff` re-exports it).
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
