//! A re-decode under edits on their way to the provider: the item's new
//! canonical form is the base, and what our undelivered mutations hold in the
//! entity is put over it. A re-decode alone never settles a delivery.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use musubi_model::event::PatchObject;
use musubi_model::store::{CanonicalJson, CollectionState, Include, ItemWrite, Occurrences};
use musubi_model::{CollectionId, EntityId, Seq, StoreError, TenantStore};
use serde_json::Value;

use crate::ingest::{self, Index};
use crate::{Codecs, merge, overlay, project};

/// The codecs of a collection's provider; `None` without its account.
pub(crate) type CodecsOf<'a> = &'a dyn Fn(&CollectionState) -> Result<Option<Codecs>, StoreError>;

/// The entities with a projected edit that may still reach the provider.
pub(crate) fn waiting<T: TenantStore>(store: &T) -> Result<HashSet<EntityId>, StoreError> {
    let due = store.due_deliveries(u32::MAX)?;
    Ok(due
        .into_iter()
        .chain(store.revivable()?)
        .map(|d| d.entity)
        .collect())
}

/// Re-decodes the items of `entities` stored in another version than their
/// provider's codecs have ([`redecode`]).
pub(crate) fn bring_up<T: TenantStore>(
    store: &mut T,
    entities: HashSet<EntityId>,
    codecs: CodecsOf<'_>,
    overlay: &overlay::Tenant,
    index: Index,
) -> Result<(), StoreError> {
    let mut cols: Option<Vec<CollectionState>> = None;
    let mut stale: BTreeMap<CollectionId, Vec<ItemWrite>> = BTreeMap::new();
    for id in entities {
        let inc = Include {
            placements: true,
            raw: false,
        };
        let placements = store.entity(id, inc)?.map(|e| e.placements);
        for p in placements.into_iter().flatten() {
            let Some(item) = store.item(p.item, Include::default())? else {
                continue;
            };
            // A provisional item (empty validator) has only our own state.
            if item.tombstone || item.validator.0.is_empty() {
                continue;
            }
            let cols = match &mut cols {
                Some(c) => c,
                None => cols.insert(store.collections()?),
            };
            let col = cols.iter().find(|c| c.id == item.collection);
            let Some(codecs) = col.map(codecs).transpose()?.flatten() else {
                continue;
            };
            let current = ingest::versions(&codecs, item.kind);
            // Mapping 0: no codec, the kind is kept raw only.
            if current.1 == 0 || current == (item.schema_version, item.mapping_version) {
                continue;
            }
            let inc = Include {
                placements: false,
                raw: true,
            };
            let w = store
                .item(p.item, inc)?
                .and_then(|i| ingest::redecode_write(i, &codecs, index));
            stale.entry(item.collection).or_default().extend(w);
        }
    }
    for (col, items) in stale {
        redecode(store, col, items, overlay, index)?;
    }
    Ok(())
}

/// Writes the re-decoded `items` of `col` ([`TenantStore::redecode`]). Where
/// a projected edit of the entity is still on its way, the new form gets what
/// the edit holds in it ([`over`]); an entity deleted by us stays deleted.
/// The overlay applies its unprojected edits again over the result.
pub(crate) fn redecode<T: TenantStore>(
    store: &mut T,
    col: CollectionId,
    mut items: Vec<ItemWrite>,
    overlay: &overlay::Tenant,
    index: Index,
) -> Result<Seq, StoreError> {
    let keys: Vec<_> = items.iter().map(|w| w.key.clone()).collect();
    let states = store.items_by_remote(col, &keys)?;
    let waiting = waiting(store)?;
    let projected = store.projection()?.projected;
    for w in &mut items {
        // The store skips an item that changed since it was read.
        let state = states
            .iter()
            .find(|s| s.key == w.key && s.raw_hash == w.raw_hash && !s.tombstone);
        let Some(state) = state.filter(|s| waiting.contains(&s.entity)) else {
            continue;
        };
        let Some(entity) = store.entity(state.entity, Include::default())? else {
            continue;
        };
        let Some(held) = entity.canonical.filter(|_| !entity.tombstone) else {
            w.canonical = store
                .item(state.item, Include::default())?
                .and_then(|i| i.observed);
            w.occurrences = Occurrences::default();
            continue;
        };
        let mut patches = Vec::new();
        for m in store.outstanding(state.entity)? {
            if m.pos <= projected {
                patches.push(project::patch_of(&m)?);
            }
        }
        let doc = over(w, &held, &patches);
        let rid = w.correlation.as_ref().and_then(|c| c.recurrence_id);
        w.occurrences = ingest::occurrences(w.kind, &w.key, &doc, rid, index)?;
        w.canonical = Some(doc);
    }
    let mut st = overlay.lock();
    let head = store.redecode(col, &items)?;
    for s in states {
        if st.last(s.entity).is_some()
            && let Some(e) = store.entity(s.entity, Include::default())?
        {
            st.rebase(s.entity, e.canonical.filter(|_| !e.tombstone), e.rev);
        }
    }
    Ok(head)
}

