//! The laws a codec's `project`, `encode` and `lift` keep for any canonical
//! document ([`crate::canonical`] draws them), as checks for property tests.

use musubi_model::Raw;
use musubi_model::patch::Map;
use musubi_model::write::{CodecWrite, KindWrite, Unsupported};
use proptest::prelude::*;
use serde_json::{Value, json};

use crate::canonical::object;

/// The laws `project`, `encode` and `lift` of one codec keep for any
/// document. Patches are built as the delivery worker builds them
/// (`musubi-engine`, `deliver::request`): the diff of two projections
/// without `updated`, which a create carries as its stamp.
pub struct Laws<K: KindWrite, C> {
    /// Makes the body of a create what the provider stores of it (an id the
    /// server assigns); the identity where the body is stored as sent.
    pub stored: fn(Raw) -> Raw,
    /// The part of a document one create carries; the rest follows as an
    /// update of the created object (Google: an occurrence can be changed
    /// only once its series exists). The identity where a create carries all.
    pub first: fn(&K::Canonical) -> K::Canonical,
    kind: std::marker::PhantomData<(K, C)>,
}

const STAMP: &str = "updated";

fn unstamped(mut m: Map) -> Map {
    m.remove(STAMP);
    m
}

fn refused(what: &str, e: &Unsupported) -> TestCaseError {
    TestCaseError::fail(format!("{what} refused: {e} {:?}", e.fields))
}

impl<K: KindWrite, C: CodecWrite<K>> Laws<K, C>
where
    K::Canonical: serde::Serialize + Clone,
{
    /// The laws of codec `C` for kind `K`.
    pub fn new(stored: fn(Raw) -> Raw) -> Self {
        Laws {
            stored,
            first: Clone::clone,
            kind: std::marker::PhantomData,
        }
    }

    fn projected(c: &K::Canonical) -> Map {
        unstamped(object(&C::project(c)))
    }

    fn patch(m: Map) -> Result<K::Patch, TestCaseError> {
        serde_json::from_value(Value::Object(m)).map_err(|e| TestCaseError::fail(e.to_string()))
    }

    /// The stored body of a create of `project(c)`.
    pub fn created(&self, c: &K::Canonical) -> Result<Raw, TestCaseError> {
        let first = Self::projected(&(self.first)(c));
        let mut p = musubi_model::patch::diff(&Map::new(), &first);
        p.insert(STAMP.into(), json!("2026-11-12T10:00:00Z"));
        let raw = C::encode(None, &Self::patch(p)?).map_err(|e| refused("create", &e))?;
        let raw = (self.stored)(raw);
        let rest = musubi_model::patch::diff(&first, &Self::projected(c));
        if rest.is_empty() {
            return Ok(raw);
        }
        C::encode(Some(&raw), &Self::patch(rest)?).map_err(|e| refused("the create's update", &e))
    }

    /// The change from `base` that `raw` reads as, without the stamp.
    fn lifted(base: &K::Canonical, raw: &Raw) -> Result<Map, TestCaseError> {
        let p = C::lift(&C::project(base), raw).map_err(|e| refused("lift", &e))?;
        Ok(unstamped(object(&p)))
    }

    /// `project` is idempotent.
    pub fn idempotent(&self, c: &K::Canonical) -> Result<(), TestCaseError> {
        let once = C::project(c);
        prop_assert_eq!(object(&C::project(&once)), object(&once));
        Ok(())
    }

    /// What `project` keeps of `c`, `encode` writes into a new object, and
    /// an unchanged read of it lifts to no change.
    pub fn create(&self, c: &K::Canonical) -> Result<(), TestCaseError> {
        let raw = self.created(c)?;
        prop_assert_eq!(
            Self::lifted(c, &raw)?,
            Map::new(),
            "the created body reads as project(c)"
        );
        Ok(())
    }

    /// An update from `a` to `b` is written, lifts from `project(a)` to
    /// exactly the change sent, and reads as `project(b)`. Where one write
    /// does not carry all of `b` ([`Laws::first`]), the rest follows as a
    /// second update, under the same law.
    pub fn update(&self, a: &K::Canonical, b: &K::Canonical) -> Result<(), TestCaseError> {
        let mut raw = self.created(a)?;
        let first = (self.first)(b);
        for (from, to) in [(a, &first), (&first, b)] {
            let change = musubi_model::patch::diff(&Self::projected(from), &Self::projected(to));
            if change.is_empty() {
                continue;
            }
            raw = C::encode(Some(&raw), &Self::patch(change.clone())?)
                .map_err(|e| refused("update", &e))?;
            prop_assert_eq!(
                Self::lifted(from, &raw)?,
                change,
                "the update lifts to the change"
            );
            prop_assert_eq!(
                Self::lifted(to, &raw)?,
                Map::new(),
                "the updated body reads as the projection sent"
            );
        }
        Ok(())
    }
}
