#![allow(clippy::disallowed_methods)]

//! Weighted answers over a real SQLite file: candidate retention, the
//! name/view/wildcard/CNAME/ANY switch and corrupt-weight validation.

use doggy_dns_basic::AnyPolicy;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::{AuthorityResponse, pick_weighted_index};
use doggy_dns_sql::ZoneSource;
use doggy_dns_sql::snapshot::ZoneSnapshot;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, AAAA, CNAME, MX, NS, TXT};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

#[path = "../common/mod.rs"]
mod common;
use common::suite::build_authority;
use common::*;

mod helpers;
use helpers::*;

mod basic;
mod chain;
mod corrupt;
mod glue;
mod views;
