//! The read path cases of `read_path.rs` again, as a second provider with a
//! different `ProviderId` and descriptor (plan K5, registry): the engine
//! looks providers up by id and never branches on it.

#![expect(
    clippy::disallowed_methods,
    reason = "the manual clock stands still in `run_until_idle`, so no job comes due again"
)]

const SECOND: bool = true;

include!("cases/harness.rs");
include!("cases/warnings.rs");
include!("cases/log.rs");
include!("cases/read_path.rs");
include!("cases/k5.rs");
include!("cases/k12.rs");
include!("cases/k3.rs");
include!("cases/k7.rs");
include!("cases/storable.rs");
include!("cases/contacts.rs");
include!("cases/f1_stale_page.rs");
include!("cases/f1_versions.rs");
include!("cases/cost.rs");
include!("cases/k9.rs");
include!("cases/store_errors.rs");
include!("cases/maintain.rs");
include!("cases/s3.rs");
include!("cases/unknown.rs");
include!("cases/projection.rs");
include!("cases/whole.rs");
include!("cases/withheld.rs");
