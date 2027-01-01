//! `Step::Fidelity`: the probes of each kind written through the node,
//! read back from the provider and compared with the adapter's table.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use musubi_model::capability::Fidelity;
use musubi_model::fidelity::{Kept, Probe, agrees, kept, plain, probes};
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::{MediaType, Raw};
use musubi_model::{CalendarEvent, CalendarTask, Contact, ContactCard, EntityKind, Event, Task};
use musubi_testkit::conformance::{Kind, Skip};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::{Run, Stop};

/// The compared probes, and the fields not compared with the reason.
type Probed = (Vec<(Probe, Kept)>, Vec<(&'static str, String)>);

/// The members that make an item a series: created before its occurrences
/// are changed.
const RULES: &[&str] = &["recurrenceRules", "excludedRecurrenceRules"];

/// Mutation states a write ends in.
const ENDED: &[&str] = &["synced", "failed", "conflict", "uncertain", "cancelled"];

impl Run<'_> {
    /// Runs `Step::Fidelity` over `kinds`.
    pub(super) async fn fidelity(&mut self, kinds: &[Kind]) -> Result<(), Stop> {
        let mut wrong = Vec::new();
        for &kind in kinds {
            let Some(ek) = entity_kind(kind) else {
                continue;
            };
            let table = self.target.fidelity(kind)?;
            let (seen, unchecked) = self.probe(kind, ek).await?;
            let unchecked: BTreeMap<&str, String> = unchecked.into_iter().collect();
            for (field, why) in unchecked {
                eprintln!(
                    "fidelity @ {}: {kind:?} {field} not checked: {why}",
                    self.target.name()
                );
            }
            let mut by_field: BTreeMap<&str, Vec<&(Probe, Kept)>> = BTreeMap::new();
            for s in &seen {
                by_field.entry(s.0.field).or_default().push(s);
            }
            for (field, probes) in by_field {
                // A field the table does not list is missing (the contract).
                let want = table.get(field).copied().unwrap_or(Fidelity::Missing);
                let ks: Vec<Kept> = probes.iter().map(|(_, k)| *k).collect();
                if !agrees(want, &ks) {
                    let how: Vec<String> = probes
                        .iter()
                        .map(|(p, k)| format!("{k:?} {}", p.doc[p.field]))
                        .collect();
                    wrong.push(format!(
                        "{kind:?} {field}: declared {want:?}, the provider gives {}",
                        how.join("; ")
                    ));
                }
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(Stop::Fail(wrong.join("\n")))
        }
    }

    /// Each probe of `kind` with how the provider kept its field, written as
    /// a client gets there: the plain item is created, with the series when
    /// the probe sets a rule beside its field, then, once the node has read
    /// back what the provider stored, updated with every other member the
    /// probe sets. A create or an update the node refuses as
    /// `unsupported_field` is [`Kept::Refused`]; an update it refuses as
    /// `no_scheduling_channel` (attendees where the node found no way to
    /// invite them) is not compared and comes back in the second list with
    /// the reason.
    async fn probe(&mut self, kind: Kind, ek: EntityKind) -> Result<Probed, Stop> {
        let fail = Stop::Fail;
        let label = |i: usize| format!("Fidelity {} {i}", kind.api());
        let home = self.target.home(kind)?;
        let collection = self.collection_of(&home).await.map_err(fail)?;
        let mut created = Vec::new();
        for (i, mut p) in probes(ek, label).into_iter().enumerate() {
            let uid = format!("fidelity-{}-{i}@conformance.musubi.test", kind.api());
            p.doc.insert("uid".into(), json!(uid));
            let mut doc =
                plain(ek, &label(i)).ok_or_else(|| fail(format!("{kind:?} has no plain item")))?;
            doc.insert("uid".into(), json!(uid));
            let mut set = Map::new();
            for (k, v) in &p.doc {
                if doc.get(k) == Some(v) {
                    continue;
                }
                match RULES.contains(&k.as_str()) && k != p.field {
                    true => doc.insert(k.clone(), v.clone()),
                    false => set.insert(k.clone(), v.clone()),
                };
            }
            let key = format!("fidelity-{}-{i}", kind.api());
            let body = json!({ "op": "create", "kind": kind.api(), "collection": collection, "patch": doc });
            let (status, v) = self.mutate(body, &key).await.map_err(fail)?;
            let entity = match (v["mutation"].as_str(), v["entity"].as_str(), status) {
                (Some(m), Some(entity), 200..=299) => {
                    self.ended(m, false).await.map_err(fail)?;
                    Some(entity.to_owned())
                }
                (_, _, 422) if v["error"] == "unsupported_field" => None,
                _ => return Err(fail(format!("plain {kind:?} {i}: {status} {v}"))),
            };
            created.push((i, p, key, entity, set));
        }
        // The node's own read of each created item, which the update is
        // based on (one sync may have begun before the creates ended).
        let settle = Duration::from_secs(20);
        self.synced_again(settle).await.map_err(fail)?;
        self.synced_again(settle).await.map_err(fail)?;
        let mut sent = Vec::new();
        for (i, p, key, entity, set) in created {
            let Some(entity) = entity else {
                sent.push((i, p, Ok(None)));
                continue;
            };
            let at = self.get(&format!("/v1/entities/{entity}")).await;
            let rev = at.map_err(fail)?["rev"].clone();
            let body = json!({ "op": "update", "kind": kind.api(), "entity": entity, "base_rev": rev, "patch": set });
            let (status, v) = self
                .mutate(body, &format!("{key}-set"))
                .await
                .map_err(fail)?;
            let mutation = match status {
                200..=299 => match v["mutation"].as_str() {
                    Some(m) => Ok(Some(m.to_owned())),
                    None => return Err(fail(format!("no mutation id in {v}"))),
                },
                422 if v["error"] == "unsupported_field" => Ok(None),
                422 if v["error"] == "no_scheduling_channel" => Err(v["message"].to_string()),
                _ => {
                    return Err(fail(format!(
                        "probe {} {}: {status} {v}",
                        p.field, p.doc[p.field]
                    )));
                }
            };
            sent.push((i, p, mutation));
        }
        let (mut out, mut unchecked) = (Vec::new(), Vec::new());
        for (i, p, mutation) in sent {
            let m = match mutation {
                Ok(Some(m)) => m,
                Ok(None) => {
                    out.push((p, Kept::Refused));
                    continue;
                }
                Err(why) => {
                    unchecked.push((p.field, why));
                    continue;
                }
            };
            self.ended(&m, true)
                .await
                .map_err(|e| fail(format!("probe {} {}: {e}", p.field, p.doc[p.field])))?;
            let got = self.read_back(kind, &p).await?;
            let k = match ek {
                EntityKind::Event => compare::<CalendarEvent>(&p, &label(i), ek, got),
                EntityKind::Task => compare::<CalendarTask>(&p, &label(i), ek, got),
                _ => compare::<ContactCard>(&p, &label(i), ek, got),
            }
            .map_err(fail)?;
            out.push((p, k));
        }
        Ok((out, unchecked))
    }

    /// `POST /v1/mutations` of `body` under idempotency key `key`.
    async fn mutate(&self, body: Value, key: &str) -> Result<(u16, Value), String> {
        self.api
            .call_with(
                "POST",
                "/v1/mutations",
                Some(&self.admin),
                Some(body),
                &[("idempotency-key", key)],
            )
            .await
            .map_err(|e| format!("POST /v1/mutations: {e}"))
    }

    /// Waits until mutation `m` ends synced (20 s), or, when `changed` may
    /// be, in conflict for `merge`: the provider stored another value than
    /// the one written, which the node then reads as theirs.
    async fn ended(&self, m: &str, changed: bool) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let v = self.get(&format!("/v1/mutations/{m}")).await?;
            let state = v["state"].as_str().unwrap_or_default();
            let merged = || {
                let ds = v["deliveries"].as_array().into_iter().flatten();
                ds.clone().count() > 0 && ds.clone().all(|d| d["reason"] == "merge")
            };
            if state == "synced" || changed && state == "conflict" && merged() {
                return Ok(());
            }
            if ENDED.contains(&state) || Instant::now() > deadline {
                return Err(format!("probe mutation {m}: {v}"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The provider's body of the probe, found by its label and decoded.
    async fn read_back(&mut self, kind: Kind, p: &Probe) -> Result<Value, Stop> {
        let label = label_of(&p.doc)
            .ok_or_else(|| Stop::Fail(format!("probe {} has no label", p.field)))?;
        let handles = self.target.find(kind, &label).await?;
        let [handle] = handles.as_slice() else {
            return Err(Stop::Fail(format!(
                "{} {kind:?} {label:?} at the provider: {handles:?}",
                handles.len()
            )));
        };
        let body = self
            .target
            .remote(handle)
            .await?
            .ok_or_else(|| Stop::Fail(format!("{label:?} is gone at the provider")))?;
        let mut got = self.target.decode(kind, &body)?.map_err(Stop::Fail)?;
        if p.field == "recurrenceOverrides" && self.target.exceptions_apart() {
            self.occurrences(handle, p, &mut got).await?;
        }
        Ok(got)
    }

    /// Puts back into `got` the changed occurrences of the probe that the
    /// provider keeps as events of their own ([`musubi_testkit::conformance::Target::exceptions_apart`]):
    /// each override as the members it set, read from its event.
    async fn occurrences(&mut self, handle: &str, p: &Probe, got: &mut Value) -> Result<(), Stop> {
        let fail = Stop::Fail;
        let zone = p.doc["timeZone"].as_str().unwrap_or("UTC");
        let overrides = p.doc["recurrenceOverrides"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for (at, o) in overrides
            .iter()
            .filter(|(_, o)| o.get("excluded").is_none())
        {
            let start = utc(at, zone).map_err(fail)?;
            let Some(body) = self.target.occurrence(handle, &start).await? else {
                continue;
            };
            let event = self.target.decode(Kind::Event, &body)?.map_err(fail)?;
            let members: Map<String, Value> = o
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| (k.clone(), event[k].clone()))
                .collect();
            got["recurrenceOverrides"][at] = Value::Object(members);
        }
        Ok(())
    }
}

/// `at`, a wall time in `zone`, in UTC as `YYYYMMDDTHHMMSSZ`.
fn utc(at: &str, zone: &str) -> Result<String, String> {
    let wall: jiff::civil::DateTime = at.parse().map_err(|e| format!("{at}: {e}"))?;
    let tz = jiff::tz::TimeZone::get(zone).map_err(|e| format!("{zone}: {e}"))?;
    let z = wall
        .to_zoned(tz)
        .map_err(|e| format!("{at} in {zone}: {e}"))?;
    Ok(z.with_time_zone(jiff::tz::TimeZone::UTC)
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string())
}

/// How `got`, a decoded body, kept the probe's field.
fn compare<T: serde::Serialize + DeserializeOwned>(
    p: &Probe,
    label: &str,
    ek: EntityKind,
    got: Value,
) -> Result<Kept, String> {
    let t: T =
        serde_json::from_value(got).map_err(|e| format!("probe {}: decoded {e}", p.field))?;
    kept(p, label, ek, &t).ok_or_else(|| format!("probe {} does not compare", p.field))
}

/// The text a target finds an object by ([`musubi_testkit::conformance::Object::label`]).
fn label_of(doc: &Map<String, Value>) -> Option<String> {
    let v = doc.get("title").or_else(|| doc.get("name")?.get("full"))?;
    v.as_str().map(str::to_owned)
}

/// The canonical JSON form of a body `C` decodes as kind `K`.
fn decoded<K: musubi_model::Kind, C: Codec<K>>(
    media_type: MediaType,
    body: &str,
) -> Result<Value, String>
where
    K::Canonical: serde::Serialize,
{
    let raw = Raw {
        media_type,
        body: body.as_bytes().to_vec(),
    };
    match C::decode(&raw) {
        Decoded::Canonical(c) => serde_json::to_value(c).map_err(|e| format!("decoded: {e}")),
        other => Err(format!("no canonical view: {other:?} of {body}")),
    }
}

/// [`musubi_testkit::conformance::Target::decode`] of the Google targets.
pub(super) fn google_decode(kind: Kind, body: &str) -> Result<Result<Value, String>, Skip> {
    use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
    match kind {
        Kind::Event => Ok(decoded::<Event, GoogleCodec>(MediaType::Json, body)),
        Kind::Task => Ok(decoded::<Task, TasksCodec>(MediaType::Json, body)),
        Kind::Contact => Ok(decoded::<Contact, PeopleCodec>(MediaType::Json, body)),
        Kind::Group => Err(Skip::because("no fidelity of contact groups")),
    }
}

/// [`musubi_testkit::conformance::Target::decode`] of the DAV targets.
pub(super) fn dav_decode(kind: Kind, body: &str) -> Result<Result<Value, String>, Skip> {
    use musubi_ical::{IcalCodec, VCardCodec};
    match kind {
        Kind::Event => Ok(decoded::<Event, IcalCodec>(MediaType::Calendar, body)),
        Kind::Task => Ok(decoded::<Task, IcalCodec>(MediaType::Calendar, body)),
        Kind::Contact => Ok(decoded::<Contact, VCardCodec>(MediaType::VCard, body)),
        Kind::Group => Err(Skip::because("no fidelity of contact groups")),
    }
}

/// [`musubi_testkit::conformance::Target::fidelity`] from an adapter's table.
pub(super) fn table(
    kind: Kind,
    of: fn(EntityKind) -> BTreeMap<String, Fidelity>,
) -> Result<BTreeMap<String, Fidelity>, Skip> {
    entity_kind(kind)
        .map(of)
        .ok_or_else(|| Skip::because("no fidelity of contact groups"))
}

fn entity_kind(kind: Kind) -> Option<EntityKind> {
    match kind {
        Kind::Event => Some(EntityKind::Event),
        Kind::Task => Some(EntityKind::Task),
        Kind::Contact => Some(EntityKind::Contact),
        Kind::Group => None,
    }
}

#[test]
fn a_probe_has_the_label_a_target_finds() {
    for ek in [EntityKind::Event, EntityKind::Task, EntityKind::Contact] {
        let doc = plain(ek, "x").expect("plain");
        assert_eq!(label_of(&doc).as_deref(), Some("x"), "{ek:?}");
    }
}
