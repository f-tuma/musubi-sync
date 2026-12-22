//! What a provider can store of a mutation (docs/plan/phase3.md 5.4). The
//! codec alone knows: [`WriteFn::project`] is the part of a document the
//! provider keeps, [`WriteFn::encode`] refuses what it cannot write. Accept
//! asks before anything is logged, delivery builds the write the same way,
//! so an edit ([`crate::edits`]) either reaches the provider or its
//! mutation is refused.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use musubi_model::patch::{self, Map};
use musubi_model::store::{CanonicalJson, CollectionState, Include, ItemView, MutationOp, Pos};
use musubi_model::write::Unsupported;
use musubi_model::{
    CollectionId, EntityKind, ItemId, MutationError, Raw, Storage, StoreError, TenantStore,
};
use serde_json::Value;

use crate::edits::{Beside, Change, LEFT, Tree, edited, join, overlap, shown};
use crate::{Codecs, EngineError, Inner, WriteFn, ingest, merge};

/// The provider's side of a write: the state and the raw content it has of
/// the item.
pub(crate) struct Theirs {
    state: Value,
    raw: Raw,
}

impl Theirs {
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
            (Some(state), Some(raw)) => Ok(Some(Theirs {
                state: value(&state)?,
                raw,
            })),
            _ => Err(Unsupported::new("the item does not decode")),
        }
    }
}

fn value(doc: &CanonicalJson) -> Result<Value, Unsupported> {
    serde_json::from_str(doc.get()).map_err(|e| Unsupported::new(e.to_string()))
}

