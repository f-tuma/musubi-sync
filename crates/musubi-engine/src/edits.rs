//! What a mutation changes (docs/plan/phase3.md 5.4). A patch may repeat
//! values the entity has already: a client that adds an e-mail sends the
//! whole list. Those are no edits, so they are never refused. Edits are JSON
//! pointers into the document after the change (without the leading `/`),
//! list items matched by what they are ([`patch::align`]); a pointer to an
//! absent value is a removal, one that ends in `/-` ([`LEFT`]) names a list
//! that lost an item.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use musubi_model::event::{AlertTrigger, PatchObject};
use musubi_model::patch::{self, Aligned};
use musubi_model::store::{Mutation, MutationOp};
use musubi_model::{EntityKind, StoreError};
use serde_json::Value;

use crate::merge;

/// What a mutation records of its edits ([`musubi_model::store::Mutation::edits`]):
/// `edits`, its own, with the values it repeats while a mutation of `pending`
/// (in the order they were accepted) is still bringing them to the provider.
/// Those are not its own to be refused for at accept, but if the other
/// mutation fails, the entity gets them from this one, which must then not
/// end synced without them. `None` if one of `pending` does not say whether
/// it brings them ([`Change::unsure`]): then this one cannot say it either.
/// `after` is asked for only if there is something to compare.
pub(crate) fn recorded(
    kind: EntityKind,
    after: impl FnOnce() -> Result<Value, StoreError>,
    patch: &PatchObject,
    edits: &[String],
    pending: impl FnOnce() -> Result<Vec<Arc<Change>>, StoreError>,
) -> Result<Option<Vec<String>>, StoreError> {
    let mut all: BTreeSet<String> = edits.iter().cloned().collect();
    let own = |all: BTreeSet<String>| Ok(Some(all.into_iter().collect()));
    if patch.keys().all(|k| all.contains(k)) {
        return own(all);
    }
    let pending = pending()?;
    if pending.is_empty() {
        return own(all);
    }
    let after = &after()?;
    // The last ones first: what they repeat needs no look at the earlier.
    for c in pending.iter().rev() {
        let known = |p: &String, all: &BTreeSet<String>| all.iter().any(|a| within(p, a));
        if c.edits
            .as_ref()
            .is_some_and(|e| e.iter().all(|p| known(p, &all)))
        {
            continue;
        }
        for p in c.held(kind, after) {
            for k in patch.keys().filter(|k| overlap(k, &p)) {
                if c.unsure() && !known(k, &all) && !known(&p, &all) {
                    return Ok(None);
                }
                // The narrower one: what both of them have.
                all.insert(if k.len() > p.len() {
                    k.clone()
                } else {
                    p.clone()
                });
            }
        }
    }
    own(all)
}

/// The last segment of the pointer to a list that lost an item.
pub(crate) const LEFT: &str = "-";

/// The members that say which item of a list an object is, the first one
/// that either of two objects has.
const IDENTITY: &[&str] = &[
    ADDRESS, "address", "number", "uri", "kind", "name", "full", "street",
];

/// The members that say of an entry of a map what it is under any key.
const ADDRESS: &str = "email";
const TRIGGER: &str = "trigger";

/// The entries are certainly two. Providers choose the key of an entry, the
/// case of an address and drop the seconds of an alert, but do not turn one
/// guest or alert into another.
fn apart(a: &Value, b: &Value) -> bool {
    let address = |e: &Value| Some(e.get(ADDRESS)?.as_str()?.to_lowercase());
    if let (Some(a), Some(b)) = (address(a), address(b)) {
        return a != b;
    }
    let offset = |e: &Value| match serde_json::from_value(e.get(TRIGGER)?.clone()) {
        Ok(AlertTrigger::Offset {
            offset,
            relative_to,
        }) => Some((offset, relative_to)),
        _ => None,
    };
    let (Some((a, from)), Some((b, to))) = (offset(a), offset(b)) else {
        return false;
    };
    from == to && a.as_secs().abs_diff(b.as_secs()) >= 60
}

/// The entries are certainly two ([`apart`]), or say by another member of
/// [`IDENTITY`] that they are.
fn another(a: &Value, b: &Value) -> bool {
    let known = |e: &Value| [ADDRESS, TRIGGER].iter().any(|k| e.get(k).is_some());
    let named = || {
        let both = |k: &&str| a.get(*k).is_some() && b.get(*k).is_some();
        IDENTITY.iter().any(both) && !alike(a, b)
    };
    apart(a, b) || (!known(a) && !known(b) && named())
}

