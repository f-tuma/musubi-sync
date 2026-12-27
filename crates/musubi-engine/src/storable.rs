//! What a provider can store of a mutation (docs/plan/phase3.md 5.4). The
//! codec alone knows: [`WriteFn::project`] is the part of a document the
//! provider keeps, [`WriteFn::encode`] refuses what it cannot write. Accept
//! asks before anything is logged, delivery builds the write the same way,
//! so an edit ([`crate::edits`]) either reaches the provider or its
//! mutation is refused.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use musubi_model::patch::{self, Map};
use musubi_model::remote::MediaType;
use musubi_model::store::{CanonicalJson, CollectionState, Include, ItemView, MutationOp, Pos};
use musubi_model::write::Unsupported;
use musubi_model::{
    CollectionId, EntityKind, ItemId, MutationError, Raw, Storage, StoreError, TenantStore,
};
use serde_json::Value;

use crate::edits::{Beside, Change, Tree, edited, except, join, overlap, shown};
use crate::series::OVERRIDES;
use crate::{Codecs, EngineError, Inner, WriteFn, ingest, merge};

mod judge;

use judge::{entries, get, lost};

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

    /// The item with only the exceptions `kept` of its series; the others are
    /// not read. `None` if the codec cannot tell them apart, or the whole does
    /// not decode.
    fn excerpt(item: &ItemView, codecs: &Codecs, kept: &BTreeSet<String>) -> Option<Self> {
        item.observed.as_ref()?;
        let at: Result<_, _> = kept.iter().map(|k| k.parse()).collect();
        let raw = (codecs.excerpt?)(item.raw.as_ref()?, &at.ok()?)?;
        let item = ItemView {
            raw: Some(raw),
            ..item.clone()
        };
        let theirs = Theirs::of(&item, codecs).ok()??;
        // The codec may leave others near them.
        let state = keeping(&theirs.state, |k| kept.contains(k));
        Some(Theirs { state, ..theirs })
    }
}

fn value(doc: &CanonicalJson) -> Result<Value, Unsupported> {
    serde_json::from_str(doc.get()).map_err(|e| Unsupported::new(e.to_string()))
}

/// The content that brings the provider from `theirs` (its state and raw
/// content, `None` if it never had the item) to `doc`, with the projection
/// it then has; `None` if it has it already. The codec gets what differs as
/// `doc` has it, not its projection: it refuses a value the provider would
/// lose a part of, naming it, and writes the projection of the rest.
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
    let object = |doc: &Value| unstamped(doc.as_object().cloned().unwrap_or_default());
    let mut ours = projected(doc, "the entity does not project")?;
    let base = match theirs {
        Some((state, _)) => projected(state, "the item does not project")?,
        None => Map::new(),
    };
    let state = theirs.map(|(state, _)| object(state)).unwrap_or_default();
    let mut edits = patch::diff(&state, &object(doc));
    let same = base == ours;
    if theirs.is_none() {
        // The codec has no clock and iCalendar needs a DTSTAMP (K4), which
        // holds whole seconds.
        let failed = |e: String| Unsupported::new(e);
        let at = Timestamp::from_second(now.as_second()).map_err(|e| failed(e.to_string()))?;
        let at = serde_json::to_value(at).map_err(|e| failed(e.to_string()))?;
        edits.insert(merge::STAMP.into(), at.clone());
        ours.insert(merge::STAMP.into(), at);
    } else if edits.is_empty() {
        return Ok(None);
    }
    let raw = (wf.encode)(theirs.map(|(_, raw)| raw), &edits)?;
    // Edits of what the provider does not carry at all change nothing there.
    // Equal projections alone do not say so: a value that no write can make,
    // a zone without its rule, projects like none, and an edit removes it.
    let written = theirs.is_none_or(|(_, theirs)| !same || !same_content(theirs, &raw));
    Ok(written.then_some((raw, ours)))
}

/// Both have the same content; JSON whatever the order and the spaces.
fn same_content(a: &Raw, b: &Raw) -> bool {
    let json = |r: &Raw| serde_json::from_slice::<Value>(&r.body).ok();
    let json = |r: &Raw| (r.media_type == MediaType::Json).then(|| json(r)).flatten();
    match (json(a), json(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a.body == b.body,
    }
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
    /// If `before` and `after` leave out exceptions of a series because the
    /// mutation does not touch them.
    pub lean: Option<Lean<'a>>,
    /// What it changes, as pointers into `after`.
    pub edits: &'a [String],
    /// The collections the entity is in, each with its item (`None` until
    /// the provider has one).
    pub targets: &'a [(CollectionId, Option<ItemId>)],
}

/// What a [`Checked`] leaves out.
#[derive(Clone, Copy)]
pub(crate) struct Lean<'a> {
    /// The exceptions it has.
    pub kept: &'a BTreeSet<String>,
    /// The states before and after the mutation, whole.
    pub whole: &'a dyn Fn() -> Result<(Value, Value), StoreError>,
}

