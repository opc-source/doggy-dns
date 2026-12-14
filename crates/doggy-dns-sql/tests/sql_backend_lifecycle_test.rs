#![allow(clippy::disallowed_methods)]

//! Backend-parameterized lifecycle tests: what a zone writer's commit does to
//! an authority that is already running. The harness gives each test its own
//! PostgreSQL schema or MySQL database, so a case runs only with the matching
//! URL set (`DOGGY_TEST_PG_URL` / `DOGGY_TEST_MYSQL_URL`) and a service
//! container reachable at it. The cases themselves live in `common::suite`.

mod common;
use common::backend::BackendDb;
use common::suite::{
    answer_ip, backend_db, build_authority, build_unfiltered_authority, lifecycle_tests,
};
use common::*;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::LoadMode;
use hickory_proto::rr::RecordType;
use std::net::Ipv4Addr;

lifecycle_tests!(postgres, postgres);
lifecycle_tests!(mysql, mysql);
