#![allow(clippy::disallowed_methods)]

#[path = "../common/mod.rs"]
mod common;

use common::dns_request;
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::test_support::TestCatalog;
use doggy_dns_nacos::watcher::CachedInstance;
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::zone_scope::ZoneSet;
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome, RrlCategory, XdpAdmission};
use doggy_dns_testutil::{
    CapturingHandler, MockZoneHandler, authoritative_authority, dns_request_with_class,
    dns_request_with_opcode, external_authority, external_negative_soa, test_soa,
};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
use hickory_proto::rr::rdata::{A, AAAA, CNAME, MX, NS, TSIG};
use hickory_proto::rr::{DNSClass, LowerName, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, RequestHandler, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneType,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod helpers;
use helpers::*;

mod admission;
mod chain;
mod edns;
mod negative;
mod response;
mod rotation;
mod sections;