/// Refuses a mutation some target of which cannot store an edit of it,
/// naming the edits. What the entity holds besides is not judged. A
/// collection whose provider writes no `kind` refuses nothing: its
/// deliveries wait.
///
/// Gives the edits that are none to any target ([`idle`]).
pub(crate) fn check<S: Storage>(
    inner: &Inner<S>,
    store: &S::Tenant,
    m: &Checked<'_>,
) -> Result<Vec<String>, EngineError> {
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
        return Ok(Vec::new());
    }
    let cols = store.collections()?;
    let mut fields = BTreeSet::new();
    let mut without: Option<BTreeSet<String>> = None;
    let mut none_of = |target: Vec<String>| {
        let target = target.into_iter().collect();
        without = Some(match without.take() {
            Some(all) => &all & &target,
            None => target,
        });
    };
    for (col, item) in m.targets {
        let writer = match cols.iter().find(|c| c.id == *col) {
            Some(col) => writer(inner, col, m.kind)?,
            None => None,
        };
        let Some((wf, codecs)) = writer else {
            none_of(Vec::new());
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
        let stored = view.as_ref().filter(|i| !i.validator.0.is_empty());
        let judged = match (stored, m.lean) {
            (None, _) => refused(&wf, m, &names, None),
            (Some(item), None) => over(&wf, m, &names, item, &codecs),
            (Some(item), Some(lean)) => match Theirs::excerpt(item, &codecs, lean.kept) {
                Some(theirs) => refused(&wf, m, &names, Some(&theirs)),
                None => {
                    let (before, after) = (lean.whole)()?;
                    let m = Checked {
                        before: Some(&before),
                        after: &after,
                        lean: None,
                        ..*m
                    };
                    over(&wf, &m, &names, item, &codecs)
                }
            },
        };
        match judged {
            Ok(j) => {
                fields.extend(j.lost);
                none_of(j.idle);
            }
            Err(u) => fields.extend(named(&names, &u.fields, |_| true)),
        }
    }
    if fields.is_empty() {
        return Ok(without.into_iter().flatten().collect());
    }
    let fields = fields.into_iter().collect();
    Err(MutationError::UnsupportedField { fields }.into())
}

/// [`refused`] over all that the provider has of `item`.
fn over(
    wf: &WriteFn,
    m: &Checked<'_>,
    names: &[String],
    item: &ItemView,
    codecs: &Codecs,
) -> Result<Judged, Unsupported> {
    let theirs = Theirs::of(item, codecs)?;
    refused(wf, m, names, theirs.as_ref())
}

/// What one target says of a mutation.
struct Judged {
    /// The edits it cannot store.
    lost: Vec<String>,
    /// Those that are no edits to it ([`idle`]).
    idle: Vec<String>,
}

/// The edits of `m` a write over `theirs` would leave out or the codec
/// refuses, of `names`: the edits and the lists that only changed their order.
fn refused(
    wf: &WriteFn,
    m: &Checked<'_>,
    names: &[String],
    theirs: Option<&Theirs>,
) -> Result<Judged, Unsupported> {
    let now = Timestamp::now();
    let Some(t) = theirs else {
        let lost = lost(wf, m.kind, m.before, m.after, None, m.edits)?;
        if lost.is_empty() {
            body(wf, m.after, None, now)?;
        }
        let idle = Vec::new();
        return Ok(Judged { lost, idle });
    };
    let idle = idle(m, &t.state);
    let rest = |of: &[String]| -> Vec<String> {
        let left = of.iter().filter(|e| !idle.contains(e));
        left.cloned().collect()
    };
    let (edits, names) = (rest(m.edits), rest(names));
    let mut lost = lost(wf, m.kind, m.before, m.after, Some(&t.state), &edits)?;
    if lost.is_empty() && !names.is_empty() {
        let (doc, state) = apart(m.after, &t.state);
        let theirs = (&state, &t.raw);
        if let Err(u) = body_over(wf, &doc, theirs, &edits, now) {
            lost = named(&names, &u.fields, |e| fails(wf, &doc, theirs, e, now));
        }
    }
    Ok(Judged { lost, idle })
}