/// A mutation as far as its change goes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Change {
    pub op: MutationOp,
    pub patch: PatchObject,
    /// [`musubi_model::store::Mutation::edits`].
    pub edits: Option<Vec<String>>,
}

impl Change {
    pub(crate) fn of(m: &Mutation) -> Result<Change, StoreError> {
        let corrupt = |e| StoreError::Corrupt(format!("mutation {}: {e}", m.pos.0));
        Ok(Change {
            op: m.op,
            patch: serde_json::from_str(m.patch.get()).map_err(corrupt)?,
            edits: m.edits.clone(),
        })
    }

    /// The edits this mutation still has in `doc`, a later state of its
    /// entity in canonical form, as pointers into `doc`: a value that was
    /// changed since is no longer its own.
    pub(crate) fn held(&self, kind: EntityKind, doc: &Value) -> Vec<String> {
        match &self.edits {
            Some(edits) => self.find(kind, doc, edits),
            None => self.carried(kind, doc),
        }
    }

    /// An update accepted before mutations recorded their edits, or one that
    /// repeats values of such a one: which values of its patch it changed and
    /// which it repeats nobody can say. A create changes all it has.
    pub(crate) fn unsure(&self) -> bool {
        self.edits.is_none() && self.op == MutationOp::Update
    }

    /// It may change the value at `p`.
    pub(crate) fn may_bring(&self, p: &str) -> bool {
        match &self.edits {
            Some(edits) => edits.iter().any(|e| overlap(e, p)),
            None => self.patch.keys().any(|k| overlap(k, p)),
        }
    }

    /// Every value of its patch that `doc` has, repeated ones too.
    pub(crate) fn carried(&self, kind: EntityKind, doc: &Value) -> Vec<String> {
        let keys: Vec<String> = self.patch.keys().cloned().collect();
        self.find(kind, doc, &keys)
    }

    fn find(&self, kind: EntityKind, doc: &Value, pointers: &[String]) -> Vec<String> {
        if self.op == MutationOp::Delete || pointers.is_empty() {
            return Vec::new();
        }
        // The pointers are of the document after the patch: applied again,
        // it gives the same values at them.
        // Not a document any more: judge everything it names.
        let Some(again) = self.again(kind, doc) else {
            return pointers.to_vec();
        };
        let mut out = Vec::new();
        for p in pointers {
            find(&merge::segments(p), Some(&again), Some(doc), "", &mut out);
        }
        out
    }

    /// `doc` with the patch applied once more; a value whose parent is gone
    /// has no place in it. `None` if that is no document of the kind.
    fn again(&self, kind: EntityKind, doc: &Value) -> Option<Value> {
        let mut v = doc.clone();
        for (k, value) in &self.patch {
            let _gone = merge::set(&mut v, k, value);
        }
        merge::normal(kind, v)
    }

    /// The values of its patch that `doc` has no more because they were
    /// changed since, as pointers into the other document: `doc` with them.
    pub(crate) fn replaced(&self, kind: EntityKind, doc: &Value) -> Option<(Value, Vec<String>)> {
        let kept = self.carried(kind, doc);
        let keys = self.patch.keys().filter(|k| !kept.contains(k)).cloned();
        Some((self.again(kind, doc)?, keys.collect()))
    }
}

/// Adds the pointers into `new` of what is at `path` of `old` and still the
/// same in `new`; `name` is the pointer of both.
fn find(
    path: &[String],
    old: Option<&Value>,
    new: Option<&Value>,
    name: &str,
    out: &mut Vec<String>,
) {
    let Some((k, rest)) = path.split_first() else {
        return same(old, new, name, out);
    };
    match (old, new) {
        (Some(Value::Object(o)), Some(Value::Object(n))) => {
            find(rest, o.get(k), n.get(k), &join(name, k), out);
        }
        (Some(Value::Array(_)), Some(Value::Array(_))) if k == LEFT => out.push(join(name, LEFT)),
        (Some(Value::Array(o)), Some(Value::Array(n))) => {
            let at = k.parse::<usize>().ok();
            let from = pairs(o, n).from;
            let to = from.iter().position(|f| f.is_some() && *f == at);
            if let (Some(i), Some(j)) = (at, to) {
                find(rest, o.get(i), n.get(j), &join(name, &j.to_string()), out);
            }
        }
        _ => {}
    }
}

