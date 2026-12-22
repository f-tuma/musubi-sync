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
    /// An item of a list is the same item wherever it stands ([`align`]).
    pub fn refused(&self, before: &Lost, old: &Map, new: &Map) -> Vec<String> {
        let was = |f: &str| counterpart(old, new, f, Side::New);
        let now = |f: &str| counterpart(old, new, f, Side::Old);
        let set = self.changed.iter().chain(&self.dropped);
        let set = set.filter(|f| was(f) != at(new, f));
        let unseen = before.dropped.iter().filter(|f| now(f) != at(old, f));
        let replaced = before.changed.iter().filter(|f| {
            let now = now(f);
            now.is_some() && now != at(old, f)
        });
        let mut out: Vec<String> = set.chain(unseen).chain(replaced).cloned().collect();
        out.sort();
        out.dedup();
        out
    }
}

/// The document a pointer is into.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Old,
    New,
}

/// The value in the other document of what `pointer` names in `side`: the
/// same members, and in a list the same item ([`align`]) at its own place
/// there. `None`: the other document has none.
fn counterpart<'a>(old: &'a Map, new: &'a Map, pointer: &str, side: Side) -> Option<&'a Value> {
    let mut steps = pointer
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"));
    let first = steps.next()?;
    let (mut a, mut b) = (old.get(&first)?, new.get(&first)?);
    for t in steps {
        (a, b) = match (a, b) {
            (Value::Object(a), Value::Object(b)) => (a.get(&t)?, b.get(&t)?),
            (Value::Array(a), Value::Array(b)) => {
                let i = t.parse::<usize>().ok()?;
                let same = |a: &Value, b: &Value| a == b;
                let ops = align(a, b, same, |_, _| false, one_member_apart);
                let (x, y) = ops.into_iter().find_map(|op| match op {
                    Aligned::Kept(x, y) | Aligned::Changed(x, y) | Aligned::Moved(x, y) => {
                        let here = if side == Side::Old { x } else { y };
                        (here == i).then_some((x, y))
                    }
                    _ => None,
                })?;
                (a.get(x)?, b.get(y)?)
            }
            _ => return None,
        };
    }
    Some(if side == Side::Old { b } else { a })
}

/// Two items of a list differ in exactly one member (a text item: always):
/// one of them edited, for [`align`].
pub fn one_member_apart(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            keys.into_iter().filter(|k| a.get(*k) != b.get(*k)).count() == 1
        }
        _ => true,
    }
}

/// How the items of a list without ids changed from `old` to `new`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aligned {
    /// `old[.0]` is `new[.1]`, unchanged.
    Kept(usize, usize),
    /// `old[.0]` became `new[.1]`: the one item between the same unchanged
    /// neighbours.
    Changed(usize, usize),
    /// `old[.0]` is `new[.1]`, unchanged, at another place among the kept.
    Moved(usize, usize),
    /// `old[.0]` is gone.
    Removed(usize),
    /// `old[.0]` is gone or became one of the new items next to it, and
    /// nothing says which: what the documents alone cannot decide. Dropping
    /// it is safe only when it holds nothing a new item would not carry.
    Unsure(usize),
    /// `new[.0]` is new.
    Added(usize),
}

