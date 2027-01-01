#![allow(clippy::disallowed_methods)]

//! `SqlAuthority` over a real SQLite file: suffix dispatch, cache purge,
//! metadata refresh and the `data_version` task's lifetime.

use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::explain::ExplainDetail;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use doggy_dns_sql::{LazyZoneStats, LoadMode, SnapshotZoneStats, SourceHealth, ZoneStats};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, NS};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[path = "../common/mod.rs"]
mod common;
use common::*;

mod helpers;
use helpers::*;

mod answers_negative;
mod budgets;
mod explain;
mod lifecycle;
mod purge;
mod refresh_metadata;
mod routing;
mod snapshots;
mod startup_metadata;