fn same(old: Option<&Value>, new: Option<&Value>, name: &str, out: &mut Vec<String>) {
    match (old, new) {
        _ if old == new => out.push(name.to_owned()),
        (Some(Value::Object(o)), Some(Value::Object(n))) => {
            for (k, v) in o {
                if let Some(w) = n.get(k) {
                    same(Some(v), Some(w), &join(name, k), out);
                }
            }
        }
        (Some(Value::Array(o)), Some(Value::Array(n))) => {
            for (j, i) in pairs(o, n).from.into_iter().enumerate() {
                if let Some(i) = i {
                    same(o.get(i), n.get(j), &join(name, &j.to_string()), out);
                }
            }
        }
        _ => {}
    }
}

/// The edits that make `before` `after`, both in canonical form. None for
/// a list that only changed its order. The stamp is the engine's.
pub(crate) fn between(before: &Value, after: &Value) -> Vec<String> {
    let mut out = Vec::new();
    changed(before, after, "", &mut out);
    out.retain(|p| p != merge::STAMP);
    out
}

fn changed(b: &Value, a: &Value, name: &str, out: &mut Vec<String>) {
    match (b, a) {
        _ if b == a => {}
        (Value::Object(b), Value::Object(a)) => {
            let removed = b.keys().filter(|k| !a.contains_key(*k));
            out.extend(removed.map(|k| join(name, k)));
            for (k, v) in a {
                match b.get(k) {
                    Some(b) => changed(b, v, &join(name, k), out),
                    None => out.push(join(name, k)),
                }
            }
        }
        (Value::Array(b), Value::Array(a)) => {
            let p = pairs(b, a);
            for (j, from) in p.from.iter().enumerate() {
                let name = join(name, &j.to_string());
                match from {
                    Some(i) => changed(&b[*i], &a[j], &name, out),
                    None => out.push(name),
                }
            }
            if !p.gone.is_empty() {
                out.push(join(name, LEFT));
            }
        }
        _ => out.push(name.to_owned()),
    }
}

/// Which item of an old list each item of a new one is.
pub(crate) struct Pairs {
    /// By the index in the new list: the index in the old one, `None` for a
    /// new item.
    pub from: Vec<Option<usize>>,
    /// The old items the new list has no more.
    pub gone: Vec<usize>,
}

/// Matches the items of two lists wherever they stand: equal ones first,
/// then alike ones, then one corrected in place: between the same neighbours
/// and with every other member it had. One with less is another item.
pub(crate) fn pairs(old: &[Value], new: &[Value]) -> Pairs {
    let aligned = patch::align(old, new, |a, b| a == b, alike, patch::one_member_apart);
    let mut from = vec![None; new.len()];
    let mut free = vec![true; old.len()];
    let mut take = |from: &mut Vec<Option<usize>>, i: usize, j: usize| {
        if free[i] && from[j].is_none() {
            (free[i], from[j]) = (false, Some(i));
        }
    };
    for a in &aligned {
        if let Aligned::Kept(i, j) = *a {
            take(&mut from, i, j);
        }
    }
    // Moved items: `align` keeps the order.
    for test in [|a: &Value, b: &Value| a == b, alike] {
        for (j, n) in new.iter().enumerate() {
            for (i, o) in old.iter().enumerate() {
                if test(o, n) {
                    take(&mut from, i, j);
                }
            }
        }
    }
    for a in &aligned {
        if let Aligned::Changed(i, j) = *a
            && corrected(&old[i], &new[j])
        {
            take(&mut from, i, j);
        }
    }
    let gone = (0..old.len()).filter(|i| free[*i]).collect();
    Pairs { from, gone }
}

fn alike(a: &Value, b: &Value) -> bool {
    let id = |k: &&&str| a.get(**k).is_some() || b.get(**k).is_some();
    IDENTITY
        .iter()
        .find(id)
        .is_some_and(|k| a.get(k) == b.get(k))
}

/// `new` has every member `old` has. Values without members may replace
/// each other.
fn corrected(old: &Value, new: &Value) -> bool {
    let mut members = old.as_object().into_iter().flatten();
    members.all(|(k, _)| new.get(k).is_some())
}