/// The edits of `m` that remove an entry, or a whole map of them, that the
/// provider does not have: it never took them, so there is nothing to
/// remove, and what it has beside them is not the mutation's to touch.
fn idle(m: &Checked<'_>, state: &Value) -> Vec<String> {
    let none = Value::Object(Map::new());
    let never_took = |e: &&String| {
        let at = merge::segments(e);
        let Some(was) = m.before.and_then(|b| get(b, &at)) else {
            return false;
        };
        let map = match at.len() {
            1 => &at[..],
            2 => &at[..1],
            _ => return false,
        };
        let (Some(theirs), None) = (get(state, map), get(m.after, &at)) else {
            return false;
        };
        let own = get(m.after, map).unwrap_or(&none);
        let beside = Beside::of(Some(theirs), own, &Tree::Whole);
        match (at.get(1), was) {
            (Some(k), was) => beside.lacks(own, k, was),
            (None, Value::Object(l)) if entries(was) => {
                l.iter().all(|(k, was)| beside.lacks(own, k, was))
            }
            _ => false,
        }
    };
    m.edits.iter().filter(never_took).cloned().collect()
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

/// A mutation being delivered.
pub(crate) struct Sending {
    pub pos: Pos,
    pub change: Change,
}

/// [`body`] for `doc` over `theirs`. What the entity holds and the provider
/// never took is no edit: if the codec refuses a member, only the `edits` of
/// it are written, and if that does not help, only the `edits` at all (the
/// member may not go with another one), so that an old loss refuses no later
/// mutation.
fn body_over(
    wf: &WriteFn,
    doc: &Value,
    (state, raw): (&Value, &Raw),
    edits: &[String],
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Unsupported> {
    let mut members = BTreeSet::new();
    let mut less = doc.clone();
    let mut tried = body_beside(wf, doc, (state, raw), edits, now);
    loop {
        let refused = match tried {
            Ok(body) => return Ok(body),
            Err(u) => u,
        };
        // Each turn takes a member more.
        let known = members.len();
        let named = refused.fields.iter().map(|f| merge::segments(f).remove(0));
        members.extend(named);
        if members.len() == known {
            let only = edited(edits, doc, state, &BTreeSet::new());
            // Then it is the edits that are refused.
            return match only == less {
                true => Err(refused),
                false => body(wf, &only, Some((state, raw)), now),
            };
        }
        less = edited(edits, doc, state, &members);
        tried = body(wf, &less, Some((state, raw)), now);
    }
}

/// [`body`] for `doc` over `theirs`. Of what the codec refuses, a value that
/// is none of the `edits` and that the provider does not hold as `doc` does
/// is an old loss (an entry of a map can carry one under a key the provider
/// does not know): if there is nothing else, its member is written as the
/// provider stores it. One the provider holds as it is the edits make a
/// loss: an occurrence that inherits what they change.
fn body_beside(
    wf: &WriteFn,
    doc: &Value,
    theirs: (&Value, &Raw),
    edits: &[String],
    now: Timestamp,
) -> Result<Option<(Raw, Map)>, Unsupported> {
    let refused = match body(wf, doc, Some(theirs), now) {
        Ok(body) => return Ok(body),
        Err(u) => u,
    };
    let (Some(stored), Value::Object(own)) = (project(wf, doc), doc) else {
        return Err(refused);
    };
    let held = |f: &String| {
        let at = |v: &Value| patch::at(v.as_object()?, f).cloned();
        at(theirs.0) == at(doc)
    };
    if refused.fields.is_empty() || touch(edits, &refused.fields) || refused.fields.iter().any(held)
    {
        return Err(refused);
    }
    let mut own = own.clone();
    for f in &refused.fields {
        let member = merge::segments(f).remove(0);
        match stored.get(&member) {
            Some(v) => drop(own.insert(member, v.clone())),
            None => drop(own.remove(&member)),
        }
    }
    body(wf, &Value::Object(own), Some(theirs), now)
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
///
/// Of an update that does not say what it changes ([`Change::unsure`]) such
/// a value may be one the entity had before: it is refused only if it
/// brings the provider nothing else.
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
    let d = Delivery {
        wf,
        kind,
        doc: &doc,
        theirs,
        now,
    };
    let mut own: Vec<Own<'_>> = sending
        .iter()
        .map(|of| Own {
            of,
            edits: of.change.held(kind, &doc),
        })
        .collect();
    loop {
        let edits: BTreeSet<&String> = own.iter().flat_map(|o| &o.edits).collect();
        let edits: Vec<String> = edits.into_iter().cloned().collect();
        let (fields, why) = match d.attempt(&edits) {
            Ok(body) => return Ok(body),
            Err(refused) => refused,
        };
        let rows = d.carrying(&own, &fields);
        if !rows.is_empty() {
            return Err(Refused { rows, why });
        }
        for o in own.iter_mut().filter(|o| o.has(&fields)) {
            tracing::warn!(
                pos = o.of.pos.0,
                why,
                "delivered without a value that it may only repeat"
            );
            o.edits = except(&o.edits, &doc, &fields);
        }
    }
}

/// A mutation being delivered and the edits of it that are written.
struct Own<'a> {
    of: &'a Sending,
    edits: Vec<String>,
}

impl Own<'_> {
    fn has(&self, fields: &[String]) -> bool {
        touch(&self.edits, fields)
    }
}

