//! What a provider can store of a mutation (docs/plan/phase3.md 5.4). The
//! codec alone knows: [`WriteFn::project`] is the part of a document the
//! provider keeps, [`WriteFn::encode`] refuses what it cannot write. Accept
//! asks before anything is logged, delivery builds the write the same way,
//! so a field either reaches the provider or its mutation is refused.

use std::collections::BTreeSet;

use jiff::Timestamp;
use musubi_model::event::PatchObject;
use musubi_model::patch::{self, Map};
use musubi_model::store::{CanonicalJson, CollectionState, Include, ItemView};
use musubi_model::write::Unsupported;
use musubi_model::{
    CollectionId, EntityKind, ItemId, MutationError, Raw, Storage, StoreError, TenantStore,
};
use serde_json::Value;

use crate::{Codecs, EngineError, Inner, WriteFn, ingest, merge};

/// The provider's side of a write: the state and the raw content it has of
/// the item; `None` for one it never had.
pub(crate) struct Theirs {
    state: CanonicalJson,
    raw: Raw,
}

impl Theirs {
    pub(crate) fn state(&self) -> &CanonicalJson {
        &self.state
    }

    pub(crate) fn into_raw(self) -> Raw {
        self.raw
    }

    /// `None` for a provisional item (an empty validator), whose content is
    /// ours. An item whose content does not decode cannot be written over.
    pub(crate) fn of(item: &ItemView, codecs: &Codecs) -> Result<Option<Self>, Unsupported> {
        if item.validator.0.is_empty() {
            return Ok(None);
        }
        let state = ingest::provider_state(item, codecs);
        match (state, item.raw.clone()) {
            (Some(state), Some(raw)) => Ok(Some(Theirs { state, raw })),
            _ => Err(Unsupported::new("the item does not decode")),
        }
    }
}

