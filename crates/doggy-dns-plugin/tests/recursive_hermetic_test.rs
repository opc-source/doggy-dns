#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

//! Hermetic end-to-end check for the built-in recursive resolver.
//!
//! A mock root/test/example hierarchy answers on loopback port 53, so the real
//! hickory recursor walks a delegation (`test.` -> `example.test.`) without
//! leaving the host. The recursor assumes port 53 for every root and learned
//! name server, so the test needs root or CAP_NET_BIND_SERVICE:
//!
//! ```text
//! sudo env "PATH=$PATH" cargo test -p doggy-dns-plugin --features recursor \
//!   --test recursive_hermetic_test -- --ignored --nocapture
//! ```
//!
//! The live-root case stays in `tests/recursive_e2e_test.rs` and runs on the
//! scheduled workflow instead of gating pull requests.

use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursiveAuthority, RecursiveLookup, recursor_options,
};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::{A, NS, SOA};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::recursor::{Recursor, RecursorError};
use hickory_server::net::{DnsError, NetError};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, ZoneHandler,
};
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

const TTL: u32 = 3600;
const ANSWER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
const ROOT_HINTS: &str = ". 3600000 IN NS a.root.test.\na.root.test. 3600000 IN A 127.0.0.1\n";

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn name(text: &str) -> Name {
    Name::from_str(text).expect("valid test name")
}

/// One server plays the root, the `test.` parent, and the `example.test.`
/// authority, delegating by question name. It binds the privileged port the
/// recursor hardcodes, so the test itself is `#[ignore]`d.
async fn spawn_mock_hierarchy() -> AbortOnDrop {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 53))
        .await
        .expect("bind mock DNS on 127.0.0.1:53 (needs root or CAP_NET_BIND_SERVICE)");
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((len, src)) = socket.recv_from(&mut buf).await else {
                break;
            };
            let Ok(request) = Message::from_vec(&buf[..len]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };
            let response = answer(&request, &query);
            if let Ok(bytes) = response.to_vec() {
                let _ = socket.send_to(&bytes, src).await;
            }
        }
    });
    AbortOnDrop(task)
}

fn base_response(request: &Message, query: &Query) -> Message {
    let mut response = Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
    response.metadata.recursion_desired = request.metadata.recursion_desired;
    response.add_query(query.clone());
    response
}

fn soa_record() -> Record {
    Record::from_rdata(
        name("example.test."),
        TTL,
        RData::SOA(SOA::new(
            name("ns.example.test."),
            name("hostmaster.example.test."),
            1,
            3600,
            600,
            86400,
            TTL,
        )),
    )
}

fn referral(response: &mut Message, zone: &str, ns: &str) {
    response.add_authority(Record::from_rdata(name(zone), TTL, RData::NS(NS(name(ns)))));
    response.add_additional(Record::from_rdata(
        name(ns),
        TTL,
        RData::A(A(Ipv4Addr::LOCALHOST)),
    ));
}

fn answer(request: &Message, query: &Query) -> Message {
    let mut response = base_response(request, query);
    let qname = query.name().clone();
    let qtype = query.query_type();
    let question = qname.to_string().to_ascii_lowercase();
    match question.as_str() {
        "." if qtype == RecordType::NS => {
            response.metadata.authoritative = true;
            response.add_answer(Record::from_rdata(
                qname,
                TTL,
                RData::NS(NS(name("a.root.test."))),
            ));
            response.add_additional(Record::from_rdata(
                name("a.root.test."),
                TTL,
                RData::A(A(Ipv4Addr::LOCALHOST)),
            ));
        }
        "test." if qtype == RecordType::NS => referral(&mut response, "test.", "ns.test."),
        "example.test." if qtype == RecordType::NS => {
            referral(&mut response, "example.test.", "ns.example.test.");
        }
        "www.example.test." if qtype == RecordType::A => {
            response.metadata.authoritative = true;
            response.add_answer(Record::from_rdata(qname, TTL, RData::A(A(ANSWER))));
            response.add_authority(soa_record());
        }
        "missing.example.test." => {
            response.metadata.authoritative = true;
            response.metadata.response_code = ResponseCode::NXDomain;
            response.add_authority(soa_record());
        }
        "nodata.example.test." => {
            response.metadata.authoritative = true;
            response.add_authority(soa_record());
        }
        _ if question.ends_with(".example.test.") && qtype == RecordType::NS => {
            response.metadata.authoritative = true;
            response.add_authority(soa_record());
        }
        _ => {
            response.metadata.authoritative = true;
            response.metadata.response_code = ResponseCode::NXDomain;
            response.add_authority(soa_record());
        }
    }
    response
}

async fn authority() -> Arc<RecursiveAuthority> {
    let mut options = recursor_options(64, Duration::from_secs(1), Duration::from_secs(300), false);
    // Production filters loopback glue by default; the hermetic hierarchy
    // lives on loopback, so only the server filter differs from `new()`.
    options.deny_server.clear();
    let recursor = Recursor::with_options(
        &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        options,
        TokioRuntimeProvider::default(),
    )
    .expect("recursor builds against the loopback root");
    let lookup: Arc<dyn RecursiveLookup> = Arc::new(recursor);
    RecursiveAuthority::from_parts(
        lookup,
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        16,
        Duration::from_secs(300),
        Duration::from_secs(10),
    )
}

async fn lookup(
    handler: &RecursiveAuthority,
    qname: &str,
    rtype: RecordType,
) -> LookupControlFlow<AuthLookup> {
    handler
        .lookup(&name(qname).into(), rtype, None, LookupOptions::default())
        .await
}

#[tokio::test]
#[ignore = "binds 127.0.0.1:53 (needs root or CAP_NET_BIND_SERVICE)"]
async fn resolves_positive_and_negative_answers_hermetically() {
    let _server = spawn_mock_hierarchy().await;
    let handler = authority().await;

    match lookup(&handler, "www.example.test.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthLookup::Response(message))) => {
            assert_eq!(message.metadata.response_code, ResponseCode::NoError);
            let a = message
                .answers
                .iter()
                .find_map(|record| match &record.data {
                    RData::A(A(ip)) => Some(*ip),
                    _ => None,
                })
                .expect("A answer");
            assert_eq!(a, ANSWER);
        }
        _ => panic!("expected a positive recursive answer"),
    }

    match lookup(&handler, "missing.example.test.", RecordType::A).await {
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        )))) => {
            assert_eq!(no_records.response_code, ResponseCode::NXDomain);
            assert_eq!(no_records.negative_ttl, Some(300));
            let soa = no_records.soa.expect("NXDOMAIN carries the zone SOA");
            assert_eq!(soa.ttl, 300);
            assert_eq!(soa.data.minimum, 300);
        }
        _ => panic!("expected a SOA-bearing NXDOMAIN"),
    }

    match lookup(&handler, "nodata.example.test.", RecordType::A).await {
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        )))) => {
            assert_eq!(no_records.response_code, ResponseCode::NoError);
            assert!(no_records.soa.is_some());
        }
        _ => panic!("expected a SOA-bearing NODATA"),
    }
}

#[test]
fn root_hints_fixture_parses_into_the_loopback_root() {
    let path = std::env::temp_dir().join(format!(
        "doggy-recursive-hermetic-hints-{}.txt",
        std::process::id()
    ));
    std::fs::write(&path, ROOT_HINTS).expect("write root hints");
    let roots = doggy_dns_plugin::builtin::recursive::roots::parse_roots(&path)
        .expect("parse hermetic root hints");
    let _ = std::fs::remove_file(&path);
    assert_eq!(roots, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
}