/// The content that brings the provider from `theirs` (its state and raw
/// content, `None` if it never had the item) to `doc`, with the projection
/// it then has; `None` if it has it already.
fn body(
    wf: &WriteFn,
    doc: &Value,
    theirs: Option<(&Value, &Raw)>,
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Unsupported> {
    // `updated` is the engine's to set: the provider's (or the one our
    // create carried) is no change of ours.
    let projected = |doc: &Value, what: &str| {
        let m = project(wf, doc).ok_or_else(|| Unsupported::new(what))?;
        Ok(unstamped(m))
    };
    let mut ours = projected(doc, "the entity does not project")?;
    let base = match theirs {
        Some((state, _)) => projected(state, "the item does not project")?,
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
    let raw = (wf.encode)(theirs.map(|(_, raw)| raw), &p)?;
    Ok(Some((raw, ours)))
}

/// The codec's projection of `doc`, as a JSON object.
pub(crate) fn projection(wf: &WriteFn, doc: &CanonicalJson) -> Option<Map> {
    project(wf, &serde_json::from_str(doc.get()).ok()?)
}

fn project(wf: &WriteFn, doc: &Value) -> Option<Map> {
    match (wf.project)(doc)? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A projection without the time of the last change, which every write moves.
pub(crate) fn unstamped(mut m: Map) -> Map {
    m.remove(merge::STAMP);
    m
}

/// A mutation to check against what its targets can store.
pub(crate) struct Checked<'a> {
    pub kind: EntityKind,
    /// The entity before it (`None` for a create) and after it.
    pub before: Option<&'a Value>,
    pub after: &'a Value,
    /// What it changes, as pointers into `after`.
    pub edits: &'a [String],
    /// The collections the entity is in, each with its item (`None` until
    /// the provider has one).
    pub targets: &'a [(CollectionId, Option<ItemId>)],
}

/// Refuses a mutation some target of which cannot store an edit of it,
/// naming the edits. What the entity holds besides is not judged. A
/// collection whose provider writes no `kind` refuses nothing: its
/// deliveries wait.
pub(crate) fn check<S: Storage>(
    inner: &Inner<S>,
    store: &S::Tenant,
    m: &Checked<'_>,
) -> Result<(), EngineError> {
    // No edit says that a list changed its order: a refusal names the list.
    let mut names = m.edits.to_vec();
    if let (Some(before), Value::Object(after)) = (m.before, m.after) {
        let moved = after
            .iter()
            .filter(|(k, v)| *k != merge::STAMP && before.get(*k) != Some(*v))
            .map(|(k, _)| join("", k))
            .filter(|k| !m.edits.iter().any(|e| overlap(e, k)));
        names.extend(moved);
    }
    if names.is_empty() {
        return Ok(());
    }
    let cols = store.collections()?;
    let mut fields = BTreeSet::new();
    for (col, item) in m.targets {
        let Some(col) = cols.iter().find(|c| c.id == *col) else {
            continue;
        };
        let Some((wf, codecs)) = writer(inner, col, m.kind)? else {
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
        let theirs = view.as_ref().map_or(Ok(None), |i| Theirs::of(i, &codecs));
        let refused = theirs
            .and_then(|theirs| refused(&wf, m, &names, theirs.as_ref()))
            .unwrap_or_else(|u| named(&names, &u.fields, |_| true));
        fields.extend(refused);
    }
    if fields.is_empty() {
        return Ok(());
    }
    let fields = fields.into_iter().collect();
    Err(MutationError::UnsupportedField { fields }.into())
}

/// The edits of `m` a write over `theirs` would leave out or the codec
/// refuses, of `names`: the edits and the lists that only changed their order.
fn refused(
    wf: &WriteFn,
    m: &Checked<'_>,
    names: &[String],
    theirs: Option<&Theirs>,
) -> Result<Vec<String>, Unsupported> {
    let lost = lost(wf, m.kind, m.after, theirs.map(|t| &t.state), m.edits)?;
    if !lost.is_empty() {
        return Ok(lost);
    }
    let now = Timestamp::now();
    let Some(t) = theirs else {
        body(wf, m.after, None, now)?;
        return Ok(lost);
    };
    let (doc, state) = apart(m.after, &t.state);
    let theirs = (&state, &t.raw);
    Ok(match body_over(wf, &doc, theirs, m.edits, now) {
        Ok(_) => lost,
        Err(u) => named(names, &u.fields, |e| fails(wf, &doc, theirs, e, now)),
    })
}

/// The codec refuses to write `edits` of `doc` and nothing else.
fn fails(
    wf: &WriteFn,
    doc: &Value,
    theirs: (&Value, &Raw),
    edits: &[String],
    now: Timestamp,
) -> bool {
    let doc = edited(edits, doc, theirs.0, &BTreeSet::new());
    body(wf, &doc, Some(theirs), now).is_err()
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

/// The edits an `encode` that refused `fields` cannot write. The codec sees
/// all that differs from the provider in its own form, so it may name more
/// than the edits, or something else: then the edits of the same members,
/// those of a member it refuses alone (`fails`), or all.
fn named(edits: &[String], fields: &[String], fails: impl Fn(&[String]) -> bool) -> Vec<String> {
    let member = |p: &str| merge::segments(p).remove(0);
    let by = |hit: &dyn Fn(&str, &str) -> bool| -> Vec<String> {
        let hit = |e: &&String| fields.iter().any(|f| hit(e, f));
        edits.iter().filter(hit).cloned().collect()
    };
    let mut found = by(&overlap);
    if found.is_empty() {
        found = by(&|e, f| member(e) == member(f));
    }
    if found.is_empty() {
        let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for e in edits {
            members.entry(member(e)).or_default().push(e.clone());
        }
        let alone = members.into_values().filter(|e| fails(e));
        found = alone.flatten().collect();
    }
    if found.is_empty() {
        found = edits.to_vec();
    }
    found.iter().map(|e| shown(e).to_owned()).collect()
}

/// `doc` and `state` without the exceptions of the series that are the same
/// in both: a write leaves those alone, so they say nothing about it. One
/// stays, so a map that is there stays there.
fn apart(doc: &Value, state: &Value) -> (Value, Value) {
    let of = |v: &Value| v.get(OVERRIDES).and_then(Value::as_object).cloned();
    let (Some(ours), Some(theirs)) = (of(doc), of(state)) else {
        return (doc.clone(), state.clone());
    };
    let equal = |k: &&String| ours.get(*k) == theirs.get(*k);
    let drop: BTreeSet<&String> = ours.keys().filter(equal).skip(1).collect();
    (
        keeping(doc, |k| !drop.contains(k)),
        keeping(state, |k| !drop.contains(k)),
    )
}

/// `v` with only the exceptions `keep` says.
fn keeping(v: &Value, keep: impl Fn(&String) -> bool) -> Value {
    let Value::Object(m) = v else {
        return v.clone();
    };
    let kept = m.iter().filter_map(|(k, v)| match v {
        Value::Object(o) if k == OVERRIDES => {
            let o: Map = o
                .iter()
                .filter(|(k, _)| keep(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (!o.is_empty()).then(|| (k.clone(), Value::Object(o)))
        }
        v => Some((k.clone(), v.clone())),
    });
    Value::Object(kept.collect())
}

/// The member that makes a document long: the exceptions of a series.
const OVERRIDES: &str = "recurrenceOverrides";

/// A mutation being delivered.
pub(crate) struct Sending {
    pub pos: Pos,
    pub change: Change,
}

/// [`body`] for `doc` over `theirs`. What the entity holds and the provider
/// never took is no edit: if the codec refuses a member, only the `edits` of
/// it are written, so that an old loss refuses no later mutation.
fn body_over(
    wf: &WriteFn,
    doc: &Value,
    (state, raw): (&Value, &Raw),
    edits: &[String],
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Unsupported> {
    let mut members = BTreeSet::new();
    let mut doc = doc.clone();
    loop {
        let refused = match body(wf, &doc, Some((state, raw)), now) {
            Ok(body) => return Ok(body),
            Err(u) => u,
        };
        // Each turn takes a member more, or it is the edits that are refused.
        let named = refused.fields.iter().map(|f| merge::segments(f).remove(0));
        let known = members.len();
        members.extend(named);
        let less = edited(edits, &doc, state, &members);
        if less == doc || (members.len() == known && known > 0) {
            return Err(refused);
        }
        doc = less;
    }
}

/// Mutations that cannot be delivered.
pub(crate) struct Refused {
    pub rows: Vec<Pos>,
    pub why: String,
}

/// The write that delivers `sending`: [`body`] for `doc`. Refused if it
/// would leave out an edit of one of them: accept refuses those, but the
/// entity or the codec may have changed since. Then only the mutations that
/// carry such a value are refused, each of them whole.
pub(crate) fn write(
    wf: &WriteFn,
    kind: EntityKind,
    doc: &CanonicalJson,
    theirs: Option<&Theirs>,
    sending: &[Sending],
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Refused> {
    let every = |u: Unsupported| Refused {
        rows: sending.iter().map(|s| s.pos).collect(),
        why: u.to_string(),
    };
    let doc = value(doc).map_err(every)?;
    let doc = merge::normal(kind, doc)
        .ok_or_else(|| every(Unsupported::new("the entity is no document of its kind")))?;
    let held = |s: &Sending| s.change.held(kind, &doc);
    let edits: BTreeSet<String> = sending.iter().flat_map(held).collect();
    let edits: Vec<String> = edits.into_iter().collect();
    let lost = lost(wf, kind, &doc, theirs.map(|t| &t.state), &edits).map_err(every)?;
    if !lost.is_empty() {
        return Err(Refused {
            rows: carrying(kind, &doc, sending, &lost),
            why: format!("not stored by the provider: {}", lost.join(", ")),
        });
    }
    let body = match theirs {
        Some(t) => body_over(wf, &doc, (&t.state, &t.raw), &edits, now),
        None => body(wf, &doc, None, now),
    };
    body.map_err(|u| {
        let fields = named(&edits, &u.fields, |e| {
            theirs.is_none_or(|t| fails(wf, &doc, (&t.state, &t.raw), e, now))
        });
        Refused {
            rows: carrying(kind, &doc, sending, &fields),
            why: match fields.is_empty() {
                true => u.to_string(),
                false => format!("{u}: {}", fields.join(", ")),
            },
        }
    })
}

/// The mutations of `sending` that carry one of `fields` of `doc`, all if
/// none does. One that only repeats the value counts: it would bring it back
/// without the one that set it. Without its create there is nothing for the
/// others to change.
fn carrying(kind: EntityKind, doc: &Value, sending: &[Sending], fields: &[String]) -> Vec<Pos> {
    let carries = |s: &&Sending| {
        let own = [s.change.held(kind, doc), s.change.carried(kind, doc)];
        let mut own = own.iter().flatten();
        own.any(|p| fields.iter().any(|f| overlap(p, f)))
    };
    let rows: Vec<&Sending> = sending.iter().filter(carries).collect();
    let create = |s: &&Sending| matches!(s.change.op, MutationOp::Create { .. });
    match rows.is_empty() || rows.iter().any(create) {
        true => sending.iter().map(|s| s.pos).collect(),
        false => rows.iter().map(|s| s.pos).collect(),
    }
}

/// The `edits` that a write of `doc` would leave out without a word: what
/// they set the projection does not have, or what they remove the provider
/// has and lets nobody write. A value the projection only rewrites (another
/// map key, order or spelling) is not lost, nor one the provider has already
/// (`theirs`), nor a default.
fn lost(
    wf: &WriteFn,
    kind: EntityKind,
    doc: &Value,
    theirs: Option<&Value>,
    edits: &[String],
) -> Result<Vec<String>, Unsupported> {
    let codec = Codec { wf, kind };
    let judged = |v: Value| {
        codec
            .doc(v)
            .ok_or_else(|| Unsupported::new("the entity does not project"))
    };
    let Tree::Within(tree) = Tree::of(edits) else {
        return Ok(Vec::new());
    };
    if tree.is_empty() {
        return Ok(Vec::new());
    }
    // An exception no edit touches says nothing about those that are edited.
    let touched = |v: &Value| match tree.get(OVERRIDES) {
        Some(Tree::Whole) => v.clone(),
        Some(Tree::Within(t)) => keeping(v, |k| t.contains_key(k)),
        None => keeping(v, |_| false),
    };
    let doc = judged(touched(doc))?;
    let theirs = theirs.map(touched);
    let judge = Judge {
        codec,
        theirs: theirs.as_ref(),
        judged: OnceCell::new(),
    };
    let mut out = Vec::new();
    for (k, node) in &tree {
        let path = vec![k.clone()];
        let name = join("", k);
        judge.visit(node, &doc, &path, &name, Some(path.clone()), &mut out);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Finds the lost edits of one document.
struct Judge<'a> {
    codec: Codec<'a>,
    theirs: Option<&'a Value>,
    /// `theirs` with its projection, once a removal asks for it.
    judged: OnceCell<Option<Doc>>,
}

impl Judge<'_> {
    /// Adds the lost edits of `node`, which are at `path` of `doc`, at `at`
    /// of the provider's state and called `name`.
    fn visit(
        &self,
        node: &Tree,
        doc: &Doc,
        path: &[String],
        name: &str,
        at: Option<Vec<String>>,
        out: &mut Vec<String>,
    ) {
        let own = get(&doc.v, path);
        let theirs = |at: &Option<Vec<String>>| get(self.theirs?, at.as_ref()?);
        let within = match (node, own) {
            // The one place that asks the codec about a value.
            (Tree::Whole, Some(_)) => return self.codec.walk(doc, path, name, theirs(&at), out),
            (Tree::Whole, None) => {
                if at.is_some_and(|at| !self.removable(&at)) {
                    out.push(name.to_owned());
                }
                return;
            }
            (Tree::Within(m), _) => m,
        };
        let Some(own) = own else { return };
        let beside = Beside::of(theirs(&at), own, node);
        let under = |k: &str| -> Vec<String> {
            at.iter().flatten().cloned().chain([k.to_owned()]).collect()
        };
        for (k, node) in within {
            if get(own, std::slice::from_ref(k)).is_some() {
                let at = beside.key(k).map(|k| under(&k));
                let mut inside: Vec<String> = path.iter().chain([k]).cloned().collect();
                let alone = match entries(own) {
                    true => self.codec.alone(doc, &mut inside),
                    false => None,
                };
                let doc = alone.as_ref().unwrap_or(doc);
                self.visit(node, doc, &inside, &join(name, k), at, out);
                continue;
            }
            // Gone: from under the same key, or an entry the provider has
            // under a key of its own.
            let list = own.is_array() && k == LEFT;
            let gone = match beside.key(k) {
                Some(k) if !list => vec![k],
                _ => beside.gone(own),
            };
            let kept = |k: &String| !self.removable(&under(k));
            if gone.iter().any(kept) {
                out.push(if list { name.to_owned() } else { join(name, k) });
            }
        }
    }

    /// The provider does not have the value at `at`, or a write removes it:
    /// of a map or list of entries each one, as it may keep a single entry.
    fn removable(&self, at: &[String]) -> bool {
        let Some(v) = self.theirs.and_then(|t| get(t, at)) else {
            return true;
        };
        let keys: Vec<String> = match v {
            Value::Object(m) if entries(v) => m.keys().cloned().collect(),
            Value::Array(l) if entries(v) => (0..l.len()).map(|i| i.to_string()).collect(),
            _ => Vec::new(),
        };
        if !keys.is_empty() {
            let entry = |k: &String| at.iter().chain([k]).cloned().collect::<Vec<_>>();
            return keys.iter().all(|k| self.removable(&entry(k)));
        }
        let judged = || self.theirs.and_then(|t| self.codec.doc(t.clone()));
        self.judged
            .get_or_init(judged)
            .as_ref()
            .is_some_and(|d| match get(&d.v, at) {
                Some(v) => self.codec.stores(d, at, None) && !self.stays(d, at, v),
                None => true,
            })
    }

    /// The provider has the entry `v` at `at` of `d` for a part nobody can
    /// write, whatever else of it a write removes: the organizer of an event
    /// that is a guest too.
    fn stays(&self, d: &Doc, at: &[String], v: &Value) -> bool {
        let parts = v.as_object().into_iter().flatten().flat_map(|(k, v)| {
            let of = v.as_object().into_iter().flatten();
            of.map(move |(part, _)| [k.clone(), part.clone()])
        });
        parts
            .map(|part| [at, part.as_slice()].concat())
            .filter(|part| !self.codec.stores(d, part, None))
            .filter_map(|mut part| self.codec.alone(d, &mut part))
            .any(|d| !self.codec.stores(&d, at, None))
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
    /// as pointers under `name`. `theirs` is the value there at the provider.
    fn walk(
        &self,
        doc: &Doc,
        path: &[String],
        name: &str,
        theirs: Option<&Value>,
        out: &mut Vec<String>,
    ) {
        let Some(a) = get(&doc.v, path) else { return };
        // Over another value of the provider it is not enough that the
        // projection has this one: it may say the same whatever is written.
        if theirs == Some(a) || (theirs.is_none() && kept_whole(&doc.projected, path, a)) {
            return;
        }
        if !self.stores(doc, path, theirs) {
            out.push(name.to_owned());
            return;
        }
        let children: Vec<String> = match a {
            Value::Object(m) => m.keys().cloned().collect(),
            Value::Array(l) => (0..l.len()).map(|i| i.to_string()).collect(),
            _ => return,
        };
        let beside = Beside::of(theirs, a, &Tree::Whole);
        let apart = entries(a);
        for k in children {
            let mut at: Vec<String> = path.iter().chain([&k]).cloned().collect();
            // Alone in its container an entry is judged without the others,
            // so the work grows with the document, not with its square.
            let alone = match apart {
                true => self.alone(doc, &mut at),
                false => None,
            };
            let theirs = theirs.and_then(|t| get(t, &[beside.key(&k)?]));
            let doc = alone.as_ref().unwrap_or(doc);
            self.walk(doc, &at, &join(name, &k), theirs, out);
        }
    }

    /// The value at `path` makes a difference to the projection; `b` is
    /// another one that could stand there.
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
        let (last, parent) = path.split_last()?;
        if parent.is_empty() {
            return None;
        }
        let v = only(&doc.v, parent, last)?;
        let index = match get(&v, parent)? {
            Value::Array(_) => "0".to_owned(),
            _ => last.clone(),
        };
        let d = self.doc(v)?;
        *path.last_mut()? = index;
        Some(d)
    }
}

/// `v` holds entries that say nothing about each other, as participants do.
/// The members of one record do: a reply is nobody's without the address.
fn entries(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.values().all(Value::is_object),
        Value::Array(l) => l.iter().all(Value::is_object),
        _ => false,
    }
}

/// `v` with the container at `parent` holding only `last`. The siblings are
/// not even copied: they can be many.
fn only(v: &Value, parent: &[String], last: &str) -> Option<Value> {
    let Some((k, rest)) = parent.split_first() else {
        let one = get(v, &[last.to_owned()])?.clone();
        return Some(match v {
            Value::Array(_) => Value::Array(vec![one]),
            _ => Value::Object(Map::from_iter([(last.to_owned(), one)])),
        });
    };
    let inside = only(get(v, std::slice::from_ref(k))?, rest, last)?;
    Some(match v {
        Value::Object(m) => {
            let with = |(at, v): (&String, &Value)| {
                let v = if at == k { inside.clone() } else { v.clone() };
                (at.clone(), v)
            };
            Value::Object(m.iter().map(with).collect())
        }
        Value::Array(l) => {
            let i: usize = k.parse().ok()?;
            let with = |(at, v): (usize, &Value)| if at == i { inside.clone() } else { v.clone() };
            Value::Array(l.iter().enumerate().map(with).collect())
        }
        _ => return None,
    })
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