/// The provider's container of the same entries as one of ours.
pub(crate) struct Beside<'a> {
    theirs: Option<&'a Value>,
    own: &'a Value,
    list: Option<Pairs>,
}

impl<'a> Beside<'a> {
    /// `node` holds the edits of `own`: an item of ours stands for another
    /// one of the provider's only if an edit made it so. Else the provider
    /// never took ours, and the other one is no part of it.
    pub(crate) fn of(theirs: Option<&'a Value>, own: &'a Value, node: &Tree) -> Self {
        let list = match (theirs, own) {
            (Some(Value::Array(t)), Value::Array(o)) => {
                let mut p = pairs(t, o);
                for (j, from) in p.from.iter_mut().enumerate() {
                    let other = |i: &mut usize| t[*i] != o[j] && !alike(&t[*i], &o[j]);
                    if !node.corrects(j, &o[j]) {
                        p.gone.extend(from.take_if(other));
                    }
                }
                p.gone.sort_unstable();
                Some(p)
            }
            _ => None,
        };
        Beside { theirs, own, list }
    }

    /// The provider's key of our entry `k`: the same one in a map, or that of
    /// an equal entry (providers choose their own ids); by identity in a list.
    pub(crate) fn key(&self, k: &str) -> Option<String> {
        if let Some(list) = &self.list {
            let at = list.from.get(k.parse::<usize>().ok()?)?;
            return at.map(|i| i.to_string());
        }
        let theirs = self.theirs?.as_object()?;
        if theirs.contains_key(k) {
            return Some(k.to_owned());
        }
        let own = self.own.get(k).filter(|v| v.is_object())?;
        let mut keys = theirs.iter().filter(|(_, v)| *v == own).map(|(k, _)| k);
        keys.next().cloned()
    }

    /// Those of [`Beside::gone`] that are the entry `was`, which `own` had.
    pub(crate) fn removed(&self, own: &Value, was: &Value) -> Vec<String> {
        let is = |k: &String| {
            let e = self.theirs.and_then(|t| entry(t, k));
            e.is_some_and(|e| e == was || alike(e, was))
        };
        self.gone(own).into_iter().filter(is).collect()
    }

    /// The provider certainly has no entry `e`, `k` of ours: not under that
    /// key, and every one `own` has not is another ([`apart`]).
    pub(crate) fn lacks(&self, own: &Value, k: &str, e: &Value) -> bool {
        let other = |k: &String| {
            let theirs = self.theirs.and_then(|t| entry(t, k));
            theirs.is_some_and(|t| apart(t, e))
        };
        self.key(k).is_none() && self.gone(own).iter().all(other)
    }

    /// The provider's entries `own` has not.
    pub(crate) fn gone(&self, own: &Value) -> Vec<String> {
        if let Some(list) = &self.list {
            return list.gone.iter().map(usize::to_string).collect();
        }
        let (Some(Value::Object(t)), Value::Object(o)) = (self.theirs, own) else {
            return Vec::new();
        };
        let gone = |(k, v): &(&String, &Value)| {
            v.is_object() && !o.contains_key(*k) && !o.values().any(|w| w == *v)
        };
        t.iter().filter(gone).map(|(k, _)| k.clone()).collect()
    }
}

/// `pointers` into `doc` without `fields`: of a value that has one of them
/// inside, the other parts.
pub(crate) fn except(pointers: &[String], doc: &Value, fields: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut left = pointers.to_vec();
    while let Some(p) = left.pop() {
        if fields.iter().any(|f| within(&p, f)) {
            continue;
        }
        if !fields.iter().any(|f| within(f, &p)) {
            out.push(p);
            continue;
        }
        let at = merge::segments(&p);
        match at.iter().try_fold(doc, |v, k| entry(v, k)) {
            Some(Value::Object(m)) => left.extend(m.keys().map(|k| join(&p, k))),
            Some(Value::Array(l)) => {
                left.extend((0..l.len()).map(|i| join(&p, &i.to_string())));
            }
            _ => {}
        }
    }
    out
}

