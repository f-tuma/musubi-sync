//! Google adapter: Calendar, Tasks and People. `Provider`, `PushSource`,
//! `Codec<Event>`, `Codec<Task>` and `Codec<Contact>`, with `ProviderWrite`
//! and `CodecWrite` for all three kinds.
//!
//! The adapter knows neither the engine nor the storage. Only `musubi-syncd`
//! and tests may depend on this crate.

mod codec;
mod encode;
mod fidelity;
mod people;
mod project;
mod provider;
mod push;
mod tasks;
mod write;

pub use codec::{GoogleCodec, excerpt};
pub use fidelity::fidelity;
pub use people::PeopleCodec;
pub use provider::{GoogleConfig, GoogleProvider};
pub use tasks::TasksCodec;
pub use write::{PEOPLE_MARKER, PeopleTurn, created_key, event_id, exceptions, holds, own_address};
