#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::builtin::native::NativeAuthority;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions, ZoneHandler};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;
use tokio::net::UdpSocket;

#[tokio::test]
async fn native_has_metrics_label() {
    let authority = NativeAuthority::new(256, Duration::from_secs(10), Duration::from_secs(300))
        .await
        .expect("failed to create NativeAuthority");

    assert_eq!(authority.metrics_label(), "native");
}

#[tokio::test]
async fn native_resolves_known_domain() {
    let authority = NativeAuthority::new(256, Duration::from_secs(10), Duration::from_secs(300))
        .await
        .expect("failed to create NativeAuthority");

    let name = LowerName::from(Name::from_str("www.google.com.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    match result {
        LookupControlFlow::Break(Ok(_)) => {
            // Success
        }
        _ => panic!("Expected successful lookup, got non-success result"),
    }
}

#[tokio::test]
async fn native_answers_from_the_hosts_file() {
    // Pick an ordinary entry: `.localhost.` is answered by hickory before the
    // file is read, so it cannot prove that native consults it.
    let Some((host, hosts_ip)) = doggy_dns_testutil::hosts_a_entry() else {
        eprintln!("skipped: /etc/hosts has no non-special IPv4 entry");
        return;
    };
    let authority = NativeAuthority::new(256, Duration::from_secs(10), Duration::from_secs(300))
        .await
        .expect("failed to create NativeAuthority");

    let name = LowerName::from(Name::from_str(&host).expect("hosts name"));
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Ok(lookup)) = result else {
        panic!("the hosts file must answer `{host}`, got {result}");
    };
    let answers: Vec<_> = lookup.iter().collect();
    assert!(
        answers
            .iter()
            .any(|record| matches!(&record.data, RData::A(address) if address.0 == hosts_ip)),
        "the hosts answer `{hosts_ip}` is missing: {answers:?}"
    );
}

#[tokio::test]
async fn native_transport_failure_answers_servfail_instead_of_skipping() {
    // A port that was briefly bound and released is closed, so the datagram is
    // refused. Before the fix this path returned `Skip`, so an all-skipped
    // chain turned a resolver outage into an authoritative NXDOMAIN.
    let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("failed to bind probe socket");
    let closed_port = probe
        .local_addr()
        .expect("failed to read probe addr")
        .port();
    drop(probe);

    let authority = native_to(SocketAddr::from((Ipv4Addr::LOCALHOST, closed_port))).await;

    let name = LowerName::from(Name::from_str("unreachable.example.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "a resolver transport error must answer SERVFAIL, not fall through"
    );
}

/// Spawn a UDP DNS server that answers every query with `rcode` and no records.
async fn spawn_mock_dns(rcode: ResponseCode) -> SocketAddr {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("failed to bind mock DNS socket");
    let addr = socket.local_addr().expect("failed to read mock DNS addr");

    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, src)) = socket.recv_from(&mut buf).await else {
                break;
            };
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };

            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = request.metadata.recursion_desired;
            response.metadata.recursion_available = true;
            response.metadata.response_code = rcode;
            response.add_query(query);

            let bytes = response.to_vec().expect("failed to encode mock response");
            let _ = socket.send_to(&bytes, src).await;
        }
    });

    addr
}

async fn native_to(upstream: SocketAddr) -> NativeAuthority {
    let mut server = NameServerConfig::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    server
        .connections
        .first_mut()
        .expect("udp nameserver has a connection")
        .port = upstream.port();
    let mut builder = Resolver::builder_with_config(
        ResolverConfig::from_name_servers(vec![server]),
        TokioRuntimeProvider::default(),
    );
    let options = builder.options_mut();
    options.timeout = Duration::from_millis(250);
    options.attempts = 1;
    NativeAuthority::from_resolver(builder.build().expect("failed to build test resolver"))
}

#[tokio::test]
async fn native_reports_nxdomain() {
    let upstream = spawn_mock_dns(ResponseCode::NXDomain).await;
    let authority = native_to(upstream).await;

    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        ),
        "native must report the upstream NXDOMAIN as a break, got {result}"
    );
}

#[tokio::test]
async fn native_reports_nodata() {
    let upstream = spawn_mock_dns(ResponseCode::NoError).await;
    let authority = native_to(upstream).await;

    let name = LowerName::from(Name::from_str("no-data.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::AAAA, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::NameExists))
        ),
        "native must report the upstream NODATA as a break, got {result}"
    );
}