/// `doc` with nothing in `members` (all of them if empty) that `state`, the
/// provider's, has not, but the `edits`: what an earlier write lost stays out
/// of this one. The order is that of `doc`.
pub(crate) fn edited(
    edits: &[String],
    doc: &Value,
    state: &Value,
    members: &BTreeSet<String>,
) -> Value {
    let (Value::Object(d), Value::Object(s)) = (doc, state) else {
        return doc.clone();
    };
    let tree = Tree::of(edits);
    let mut out = d.clone();
    let of = |k: &&String| members.is_empty() || members.contains(*k);
    let keys: BTreeSet<&String> = d.keys().chain(s.keys()).filter(of).collect();
    for k in keys {
        match over(tree.child(k), d.get(k), s.get(k)) {
            Some(v) => drop(out.insert(k.clone(), v)),
            None => drop(out.remove(k)),
        }
    }
    Value::Object(out)
}

/// `state` with the edits `node` of `doc`, both the same value of a document.
fn over(node: Option<&Tree>, doc: Option<&Value>, state: Option<&Value>) -> Option<Value> {
    // A changed order is in no edit: values both have are always gone
    // through.
    let none = Tree::Within(BTreeMap::new());
    let node = match node {
        Some(node) => node,
        None if doc.is_some() && state.is_some() => &none,
        None => return state.cloned(),
    };
    // Something less of a value the provider never took: still no value.
    if state.is_none() && !doc.is_some_and(|d| node.sets(d)) {
        return None;
    }
    let (Tree::Within(touched), Some(own), Some(state)) = (node, doc, state) else {
        return doc.cloned();
    };
    let beside = Beside::of(Some(state), own, node);
    let gone = beside.gone(own);
    let at = |k: &str| entry(state, &beside.key(k)?);
    match (own, state) {
        (Value::Object(o), Value::Object(s)) => {
            // An edit of an entry the provider may have under a key of its
            // own: which one it is nobody can say, but by what it is, if
            // that is not edited itself.
            let unknown = |(k, n): (&String, &Tree)| {
                let new = o.contains_key(k) && matches!(n, Tree::Whole);
                let same = [ADDRESS, TRIGGER].iter().all(|id| n.child(id).is_none());
                let of = o.get(k).filter(|_| same);
                let lacks = of.is_some_and(|e| beside.lacks(own, k, e));
                !new && beside.key(k).is_none() && !lacks
            };
            if !gone.is_empty() && touched.iter().any(unknown) {
                return doc.cloned();
            }
            // An edit inside an entry the provider has not under its key,
            // and an entry of ours whose key another one has there: that one
            // is what is edited, ours the provider never took.
            let inside = |(k, n): (&String, &Tree)| {
                let of = matches!(n, Tree::Within(_)) && o.contains_key(k);
                of && beside.key(k).is_none()
            };
            let taken = touched.iter().any(inside);
            let never = |k: &str, v: &Value| {
                let there = s.get(k).is_some_and(|t| another(t, v));
                taken && there && node.child(k).is_none()
            };
            let ours = o.iter().filter_map(|(k, v)| {
                if never(k, v) {
                    return None;
                }
                let v = over(node.child(k), Some(v), at(k))?;
                Some((k.clone(), v))
            });
            let left = |(k, v): &(&String, &Value)| {
                let absent = !o.contains_key(*k) && node.child(k).is_none();
                absent && (!v.is_object() || gone.contains(k))
            };
            let theirs = s.iter().filter(left).map(|(k, v)| (k.clone(), v.clone()));
            Some(Value::Object(ours.chain(theirs).collect()))
        }
        (Value::Array(l), Value::Array(_)) => {
            let ours = l.iter().enumerate().filter_map(|(i, v)| {
                let i = i.to_string();
                over(node.child(&i), Some(v), at(&i))
            });
            let left = gone.iter().filter(|_| node.child(LEFT).is_none());
            let theirs = left.filter_map(|k| entry(state, k).cloned());
            Some(Value::Array(ours.chain(theirs).collect()))
        }
        // No parts to tell apart: ours if any of it is an edit.
        _ if touched.is_empty() => Some(state.clone()),
        _ => doc.cloned(),
    }
}

fn entry<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(k),
        Value::Array(l) => l.get(k.parse::<usize>().ok()?),
        _ => None,
    }
}

/// Edits by the member they are in.
pub(crate) enum Tree {
    /// All of the value.
    Whole,
    /// Only parts of it.
    Within(BTreeMap<String, Tree>),
}

impl Tree {
    pub(crate) fn of(edits: &[String]) -> Tree {
        let mut root = Tree::Within(BTreeMap::new());
        for p in edits {
            root.add(&merge::segments(p));
        }
        root
    }

