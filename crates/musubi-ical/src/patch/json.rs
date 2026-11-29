//! Patches as JSON: applying a `PatchObject` to a canonical item, and the
//! patch between two items.

use musubi_model::event::PatchObject;
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::{Res, refuse};

pub(crate) use musubi_model::patch::Map;

pub use musubi_model::patch::{apply, diff};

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
