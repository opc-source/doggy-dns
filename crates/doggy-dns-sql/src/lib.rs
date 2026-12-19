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
mod explain;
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

pub use authority::{PreparedViews, SqlAuthority, SqlSnapshot, SqlZoneSnapshot};
pub use backend::Backend;
pub use contract::{LookupResult, ZoneMetadata, ZoneSource};
pub use health::SourceHealth;
pub use stats::{LazyZoneStats, SnapshotZoneStats, ZoneStats};
pub use zone::LoadMode;

tokio::task_local! {
    static ADMIN_REFRESH: ();
}

/// Bypass lazy cache hits only for the in-process resolution being refreshed.
/// Normal requests keep reading the old revision until a replacement succeeds.
pub async fn refresh_lookup<T>(lookup: impl Future<Output = T>) -> T {
    ADMIN_REFRESH.scope((), lookup).await
}

fn refreshing() -> bool {
    ADMIN_REFRESH.try_with(|_| ()).is_ok()
}