    /// The edits in the member `k`.
    fn child(&self, k: &str) -> Option<&Tree> {
        match self {
            Tree::Whole => Some(&Tree::Whole),
            Tree::Within(m) => m.get(k),
        }
    }

    /// An edit in this list made its item `j`, `item` now, out of another.
    fn corrects(&self, j: usize, item: &Value) -> bool {
        let Tree::Within(m) = self else { return true };
        let node = m.get(&j.to_string());
        let id = IDENTITY.iter().find(|k| item.get(**k).is_some());
        match (id, node) {
            (Some(id), Some(Tree::Within(m))) => m.contains_key(*id),
            (Some(_), _) => false,
            // Nothing says which item it is, or it is all there is of it.
            (None, node) => item.is_object() || node.is_some(),
        }
    }

    /// Some edit is a value `own` has, not only removals.
    fn sets(&self, own: &Value) -> bool {
        match self {
            Tree::Whole => true,
            Tree::Within(m) => m
                .iter()
                .any(|(k, n)| entry(own, k).is_some_and(|v| n.sets(v))),
        }
    }

    fn add(&mut self, path: &[String]) {
        let Some((k, rest)) = path.split_first() else {
            *self = Tree::Whole;
            return;
        };
        if let Tree::Within(m) = self {
            m.entry(k.clone())
                .or_insert_with(|| Tree::Within(BTreeMap::new()))
                .add(rest);
        }
    }
}

/// One of the pointers is the other or inside it. An item a list lost is in
/// the list, but none of the items it has.
pub(crate) fn overlap(a: &str, b: &str) -> bool {
    within(a, b) || within(b, a)
}

