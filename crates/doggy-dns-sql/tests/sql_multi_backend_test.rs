#![allow(clippy::disallowed_methods)]

//! Backend-parameterized contract tests: the same schema shape and the same
//! answers from every supported database. The harness gives each test its own
//! PostgreSQL schema or MySQL database, so a case runs only with the matching
//! URL set (`DOGGY_TEST_PG_URL` / `DOGGY_TEST_MYSQL_URL`) and a service
//! container reachable at it. The cases themselves live in `common::suite`.

#![cfg(all(feature = "postgres", feature = "mysql"))]
mod common;
use common::backend::BackendDb;
use common::suite::{backend_db, contract_tests};
use common::*;
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::ZoneSource;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_proto::rr::RData;
use hickory_proto::rr::RecordType;
use hickory_proto::rr::rdata::A;
use std::net::Ipv4Addr;
use std::sync::Arc;

contract_tests!(postgres, postgres);
contract_tests!(mysql, mysql);
