//! Acceptance tests of the read path (plan ch. 5, K5) and of the phase 2
//! engine (plan ch. 3.4-3.7, 7, 10; K5): the engine against the SQLite store
//! on a temporary directory and the scripted `FakeProvider`.
//!
//! The cases live in `cases/`; `registry.rs` runs them again as another
//! provider.

#![expect(
    clippy::disallowed_methods,
    reason = "the manual clock stands still in `run_until_idle`, so no job comes due again"
)]

const SECOND: bool = false;

include!("cases/harness.rs");
include!("cases/warnings.rs");
include!("cases/log.rs");
include!("cases/read_path.rs");
include!("cases/k5.rs");
include!("cases/k12.rs");
include!("cases/k3.rs");
include!("cases/k7.rs");
include!("cases/outcome_lost.rs");
include!("cases/storable.rs");
include!("cases/contacts.rs");
include!("cases/f1_stale_page.rs");
include!("cases/f1_versions.rs");
include!("cases/cost.rs");
include!("cases/f1_orders.rs");
include!("cases/k9.rs");
include!("cases/store_errors.rs");
include!("cases/maintain.rs");
include!("cases/s3.rs");
include!("cases/unknown.rs");
include!("cases/projection.rs");
include!("cases/r10.rs");
include!("cases/hand_over.rs");
include!("cases/exceptions_apart.rs");
include!("cases/moves.rs");
include!("cases/redecode_waiting.rs");
include!("cases/whole.rs");
include!("cases/withheld.rs");
