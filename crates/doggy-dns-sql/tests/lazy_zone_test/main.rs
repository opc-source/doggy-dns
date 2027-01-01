#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::lazy::{LazyZoneConfig, LazyZoneHandler};
use doggy_dns_sql::{LoadMode, LookupResult, SourceHealth, ZoneMetadata, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, NS, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

mod common;
use common::*;

mod cache;
mod deletion_races;
mod explain;
mod generation;
mod lookup;
mod overlay;
mod races;
mod stale;
