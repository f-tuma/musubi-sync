//! Which edits a write would leave out without a word: the codec's
//! projection, asked value by value.

use std::cell::OnceCell;

use musubi_model::EntityKind;
use musubi_model::patch::Map;
use musubi_model::write::Unsupported;
use serde_json::Value;

use super::keeping;
use crate::edits::{Beside, LEFT, Tree, join, pairs};
use crate::series::OVERRIDES;
use crate::{WriteFn, merge};

/// The `edits` that a write of `doc` would leave out without a word: what
/// they set the projection does not have, or what they remove the provider
/// has and lets nobody write. A value the projection only rewrites (another
/// map key, order or spelling) is not lost, nor one the provider has already
/// (`theirs`), nor a default. An entry removed from a map or list is what
/// `before` had of it: another one that only the provider has is no reason,
/// and without `before` nobody can say which one it was.
pub(super) fn lost(
    wf: &WriteFn,
    kind: EntityKind,
    before: Option<&Value>,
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
    let dated = ["start", "due"].iter().any(|k| doc.v.get(k).is_some());
    let day = doc.v.get("showWithoutTime") == Some(&Value::Bool(true));
    for (k, node) in &tree {
        // Not set, it says of the start or due that it has a time: without
        // either it says nothing.
        if k == "showWithoutTime" && !dated && !day {
            continue;
        }
        let path = vec![k.clone()];
        let name = join("", k);
        let was = before.and_then(|b| b.get(k));
        judge.visit(node, &doc, &path, &name, was, Some(path.clone()), &mut out);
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
    /// of the provider's state and called `name`. `was` is the value before
    /// them.
    #[allow(clippy::too_many_arguments, reason = "one value in three documents")]
    fn visit(
        &self,
        node: &Tree,
        doc: &Doc,
        path: &[String],
        name: &str,
        was: Option<&Value>,
        at: Option<Vec<String>>,
        out: &mut Vec<String>,
    ) {
        let own = get(&doc.v, path);
        let theirs = |at: &Option<Vec<String>>| get(self.theirs?, at.as_ref()?);
        let within = match (node, own) {
            // The one place that asks the projection about a value. What it
            // keeps and the provider still loses a part of, `encode` refuses
            // by its pointer when `super::body` hands it the edits as they are.
            (Tree::Whole, Some(own)) => {
                if !self.implied(doc, path, own) {
                    self.codec.walk(doc, path, name, theirs(&at), out);
                }
                return;
            }
            (Tree::Whole, None) => {
                if at.is_some_and(|at| self.kept(&at, was)) {
                    out.push(name.to_owned());
                }
                return;
            }
            (Tree::Within(m), _) => m,
        };
        let Some(own) = own else { return };
        let there = theirs(&at);
        let beside = Beside::of(there, own, node);
        // The items of a list by their place in it now, and those it lost.
        let items = match (was, own) {
            (Some(Value::Array(w)), Value::Array(o)) => Some((w, pairs(w, o))),
            _ => None,
        };
        let earlier = |k: &String| match &items {
            Some((w, pairs)) => w.get((*pairs.from.get(k.parse::<usize>().ok()?)?)?),
            None => was?.get(k),
        };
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
                let name = join(name, k);
                let new = at.is_none().then(|| get(own, std::slice::from_ref(k)));
                let known = out.len();
                self.visit(node, doc, &inside, &name, earlier(k), at, out);
                // A new item in the place of one the provider had repeats
                // what that one says: which is the first is the provider's
                // to say.
                if let (Some(Some(new)), Some(Value::Array(t))) = (new, there) {
                    let gone = beside.gone(own);
                    let gone = gone.iter().filter_map(|i| t.get(i.parse::<usize>().ok()?));
                    let gone: Vec<&Value> = gone.collect();
                    let repeats = |(m, v): (&String, &Value)| {
                        let same = gone.iter().any(|g| g.get(m) == Some(v));
                        same.then(|| join(&name, m))
                    };
                    let new = new.as_object().into_iter().flatten();
                    let repeated: Vec<String> = new.filter_map(repeats).collect();
                    let lost = out.split_off(known).into_iter();
                    out.extend(lost.filter(|p| !repeated.contains(p)));
                }
                continue;
            }
            if k == LEFT
                && let Some((w, pairs)) = &items
            {
                let lost = pairs.gone.iter().map(|i| &w[*i]);
                let kept = |e: &Value| {
                    let of = beside.removed(own, e);
                    of.iter().any(|k| self.kept(&under(k), Some(e)))
                };
                if lost.into_iter().any(kept) {
                    out.push(name.to_owned());
                }
                continue;
            }
            // From under the same key, or the provider's key of the entry.
            let was = earlier(k);
            let gone = match (beside.key(k), was) {
                (Some(k), _) => vec![k],
                (None, Some(was)) => beside.removed(own, was),
                (None, None) => Vec::new(),
            };
            if gone.iter().any(|k| self.kept(&under(k), was)) {
                out.push(join(name, k));
            }
        }
    }

    /// The member `own` at `path` of `doc` is stored, though another member
    /// leaves it no other value (alerts of its own turn the default ones
    /// off, a day has no zone). The projection says so if it tells `own` from
    /// what the provider has. It does not of a member that nobody can write:
    /// that one reads the same whatever is there.
    fn implied(&self, doc: &Doc, path: &[String], own: &Value) -> bool {
        let ([member], Some(theirs)) = (path, self.theirs) else {
            return false;
        };
        let Some(was) = get(theirs, path) else {
            return false;
        };
        let told = || {
            let d = self.codec.doc(theirs.clone());
            d.is_some_and(|d| get(&d.projected, path) == Some(was))
        };
        get(&doc.projected, path) == Some(own) && (told() || self.codec.refuses(theirs, member))
    }

    /// The provider has the value at `at` and no write removes it: of a map
    /// or list of entries one that `was`, the value removed, has too.
    fn kept(&self, at: &[String], was: Option<&Value>) -> bool {
        let Some(v) = self.theirs.and_then(|t| get(t, at)) else {
            return false;
        };
        let some = |v: &Value| match v {
            Value::Object(m) => !m.is_empty(),
            Value::Array(l) => !l.is_empty(),
            _ => false,
        };
        if entries(v) && some(v) {
            let entry = |k: &String| at.iter().chain([k]).cloned().collect::<Vec<_>>();
            let of = was.map(|was| children(v, was)).unwrap_or_default();
            return of.iter().any(|(k, was)| self.kept(&entry(k), Some(was)));
        }
        let judged = || self.theirs.and_then(|t| self.codec.doc(t.clone()));
        let judged = self.judged.get_or_init(judged).as_ref();
        judged.is_none_or(|d| match get(&d.v, at) {
            Some(v) => !self.codec.stores(d, at, None) || self.stays(d, at, v),
            None => false,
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

/// The entries of `theirs` that `was` has, by their key there.
fn children<'a>(theirs: &Value, was: &'a Value) -> Vec<(String, &'a Value)> {
    let none = match theirs {
        Value::Array(_) => Value::Array(Vec::new()),
        _ => Value::Object(Map::new()),
    };
    let beside = Beside::of(Some(theirs), &none, &Tree::Whole);
    let of = |k: Option<&String>, e: &'a Value| {
        let same = k.filter(|k| theirs.get(k.as_str()).is_some());
        let keys = match same {
            Some(k) => vec![k.clone()],
            None => beside.removed(&none, e),
        };
        keys.into_iter().map(move |k| (k, e))
    };
    match was {
        Value::Object(m) => m.iter().flat_map(|(k, e)| of(Some(k), e)).collect(),
        Value::Array(l) => l.iter().flat_map(|e| of(None, e)).collect(),
        _ => Vec::new(),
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

    /// The codec refuses `member` of `doc` for its value, so it is one that is
    /// written: a member nobody can write is left out without a refusal.
    fn refuses(&self, doc: &Value, member: &str) -> bool {
        let Value::Object(all) = doc else {
            return false;
        };
        // iCalendar writes no new item without a DTSTAMP (`super::body`).
        let mut all = all.clone();
        all.entry(merge::STAMP)
            .or_insert_with(|| "1970-01-01T00:00:00Z".into());
        let refused = (self.wf.encode)(None, &all).err();
        refused.is_some_and(|u| u.fields.contains(&join("", member)))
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
pub(super) fn entries(v: &Value) -> bool {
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

pub(super) fn get<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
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
