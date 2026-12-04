//! SQL-backed DNS zones (Phase 3). Each zone's mode — authoritative owner or
//! overlay — is its own `zones.authoritative` column. The lazy single-zone
//! handler and its `ZoneSource` contract live here so `doggy-dns-plugin` stays
//! free of a direct runtime dependency.

pub mod authority;
pub mod lazy;
pub mod rdata;
pub mod source;

pub use authority::{SqlAuthority, SqlSnapshot, SqlZoneSnapshot};
pub use lazy::LazyZoneStats;
