//! SQL-backed DNS zones. Each zone's mode — authoritative owner or overlay — is
//! its own `zones.authoritative` column, and `zones.load_mode` selects a lazy
//! handler (reading the database on a cache miss) or an in-memory snapshot (the
//! database is read only at load/refresh). The backend — SQLite, PostgreSQL or
//! MySQL — is picked per plugin from the `database_url` scheme. The source
//! contract lives here so `doggy-dns-plugin` stays free of a direct runtime
//! dependency.

pub mod authority;
mod backend;
mod contract;
pub mod error;
mod health;
pub mod lazy;
pub(crate) mod limits;
pub(crate) mod query;
pub mod rdata;
pub mod snapshot;
pub mod source;
pub(crate) mod stats;
pub(crate) mod store;
pub(crate) mod zone;

pub use authority::{SqlAuthority, SqlSnapshot, SqlZoneSnapshot};
pub use backend::Backend;
pub use contract::{LookupResult, ZoneMetadata, ZoneSource};
pub use health::SourceHealth;
pub use stats::{LazyZoneStats, SnapshotZoneStats, ZoneStats};
pub use zone::LoadMode;