/// The content that brings the provider from `theirs` to `doc`, with the
/// projection it then has; `None` if it has it already.
pub(crate) fn body(
    wf: &WriteFn,
    doc: &CanonicalJson,
    theirs: Option<&Theirs>,
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Unsupported> {
    // `updated` is the engine's to set: the provider's (or the one our
    // create carried) is no change of ours.
    let projected = |doc: &CanonicalJson, what: &str| {
        let m = projection(wf, doc).ok_or_else(|| Unsupported::new(what))?;
        Ok(unstamped(m))
    };
    let mut ours = projected(doc, "the entity does not project")?;
    let base = match theirs {
        Some(t) => projected(&t.state, "the item does not project")?,
        None => Map::new(),
    };
    let mut p = patch::diff(&base, &ours);
    if theirs.is_none() {
        // The codec has no clock and iCalendar needs a DTSTAMP (K4), which
        // holds whole seconds.
        let failed = |e: String| Unsupported::new(e);
        let at = Timestamp::from_second(now.as_second()).map_err(|e| failed(e.to_string()))?;
        let at = serde_json::to_value(at).map_err(|e| failed(e.to_string()))?;
        p.insert(merge::STAMP.into(), at.clone());
        ours.insert(merge::STAMP.into(), at);
    } else if p.is_empty() {
        return Ok(None);
    }
    let raw = (wf.encode)(theirs.map(|t| &t.raw), &p)?;
    Ok(Some((raw, ours)))
}

/// The codec's projection of `doc`, as a JSON object.
pub(crate) fn projection(wf: &WriteFn, doc: &CanonicalJson) -> Option<Map> {
    let v: Value = serde_json::from_str(doc.get()).ok()?;
    match (wf.project)(&v)? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A projection without the time of the last change, which every write moves.
pub(crate) fn unstamped(mut m: Map) -> Map {
    m.remove(merge::STAMP);
    m
}

/// Refuses `patch`, which makes `before` (`None` for a create) `after`, with
/// the fields that some of `targets` cannot store: the collections the
/// entity is in, each with its item (`None` until the provider has one). A
/// collection whose provider writes no `kind` refuses nothing: its
/// deliveries wait.
pub(crate) fn check<S: Storage>(
    inner: &Inner<S>,
    store: &S::Tenant,
    kind: EntityKind,
    patch: &PatchObject,
    before: Option<&CanonicalJson>,
    after: &CanonicalJson,
    targets: &[(CollectionId, Option<ItemId>)],
) -> Result<(), EngineError> {
    let cols = store.collections()?;
    let mut fields = BTreeSet::new();
    for (col, item) in targets {
        let Some(col) = cols.iter().find(|c| c.id == *col) else {
            continue;
        };
        let Some((wf, codecs)) = writer(inner, col, kind)? else {
            continue;
        };
        let view = match item {
            Some(id) => {
                let inc = Include {
                    placements: false,
                    raw: true,
                };
                store.item(*id, inc)?
            }
            None => None,
        };
        let refused = |u: Unsupported| match u.fields.is_empty() {
            true => patch.keys().cloned().collect(),
            false => u.fields,
        };
        let checked = view
            .as_ref()
            .map_or(Ok(None), |i| Theirs::of(i, &codecs))
            .and_then(|theirs| {
                let state = theirs.as_ref().map(|t| &t.state);
                let lost = dropped(&wf, kind, patch, Some(before), after, state)?;
                if !lost.is_empty() {
                    return Ok(lost);
                }
                body(&wf, after, theirs.as_ref(), Timestamp::now()).map(|_| Vec::new())
            });
        fields.extend(checked.unwrap_or_else(refused));
    }
    if fields.is_empty() {
        return Ok(());
    }
    let fields = fields.into_iter().collect();
    Err(MutationError::UnsupportedField { fields }.into())
}

fn writer<S: Storage>(
    inner: &Inner<S>,
    col: &CollectionState,
    kind: EntityKind,
) -> Result<Option<(WriteFn, Codecs)>, StoreError> {
    let rec = inner.control.account(col.account)?;
    let codecs = rec.and_then(|r| inner.providers.get(&r.provider).map(|(_, c)| *c));
    Ok(codecs.and_then(|c| Some((c.writer(kind)?, c))))
}

/// Pointers to the values under `patch` that a write of `after` would leave
/// out without a word: the projection has nothing of them. A value the
/// projection only rewrites (another map key, order or spelling) is not
/// lost, nor one the provider has already (`theirs`), nor a default.
///
/// `before` is the document the patch changed (`Some(None)`: a create), so a
/// value it had already is no change; it also tells a value the patch
/// removes, which is lost when the provider has it and lets nobody write
/// it. `None` if it is no longer known (a delivery).
pub(crate) fn dropped(
    wf: &WriteFn,
    kind: EntityKind,
    patch: &PatchObject,
    before: Option<Option<&CanonicalJson>>,
    after: &CanonicalJson,
    theirs: Option<&CanonicalJson>,
) -> Result<Vec<String>, Unsupported> {
    let parse = |d: Option<&CanonicalJson>| {
        d.map(|d| serde_json::from_str::<Value>(d.get()))
            .transpose()
            .map_err(|e| Unsupported::new(e.to_string()))
    };
    let codec = Codec { wf, kind };
    let judged = |v: Value| {
        codec
            .doc(v)
            .ok_or_else(|| Unsupported::new("the entity does not project"))
    };
    let (before, theirs) = (parse(before.flatten())?, parse(theirs)?);
    let after = judged(parse(Some(after))?.unwrap_or_default())?;
    let mut gone = Vec::new();
    let mut out = Vec::new();
    for pointer in patch.keys().filter(|k| *k != merge::STAMP) {
        let path = merge::segments(pointer);
        let find = |d: &Option<Value>| d.as_ref().and_then(|d| get(d, &path)).cloned();
        let (b, t) = (find(&before), find(&theirs));
        if get(&after.v, &path).is_some() {
            codec.walk(&after, &path, pointer, b.as_ref(), t.as_ref(), &mut out);
        }
        if let Some(b) = b {
            removed(&b, get(&after.v, &path), path, pointer.clone(), &mut gone);
        }
    }
    if let (Some(theirs), false) = (theirs, gone.is_empty()) {
        let theirs = judged(theirs)?;
        for (path, name) in gone {
            if get(&theirs.v, &path).is_some() && !codec.stores(&theirs, &path, None) {
                out.push(name);
            }
        }
    }
    Ok(out)
}

/// Paths of the map entries of `b` that `a` has no more, with their pointers.
fn removed(
    b: &Value,
    a: Option<&Value>,
    path: Vec<String>,
    name: String,
    out: &mut Vec<(Vec<String>, String)>,
) {
    match (b, a) {
        (_, None) => out.push((path, name)),
        (Value::Object(b), Some(Value::Object(a))) => {
            for (k, v) in b {
                let path = path.iter().chain([k]).cloned().collect();
                removed(v, a.get(k), path, join(&name, k), out);
            }
        }
        _ => {}
    }
}

/// A document in its canonical form, with its projection.
struct Doc {
    v: Value,
    projected: Value,
}

struct Codec<'a> {
    wf: &'a WriteFn,
    kind: EntityKind,
}

impl Codec<'_> {
    /// `None` if `v` is no document of the kind.
    fn doc(&self, v: Value) -> Option<Doc> {
        let v = merge::normal(self.kind, v)?;
        let projected = (self.wf.project)(&v)?;
        Some(Doc { v, projected })
    }

    /// Adds to `out` what the projection drops at `path` of `doc` or below,
    /// as pointers under `name`. `b` and `theirs` are the values there
    /// before the patch and at the provider.
    fn walk(
        &self,
        doc: &Doc,
        path: &[String],
        name: &str,
        b: Option<&Value>,
        theirs: Option<&Value>,
        out: &mut Vec<String>,
    ) {
        let Some(a) = get(&doc.v, path) else { return };
        if theirs == Some(a) || kept_whole(&doc.projected, path, a) {
            return;
        }
        if !self.stores(doc, path, b) {
            out.push(name.to_owned());
            return;
        }
        let children: Vec<(String, &Value)> = match a {
            Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
            Value::Array(l) => (0..).map(|i: usize| i.to_string()).zip(l).collect(),
            _ => return,
        };
        for (k, v) in children {
            let mut at: Vec<String> = path.iter().chain([&k]).cloned().collect();
            // Alone in its container a value is judged without its siblings,
            // so the work grows with the document, not with its square.
            let alone = match v.is_object() || v.is_array() {
                true => self.alone(doc, &mut at),
                false => None,
            };
            let below =
                |d: Option<&Value>| d.and_then(|d| get(d, std::slice::from_ref(&k))).cloned();
            let (b, theirs) = (below(b), below(theirs));
            let doc = alone.as_ref().unwrap_or(doc);
            self.walk(doc, &at, &join(name, &k), b.as_ref(), theirs.as_ref(), out);
        }
    }

    /// The value at `path` makes a difference to the projection.
    fn stores(&self, doc: &Doc, path: &[String], b: Option<&Value>) -> bool {
        let a = get(&doc.v, path);
        let changed = b.is_some() && b != a;
        if let Some(b) = b.filter(|_| changed) {
            let mut v = doc.v.clone();
            if let Some(at) = get_mut(&mut v, path) {
                *at = b.clone();
            }
            if self.doc(v).is_some_and(|d| d.projected != doc.projected) {
                return true;
            }
        }
        match self.without(doc, path) {
            // A required member (`uid`) or a default is there whether the
            // provider stores it or not: only changing it can be lost.
            None => return !changed,
            Some(d) if d.v == doc.v => return !changed,
            Some(d) if d.projected != doc.projected => return true,
            Some(_) => {}
        }
        // Without a difference a sibling may imply it (`optional` implies
        // `attendee`): then it makes one alone.
        let mut at = path.to_vec();
        self.alone(doc, &mut at).is_some_and(|d| {
            self.without(&d, &at)
                .is_some_and(|w| w.projected != d.projected)
        })
    }

    fn without(&self, doc: &Doc, path: &[String]) -> Option<Doc> {
        let mut v = doc.v.clone();
        let (last, parent) = path.split_last()?;
        match get_mut(&mut v, parent)? {
            Value::Object(m) => drop(m.remove(last)),
            Value::Array(l) => drop(l.remove(last.parse().ok()?)),
            _ => return None,
        }
        self.doc(v)
    }

    /// `doc` with the container of `path` holding only the value there, and
    /// `path` moved to it; `None` for a member of the document itself, or if
    /// the value cannot be without its siblings.
    fn alone(&self, doc: &Doc, path: &mut [String]) -> Option<Doc> {
        let mut v = doc.v.clone();
        let (last, parent) = path.split_last_mut()?;
        if parent.is_empty() {
            return None;
        }
        let index = match get_mut(&mut v, parent)? {
            Value::Object(m) => {
                m.retain(|k, _| k == last);
                last.clone()
            }
            Value::Array(l) => {
                let one = l.swap_remove(last.parse().ok()?);
                *l = vec![one];
                "0".to_owned()
            }
            _ => return None,
        };
        let d = self.doc(v)?;
        *last = index;
        Some(d)
    }
}

/// The projection has `a` whole: at `path`, or for an entry of a map under
/// another key (providers choose their own ids).
fn kept_whole(projected: &Value, path: &[String], a: &Value) -> bool {
    let entry = || {
        let (_, parent) = path.split_last()?;
        let map = get(projected, parent).filter(|_| !parent.is_empty() && a.is_object())?;
        Some(map.as_object()?.values().any(|v| v == a))
    };
    get(projected, path) == Some(a) || entry() == Some(true)
}

fn join(pointer: &str, key: &str) -> String {
    format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn get<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get(k),
        Value::Array(l) => l.get(k.parse::<usize>().ok()?),
        _ => None,
    })
}

fn get_mut<'a>(v: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    path.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get_mut(k),
        Value::Array(l) => l.get_mut(k.parse::<usize>().ok()?),
        _ => None,
    })
}