/// The re-decoded form of `w` with what `patches` hold in `held`, the
/// entity's state with them: a member still as they set it is ours and stays;
/// one an incoming change or a hand-over took since stays the provider's.
/// `held` itself when the new form is missing or does not carry ours: the
/// edit then goes on or fails at its delivery, never here.
fn over(w: &ItemWrite, held: &CanonicalJson, patches: &[PatchObject]) -> CanonicalJson {
    let value = |d: &CanonicalJson| serde_json::from_str::<Value>(d.get()).ok();
    let merged = w.canonical.as_ref().and_then(value).zip(value(held));
    let Some((mut new, old)) = merged else {
        return held.clone();
    };
    let mut edited = old.clone();
    let mut paths = BTreeSet::new();
    for (path, v) in patches.iter().flatten().filter(|(p, _)| *p != merge::STAMP) {
        // One whose parent is gone holds nothing any more.
        if merge::set(&mut edited, path, v).is_some() {
            paths.insert(merge::segments(path));
        }
    }
    for path in &paths {
        // A prefix sorts before its extensions and covers them.
        let covered = (1..path.len()).any(|n| paths.contains(&path[..n]));
        if !covered {
            carry(&mut new, &old, &edited, path);
        }
    }
    // No further change: `new` is checked and put in the canonical form.
    let doc = serde_json::value::to_raw_value(&new).ok();
    match merge::apply_patch(w.kind, doc.as_ref(), &PatchObject::new()) {
        Ok(doc) => doc,
        Err(e) => {
            tracing::warn!(key = %w.key.0, error = %e, "re-decoded item does not carry the waiting edit");
            held.clone()
        }
    }
}

/// Puts the member of `held` at `path` into `new` where it is still as in
/// `edited`; of an object that is not, each member on its own.
fn carry(new: &mut Value, held: &Value, edited: &Value, path: &[String]) {
    let (Some((first, rest)), Some(o)) = (path.split_first(), new.as_object_mut()) else {
        return;
    };
    let (h, e) = (held.get(first), edited.get(first));
    if rest.is_empty() && h == e {
        match h {
            Some(v) => o.insert(first.clone(), v.clone()),
            None => o.remove(first),
        };
        return;
    }
    let (Some(h @ Value::Object(hs)), Some(e @ Value::Object(es))) = (h, e) else {
        return;
    };
    // A parent the new form lacks is made for what is ours in it.
    let made = !o.get(first).is_some_and(Value::is_object);
    if made {
        o.insert(first.clone(), Value::Object(Default::default()));
    }
    let n = &mut o[first];
    if rest.is_empty() {
        let members: BTreeSet<&String> = hs.keys().chain(es.keys()).collect();
        for k in members {
            carry(n, h, e, std::slice::from_ref(k));
        }
    } else {
        carry(n, h, e, rest);
    }
    if made && n.as_object().is_some_and(|n| n.is_empty()) {
        o.remove(first);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `new` with what `patch` holds in `held`.
    fn carried(new: Value, held: Value, patch: Value) -> Value {
        let mut edited = held.clone();
        let mut out = new;
        let patch = patch.as_object().unwrap();
        for (k, v) in patch {
            merge::set(&mut edited, k, v).unwrap();
        }
        for k in patch.keys() {
            carry(&mut out, &held, &edited, &merge::segments(k));
        }
        out
    }

    #[test]
    fn a_member_as_we_set_it_goes_over_the_new_form() {
        assert_eq!(
            carried(
                json!({"title": "old", "description": "NEW", "color": "red"}),
                json!({"title": "mine", "description": "new"}),
                json!({"title": "mine", "color": null}),
            ),
            json!({"title": "mine", "description": "NEW"}),
            "our removal too"
        );
    }

    #[test]
    fn a_member_taken_from_us_stays_the_new_form() {
        assert_eq!(
            carried(
                json!({"title": "THEIRS"}),
                json!({"title": "theirs"}),
                json!({"title": "mine"}),
            ),
            json!({"title": "THEIRS"})
        );
    }

    /// Their element of a list merged with ours stays in the new form.
    #[test]
    fn a_merged_list_is_carried_per_element() {
        assert_eq!(
            carried(
                json!({"emails": {"a": {"address": "OLD"}, "c": {"address": "C"}}}),
                json!({"emails": {"a": {"address": "mine"}, "c": {"address": "c"}}}),
                json!({"emails": {"a": {"address": "mine"}}}),
            ),
            json!({"emails": {"a": {"address": "mine"}, "c": {"address": "C"}}})
        );
    }

    #[test]
    fn a_parent_the_new_form_lacks_is_made_only_for_ours() {
        let new = json!({"title": "s"});
        let held = json!({"title": "s", "recurrenceOverrides": {"x": {"title": "mine"}}});
        let ours = json!({"recurrenceOverrides/x": {"title": "mine"}});
        assert_eq!(carried(new.clone(), held.clone(), ours), held);
        let lost = json!({"recurrenceOverrides/x": {"title": "other"}});
        assert_eq!(carried(new.clone(), held, lost), new);
    }
}