/// Matches the items of `old` and `new` by what they are, never by where
/// they stand: the longest common subsequence of `same` items is kept, and
/// an old item outside it that is a new item elsewhere has moved. Of the
/// rest, between two kept items:
///
/// - an old and a new item that are `like` each other (the same address
///   with another label) are one changed item, then those `near` each
///   other (everything but one member the same), as far as such pairs do
///   not cross;
/// - of what is left, a single old item pairs with the first new one (an
///   entry edited in place, others appended); the one old and one new item
///   left of the whole list are one item edited wherever each stands;
/// - what is left then is removed or added;
/// - only several old items against new ones with nothing alike or singly
///   near are not decidable (which of two entries went and which was
///   edited): those old items are [`Aligned::Unsure`].
///
/// The result is in the order of both lists. Limits: of two equal items a
/// removal takes the later one; a pairing in order is the likely reading,
/// not a certain one (the first address removed, the second changed and a
/// third added reads as the first changed), and gives the changed entry
/// what the old one held besides the item.
pub fn align<A, B>(
    old: &[A],
    new: &[B],
    same: impl Fn(&A, &B) -> bool,
    like: impl Fn(&A, &B) -> bool,
    near: impl Fn(&A, &B) -> bool,
) -> Vec<Aligned> {
    let (n, m) = (old.len(), new.len());
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if same(&old[i], &new[j]) {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut kept = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if same(&old[i], &new[j]) && lcs[i][j] == lcs[i + 1][j + 1] + 1 {
            kept.push((i, j));
            (i, j) = (i + 1, j + 1);
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    // An old item outside the kept ones that is a new item elsewhere moved.
    let mut from: Vec<Option<usize>> = vec![None; m];
    let mut moved = vec![false; n];
    for i in (0..n).filter(|i| !kept.iter().any(|k| k.0 == *i)) {
        let to = (0..m).find(|&j| {
            from[j].is_none() && !kept.iter().any(|k| k.1 == j) && same(&old[i], &new[j])
        });
        if let Some(j) = to {
            from[j] = Some(i);
            moved[i] = true;
        }
    }
    // The stretches between kept items, each with its alike pairs: alike
    // items pair up without crossing, so the order of the old items and of
    // the new ones is one order.
    let mut bounds = vec![(0, 0)];
    bounds.extend(kept.iter().map(|&(i, j)| (i + 1, j + 1)));
    let mut gaps = Vec::new();
    for (g, &(i0, j0)) in bounds.iter().enumerate() {
        let (i1, j1) = kept.get(g).copied().unwrap_or((n, m));
        let olds: Vec<usize> = (i0..i1).filter(|&i| !moved[i]).collect();
        let news: Vec<usize> = (j0..j1).filter(|&j| from[j].is_none()).collect();
        let mut partner: Vec<Option<usize>> = vec![None; news.len()];
        // First what is alike, then what is near: each without crossing a
        // pair already made.
        for tier in 0..2 {
            for y in 0..news.len() {
                if partner[y].is_some() {
                    continue;
                }
                let low = partner[..y].iter().flatten().max().map_or(0, |p| p + 1);
                let high = partner[y..]
                    .iter()
                    .flatten()
                    .min()
                    .copied()
                    .unwrap_or(olds.len());
                let fits = |x: &usize| {
                    let (a, b) = (&old[olds[*x]], &new[news[y]]);
                    !partner.contains(&Some(*x)) && if tier == 0 { like(a, b) } else { near(a, b) }
                };
                let mut found = (low..high).filter(fits);
                let first = found.next();
                // Near only when no other is: two phones without a type, one
                // gone and one changed, do not say which is which.
                let single = found.next().is_none()
                    && first.is_some_and(|x| {
                        let others = (0..news.len()).filter(|z| *z != y && partner[*z].is_none());
                        !others
                            .into_iter()
                            .any(|z| near(&old[olds[x]], &new[news[z]]))
                    });
                partner[y] = first.filter(|_| tier == 0 || single);
            }
        }
        gaps.push((j0, j1, olds, news, partner));
    }
    let lone = |g: &(usize, usize, Vec<usize>, Vec<usize>, Vec<Option<usize>>)| {
        let alike = g.4.iter().flatten().count();
        (g.2.len() - alike, g.3.len() - alike)
    };
    let (went, came) = gaps
        .iter()
        .map(lone)
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    // The one old and the one new item left of the whole list are one
    // item edited, wherever each stands.
    let mut across: Option<(usize, usize)> = None;
    if (went, came) == (1, 1) {
        let lone_old = gaps.iter().find_map(|g| {
            (0..g.2.len())
                .find(|x| !g.4.contains(&Some(*x)))
                .map(|x| g.2[x])
        });
        let lone_new = gaps
            .iter()
            .find_map(|g| g.4.iter().position(Option::is_none).map(|y| g.3[y]));
        across = lone_old.zip(lone_new);
    }
    let mut out = Vec::new();
    for (g, gap) in gaps.iter_mut().enumerate() {
        // Of what is left, a single item that went or came pairs with the
        // first on the other side: the entry edited, as an application that
        // edits in place and appends sends it.
        let (lone_old, lone_new) = lone(gap);
        if across.is_none() && lone_old == 1 {
            let mut free = (0..gap.2.len())
                .filter(|x| !gap.4.contains(&Some(*x)))
                .collect::<Vec<_>>();
            free.reverse();
            let mut last = None;
            for y in 0..gap.4.len() {
                match gap.4[y] {
                    Some(p) => last = Some(p),
                    None => {
                        // Only in the order of both lists.
                        if let Some(&x) = free.last() {
                            let after = gap.4[y..].iter().flatten().all(|p| *p > x);
                            if last.is_none_or(|l| l < x) && after {
                                gap.4[y] = Some(x);
                                last = Some(x);
                                free.pop();
                            }
                        }
                    }
                }
            }
        }
        let (j0, j1, olds, news, partner) = &*gap;
        // An old item that goes while a new one comes may be that one.
        // Several went and several others came, nothing in common: one
        // that went may be any that came.
        let unsure = lone_old >= 2 && lone_new >= 1;
        let gone = |x: usize| match unsure {
            false => Aligned::Removed(olds[x]),
            true => Aligned::Unsure(olds[x]),
        };
        // In the order of both: an old item goes before the pair after it.
        let (mut x, mut y) = (0, 0);
        for (j, origin) in from.iter().enumerate().take(*j1).skip(*j0) {
            if let Some(i) = *origin {
                out.push(Aligned::Moved(i, j));
                continue;
            }
            if let Some((i, _)) = across.filter(|a| a.1 == j) {
                y += 1;
                out.push(Aligned::Changed(i, j));
                continue;
            }
            let slot = partner[y];
            y += 1;
            let upto = slot.unwrap_or(x);
            out.extend(
                (x..upto)
                    .filter(|x| across.is_none_or(|a| a.0 != olds[*x]))
                    .map(gone),
            );
            x = upto;
            match slot {
                Some(p) => {
                    out.push(Aligned::Changed(olds[p], news[y - 1]));
                    x = p + 1;
                }
                None => out.push(Aligned::Added(j)),
            }
        }
        out.extend(
            (x..olds.len())
                .filter(|x| across.is_none_or(|a| a.0 != olds[*x]))
                .map(gone),
        );
        if let Some(&(i, j)) = kept.get(g) {
            out.push(Aligned::Kept(i, j));
        }
    }
    out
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

    /// An item of a list the provider keeps in another form is not edited by
    /// one that goes, comes or stands elsewhere; it is when it changes.
    #[test]
    fn a_lost_item_is_the_same_wherever_it_stands() {
        let map = |v: Value| v.as_object().cloned().unwrap();
        let mail = |a: &str, label: &str| serde_json::json!({"address": a, "label": label});
        let (a, odd, c) = (mail("a", "home"), mail("b", "boat"), mail("c", "work"));
        let doc = |items: Vec<&Value>| map(serde_json::json!({ "emails": items }));
        let lost = |f: &str| Lost {
            changed: vec![f.to_owned()],
            dropped: Vec::new(),
        };
        let old = doc(vec![&a, &odd, &c]);
        let before = lost("emails/1/label");
        for (new, at) in [
            (doc(vec![&odd, &a, &c]), 0),
            (doc(vec![&odd, &c]), 0),
            (doc(vec![&a, &c, &odd]), 2),
            (doc(vec![&a, &mail("d", "home"), &odd, &c]), 2),
        ] {
            let after = lost(&format!("emails/{at}/label"));
            assert_eq!(after.refused(&before, &old, &new), Vec::<String>::new());
        }
        // Another label the provider does not keep, at another place too.
        let new = doc(vec![&mail("b", "raft"), &a, &c]);
        let after = lost("emails/0/label");
        assert_eq!(
            after.refused(&before, &old, &new),
            ["emails/0/label", "emails/1/label"]
        );
        // Such a label on an item that had another one, and on a new item.
        let new = doc(vec![&mail("a", "boat"), &odd, &c]);
        let both = Lost {
            changed: vec!["emails/0/label".into(), "emails/1/label".into()],
            dropped: Vec::new(),
        };
        assert_eq!(both.refused(&before, &old, &new), ["emails/0/label"]);
        let new = doc(vec![&a, &odd, &c, &mail("d", "raft")]);
        let both = Lost {
            changed: vec!["emails/1/label".into(), "emails/3/label".into()],
            dropped: Vec::new(),
        };
        assert_eq!(both.refused(&before, &old, &new), ["emails/3/label"]);
    }

    #[test]
    fn items_are_aligned_by_what_they_are() {
        use Aligned::{Added, Changed, Kept, Moved, Removed, Unsure};
        // Alike: the same first letter.
        let of = |old: &[&str], new: &[&str]| {
            align(
                old,
                new,
                |a, b| a == b,
                |a, b| a.as_bytes()[0] == b.as_bytes()[0],
                |a, b| a.len() > 1 && a[1..] == b[1..],
            )
        };
        assert_eq!(
            of(&["a", "b", "c"], &["b", "c"]),
            [Removed(0), Kept(1, 0), Kept(2, 1)]
        );
        assert_eq!(
            of(&["a", "b", "c"], &["a", "x", "c"]),
            [Kept(0, 0), Changed(1, 1), Kept(2, 2)]
        );
        assert_eq!(of(&["a", "a"], &["a"]), [Kept(0, 0), Removed(1)]);
        // One goes and another changes: the changed one is found by what it
        // is like, not by its place.
        assert_eq!(
            of(&["a", "b", "c"], &["b2", "c"]),
            [Removed(0), Changed(1, 0), Kept(2, 1)]
        );
        // An entry edited while another is added: edited in place, the new
        // one appended.
        assert_eq!(
            of(&["a", "b"], &["x", "b", "y"]),
            [Changed(0, 0), Kept(1, 1), Added(2)]
        );
        assert_eq!(of(&["a"], &["x", "y"]), [Changed(0, 0), Added(1)]);
        assert_eq!(
            of(&["a", "b"], &["x", "y"]),
            [Added(0), Added(1), Unsure(0), Unsure(1)]
        );
        assert_eq!(of(&["a", "b"], &["x"]), [Added(0), Unsure(0), Unsure(1)]);
        // Near: the same but for one part.
        assert_eq!(of(&["ap", "bq"], &["cq"]), [Removed(0), Changed(1, 0)]);
        // The one old and the one new item left over are one, wherever.
        assert_eq!(of(&["a", "b"], &["b", "x"]), [Kept(1, 0), Changed(0, 1)]);
        // Several against another number of several: not decidable.
        assert_eq!(
            of(&["a", "b", "c"], &["x", "y"]),
            [Added(0), Added(1), Unsure(0), Unsure(1), Unsure(2)]
        );
        assert_eq!(of(&["a", "b"], &["b"]), [Removed(0), Kept(1, 0)]);
        // An item at another place is itself, whatever comes or goes.
        assert_eq!(
            of(&["a", "b"], &["x", "b", "a"]),
            [Added(0), Kept(1, 1), Moved(0, 2)]
        );
        assert_eq!(
            of(&["a", "b", "c"], &["c", "a", "b"]),
            [Moved(2, 0), Kept(0, 1), Kept(1, 2)]
        );
        assert_eq!(of(&[], &[]), []);
    }
}