fn touch(edits: &[String], fields: &[String]) -> bool {
    edits.iter().any(|p| fields.iter().any(|f| overlap(p, f)))
}

/// The edits a write cannot carry, and why.
type Uncarried = (Vec<String>, String);

/// What the mutations being delivered are written with.
struct Delivery<'a> {
    wf: &'a WriteFn,
    kind: EntityKind,
    doc: &'a Value,
    theirs: Option<&'a Theirs>,
    now: Timestamp,
}

impl Delivery<'_> {
    /// The write with `edits`, or those of them it cannot carry and why.
    fn attempt(&self, edits: &[String]) -> Result<Option<(Raw, Map)>, Uncarried> {
        let (wf, doc, now) = (self.wf, self.doc, self.now);
        let state = self.theirs.map(|t| &t.state);
        // What the entity was before is not known any more.
        let lost = lost(wf, self.kind, None, doc, state, edits);
        let lost = lost.map_err(|u| (edits.to_vec(), u.to_string()))?;
        if !lost.is_empty() {
            let why = format!("not stored by the provider: {}", lost.join(", "));
            return Err((lost, why));
        }
        let body = match self.theirs {
            Some(t) => body_over(wf, doc, (&t.state, &t.raw), edits, now),
            None => body(wf, doc, None, now),
        };
        body.map_err(|u| {
            let fields = named(edits, &u.fields, |e| {
                self.theirs
                    .is_none_or(|t| fails(wf, doc, (&t.state, &t.raw), e, now))
            });
            let why = match fields.is_empty() {
                true => u.to_string(),
                false => format!("{u}: {}", fields.join(", ")),
            };
            (fields, why)
        })
    }

    /// The mutations refused for `fields`, which `own` have: all if nobody
    /// has one, or a create has (without it there is nothing for the others
    /// to change). Empty if only updates have them that may repeat them and
    /// bring more. With one that is refused goes every one known to repeat
    /// its value: it would bring it back.
    fn carrying(&self, own: &[Own<'_>], fields: &[String]) -> Vec<Pos> {
        let all = || own.iter().map(|o| o.of.pos).collect();
        let create = |o: &&Own<'_>| matches!(o.of.change.op, MutationOp::Create { .. });
        let having: Vec<&Own<'_>> = own.iter().filter(|o| o.has(fields)).collect();
        if having.is_empty() || having.iter().any(create) {
            return all();
        }
        let spared = |o: &Own<'_>| o.of.change.unsure() && self.brings_more(o, fields);
        if having.iter().all(|o| spared(o)) {
            return Vec::new();
        }
        let repeats = |o: &Own<'_>| touch(&o.of.change.carried(self.kind, self.doc), fields);
        let refused = |o: &&Own<'_>| (o.has(fields) || repeats(o)) && !spared(o);
        let rows: Vec<&Own<'_>> = own.iter().filter(refused).collect();
        match rows.iter().any(create) {
            true => all(),
            false => rows.iter().map(|o| o.of.pos).collect(),
        }
    }

    /// Without `fields` the values of `o` still change what the provider
    /// has, or would have if a later mutation had not replaced them.
    fn brings_more(&self, o: &Own<'_>, fields: &[String]) -> bool {
        let changes = |edits: &[String], doc: &Value| {
            let over = |t: &Theirs| {
                let doc = edited(edits, doc, &t.state, &BTreeSet::new());
                let theirs = (&t.state, &t.raw);
                let body = body_beside(self.wf, &doc, theirs, edits, self.now);
                !matches!(body, Ok(None))
            };
            !edits.is_empty() && self.theirs.is_none_or(over)
        };
        if changes(&except(&o.edits, self.doc, fields), self.doc) {
            return true;
        }
        let replaced = o.of.change.replaced(self.kind, self.doc);
        replaced.is_some_and(|(doc, mut edits)| {
            edits.retain(|e| !fields.iter().any(|f| overlap(e, f)));
            changes(&edits, &doc)
        })
    }
}