/// `a` is `b` or inside it.
fn within(a: &str, b: &str) -> bool {
    let rest = a.strip_prefix(b);
    rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// The pointer as a client reads it: a list that lost an item is the list.
pub(crate) fn shown(p: &str) -> &str {
    p.strip_suffix("/-").unwrap_or(p)
}

pub(crate) fn join(pointer: &str, key: &str) -> String {
    let key = key.replace('~', "~0").replace('/', "~1");
    match pointer {
        "" => key,
        p => format!("{p}/{key}"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn repeated_values_are_no_edits_wherever_they_stand() {
        let of = |b: Value, a: Value| between(&json!({ "emails": b }), &json!({ "emails": a }));
        let (a, b) = (json!({"address": "a", "pref": 1}), json!({"address": "b"}));
        let none: [&str; 0] = [];
        assert_eq!(of(json!([a, b]), json!([b, a])), none);
        let new = json!({"address": "n"});
        assert_eq!(of(json!([a, b]), json!([new, a, b])), ["emails/0"]);
        assert_eq!(of(json!([a, b]), json!([new, b, a])), ["emails/0"]);
        assert_eq!(of(json!([a, b]), json!([b])), ["emails/-"]);
        // Moved and changed: only the changed member.
        let work = json!({"address": "a", "pref": 1, "label": "work"});
        assert_eq!(of(json!([a, b]), json!([b, work])), ["emails/1/label"]);
        // The address corrected in place: the rest of the item stays.
        let typo = json!({"address": "a2", "pref": 1});
        assert_eq!(of(json!([a, b]), json!([typo, b])), ["emails/0/address"]);
        // Another item in its place: nobody took the preference from it.
        let of_new = of(json!([a, b]), json!([new, b]));
        assert_eq!(of_new, ["emails/0", "emails/-"]);
        assert_eq!(
            between(
                &json!({"x": {"k/1": 1, "gone": 2}, "updated": "t0"}),
                &json!({"x": {"k/1": 2, "new": 3}, "updated": "t1"}),
            ),
            ["x/gone", "x/k~11", "x/new"]
        );
    }

    #[test]
    fn a_mutation_holds_what_nobody_changed_since() {
        let doc = |emails: Value, title: &str| {
            let v = json!({"uid": "u", "emails": emails, "titles": [title]});
            merge::normal(EntityKind::Contact, v).expect("a contact")
        };
        let (a, b) = (json!({"address": "a"}), json!({"address": "b", "pref": 1}));
        let m = Change {
            op: MutationOp::Update,
            patch: json!({"emails": [a, b]}).as_object().unwrap().clone(),
            edits: Some(vec!["emails/1".into()]),
        };
        let held = |emails: Value| m.held(EntityKind::Contact, &doc(emails, "t"));
        assert_eq!(held(json!([a, b])), ["emails/1"]);
        assert_eq!(held(json!([{"address": "c"}, b, a])), ["emails/1"]);
        // A later label on it: the address and the preference are still its.
        let later = json!({"address": "b", "pref": 1, "label": "x"});
        let own = held(json!([a, later]));
        assert!(own.contains(&"emails/1/pref".to_owned()), "{own:?}");
        assert!(!own.iter().any(|p| p == "emails/1" || p.ends_with("label")));
        assert!(held(json!([a])).is_empty());
    }

    #[test]
    fn an_entry_is_lacked_only_if_every_one_beside_it_is_another() {
        let lacks = |theirs: Value, e: Value| {
            let own = json!({});
            Beside::of(Some(&theirs), &own, &Tree::Whole).lacks(&own, "k", &e)
        };
        let guest = |who: &str| json!({ "email": who, "roles": { "attendee": true } });
        assert!(lacks(json!({ "o": guest("o@x") }), guest("a@x")));
        assert!(!lacks(json!({ "o": guest("A@x") }), guest("a@x")));
        assert!(
            !lacks(json!({ "k": guest("o@x") }), guest("a@x")),
            "its key"
        );
        // Without an address it may be anyone.
        assert!(!lacks(json!({ "o": { "name": "A" } }), guest("a@x")));
        let alert = |by: &str, to: &str| {
            let trigger = json!({ "@type": "OffsetTrigger", "offset": by, "relativeTo": to });
            json!({ "trigger": trigger })
        };
        let ten = || alert("-PT10M", "start");
        assert!(lacks(json!({ "1": alert("-PT30M", "start") }), ten()));
        // The provider may round it, or count from the other end.
        assert!(!lacks(json!({ "1": alert("-PT10M30S", "start") }), ten()));
        assert!(!lacks(json!({ "1": alert("-PT30M", "end") }), ten()));
    }

    #[test]
    fn a_write_of_only_the_edits_leaves_the_rest_as_the_provider_has_it() {
        let of = |edits: &[&str], doc: Value, state: Value| {
            let edits: Vec<String> = edits.iter().map(|e| (*e).to_owned()).collect();
            let of = |v: Value| json!({ "x": v, "other": "kept" });
            let out = edited(&edits, &of(doc), &of(state), &BTreeSet::from(["x".into()]));
            assert_eq!(out["other"], "kept");
            out["x"].clone()
        };
        let (a, b) = (json!({"address": "a"}), json!({"address": "b"}));
        let (old, new) = (json!({"address": "old"}), json!({"address": "new"}));
        let lossy = json!({"address": "a", "label": "lost"});
        // A list: the new item in its place, neither an item nor a member
        // the provider never took; what only it has stays unless removed.
        let doc = json!([new, lossy, old]);
        assert_eq!(of(&["x/0"], doc.clone(), json!([a])), json!([new, a]));
        assert_eq!(of(&["x/0"], doc.clone(), json!([a, b])), json!([new, a, b]));
        assert_eq!(of(&["x/0", "x/-"], doc, json!([a, b])), json!([new, a]));
        // One item each is left over: `old` is still not what `b` became.
        let doc = json!([lossy, old]);
        assert_eq!(of(&["x/-"], doc.clone(), json!([a, b])), json!([a]));
        assert_eq!(of(&["x/1/address"], doc, json!([a, b])), json!([a, old]));
        // Less of an item the provider never took: it still has none.
        let doc = json!([new, a]);
        assert_eq!(of(&["x/0/pref"], doc.clone(), json!([a])), json!([a]));
        assert_eq!(of(&["x/0/address"], doc.clone(), json!([a])), doc);
        // Only the order.
        assert_eq!(of(&[], json!([b, lossy]), json!([a, b])), json!([b, a]));
        // A map: a member set, one removed, one of the provider's own.
        let doc = json!({"k": {"name": "n", "lost": 1}});
        let state = json!({"k": {"name": "m", "gone": 2, "own": 3}});
        assert_eq!(
            of(&["x/k/name", "x/k/gone"], doc, state),
            json!({"k": {"name": "n", "own": 3}})
        );
        // Under which key the provider has the entry nobody can say.
        let doc = json!({"mine": {"name": "n", "lost": 1}});
        let state = json!({"its": {"name": "m"}});
        assert_eq!(of(&["x/mine/name"], doc.clone(), state), doc);
    }
}
