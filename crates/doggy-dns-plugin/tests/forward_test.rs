#![allow(clippy::disallowed_methods)]

#[path = "support/upstream.rs"]
mod upstream;
use upstream::{alias_response, spawn_mock_dns_with};

use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{
    LowerName, Name, RData, Record, RecordType,
    rdata::{A, SOA},
};
use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_server::net::{DnsError, NetError};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions, ZoneHandler};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;

#[tokio::test]
async fn forward_has_metrics_label() {
    let authority = ForwardAuthority::forward_new(
        vec!["127.0.0.1:53".parse().expect("valid upstream")],
        128,
        Duration::from_secs(1),
        Duration::from_secs(60),
    )
    .await
    .expect("failed to create ForwardAuthority");

    assert_eq!(authority.metrics_label(), "forward");
}

#[tokio::test]
async fn forward_without_cache_asks_the_configured_upstream_each_time() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let upstream = spawn_mock_dns_with(ResponseCode::NoError, move |reply, query| {
        count.fetch_add(1, Ordering::Relaxed);
        reply.add_answer(Record::from_rdata(
            query.name().clone(),
            60,
            RData::A(A(Ipv4Addr::LOCALHOST)),
        ));
        true
    })
    .await;
    let authority =
        ForwardAuthority::forward_new(vec![upstream], 0, Duration::ZERO, Duration::from_secs(60))
            .await
            .unwrap();
    let name = LowerName::from(Name::from_ascii("www.example.com.").unwrap());
    for expected in 1..=2 {
        let result = authority
            .lookup(&name, RecordType::A, None, LookupOptions::default())
            .await;
        assert!(matches!(result, LookupControlFlow::Break(Ok(_))));
        assert_eq!(calls.load(Ordering::Relaxed), expected);
    }
}

/// Spawn a UDP DNS server that answers every query with `rcode` and,
/// optionally, a single A record.
async fn spawn_mock_dns(rcode: ResponseCode, answer: Option<(Ipv4Addr, u32)>) -> SocketAddr {
    spawn_mock_dns_with(rcode, move |response, query| {
        if let Some((ip, ttl)) = answer {
            response.add_answer(Record::from_rdata(
                query.name().clone(),
                ttl,
                RData::A(A(ip)),
            ));
        }
        true
    })
    .await
}

async fn forward_to(upstream: SocketAddr) -> ForwardAuthority {
    ForwardAuthority::forward_new(
        vec![upstream],
        128,
        Duration::from_secs(1),
        Duration::from_secs(60),
    )
    .await
    .expect("failed to create ForwardAuthority")
}

#[tokio::test]
async fn forward_uses_configured_upstream_port() {
    let upstream = spawn_mock_dns(
        ResponseCode::NoError,
        Some((Ipv4Addr::new(192, 0, 2, 7), 30)),
    )
    .await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("example.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    match result {
        LookupControlFlow::Break(Ok(lookup)) => {
            assert_eq!(lookup.iter().count(), 1);
        }
        _ => panic!("Expected successful lookup through the configured port"),
    }
}

#[tokio::test]
async fn forward_rejects_empty_upstream_list() {
    let result =
        ForwardAuthority::forward_new(vec![], 128, Duration::from_secs(1), Duration::from_secs(60))
            .await;
    assert!(result.is_err(), "an empty upstream list must be rejected");
}

#[tokio::test]
async fn forward_maps_upstream_nxdomain() {
    let upstream = spawn_mock_dns(ResponseCode::NXDomain, None).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        ),
        "upstream NXDOMAIN must stay NXDOMAIN, not become SERVFAIL"
    );
}

#[tokio::test]
async fn forward_never_consults_the_hosts_file() {
    // `localhost.` cannot show this: hickory answers it from RFC 6761 before
    // reading any hosts file. Pick an ordinary hosts entry instead, and let the
    // mock upstream answer it with a different address.
    let Some((host, hosts_ip)) = doggy_dns_testutil::hosts_a_entry() else {
        eprintln!("skipped: /etc/hosts has no non-special IPv4 entry");
        return;
    };
    let upstream_ip = Ipv4Addr::new(192, 0, 2, 99);
    assert_ne!(hosts_ip, upstream_ip);
    let upstream = spawn_mock_dns(ResponseCode::NoError, Some((upstream_ip, 30))).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str(&host).expect("hosts name"));
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Ok(lookup)) = result else {
        panic!("the mock upstream answers `{host}`, got {result}");
    };
    let answers: Vec<_> = lookup.iter().collect();
    assert!(
        answers
            .iter()
            .any(|record| matches!(&record.data, RData::A(address) if address.0 == upstream_ip)),
        "forward must answer from its upstream, not /etc/hosts ({hosts_ip}): {answers:?}"
    );
}

#[tokio::test]
async fn forward_maps_upstream_nodata() {
    let upstream = spawn_mock_dns(ResponseCode::NoError, None).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("no-data.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::AAAA, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::NameExists))
        ),
        "upstream NOERROR/empty must be NODATA"
    );
}

#[tokio::test]
async fn forward_keeps_an_upstream_refused_final() {
    let upstream = spawn_mock_dns(ResponseCode::Refused, None).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("denied.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::Refused)))
        ),
        "a non-negative upstream code must stay final, got {result}"
    );
}

#[tokio::test]
async fn forward_maps_upstream_servfail() {
    let upstream = spawn_mock_dns(ResponseCode::ServFail, None).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("broken.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "upstream SERVFAIL must stay SERVFAIL"
    );
}

#[tokio::test]
async fn forward_transport_failure_is_a_provisional_servfail() {
    // A port that was briefly bound and released is closed, so the datagram is
    // refused. The short timeout keeps the test quick; the assertion pins that
    // a transport failure behaves like an upstream SERVFAIL: provisional, so a
    // later authority may still answer.
    let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("failed to bind probe socket");
    let closed_port = probe
        .local_addr()
        .expect("failed to read probe addr")
        .port();
    drop(probe);

    let authority = short_timeout_forward(closed_port);

    let name = LowerName::from(Name::from_str("unreachable.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "a transport failure must be provisional SERVFAIL, got {result}"
    );
}

/// Names whose labels carry an interior underscore must still be forwarded.
///
/// The Nacos default group (`DEFAULT_GROUP`) makes such names normal traffic,
/// and the wire parser accepts them, but the resolver's `&str` entry point
/// runs IDNA/STD3 validation, which only tolerates a leading underscore (the
/// SRV convention). Forwarding has to hand the already-parsed `Name` to the
/// resolver, or a name the upstream could answer becomes a local SERVFAIL.
#[tokio::test]
async fn forward_forwards_names_with_underscore_labels() {
    let upstream = spawn_mock_dns(
        ResponseCode::NoError,
        Some((Ipv4Addr::new(198, 51, 100, 9), 30)),
    )
    .await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(
        Name::from_str("web-app.DEFAULT_GROUP.public.nacos.local.")
            .expect("failed to parse underscore query name"),
    );
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    let answers = match result {
        LookupControlFlow::Break(Ok(lookup)) => lookup.iter().count(),
        _ => 0,
    };
    assert_eq!(
        answers, 1,
        "an underscore label must be forwarded, not failed locally"
    );
}

/// Spawn a UDP DNS server that answers every query with `rcode` and an
/// authoritative-section SOA (owner `zone`, record TTL `soa_ttl`, RDATA
/// MINIMUM `soa_minimum`).
async fn spawn_mock_dns_soa(
    rcode: ResponseCode,
    zone: &str,
    soa_ttl: u32,
    soa_minimum: u32,
) -> SocketAddr {
    let zone_name = Name::from_str(zone).expect("valid mock zone");
    spawn_mock_dns_with(rcode, move |response, _| {
        response.metadata.authoritative = true;
        response.add_authority(Record::from_rdata(
            zone_name.clone(),
            soa_ttl,
            RData::SOA(SOA::new(
                zone_name.clone(),
                Name::from_str("admin.test.").expect("valid admin name"),
                1,
                3600,
                600,
                86400,
                soa_minimum,
            )),
        ));
        true
    })
    .await
}

#[tokio::test]
async fn forward_negative_soa_is_carried_out_clamped() {
    // Upstream says "negative for an hour"; forward_to caps the plugin at 60s.
    let upstream = spawn_mock_dns_soa(ResponseCode::NXDomain, "test.", 3600, 3600).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
        DnsError::NoRecordsFound(no_records),
    )))) = result
    else {
        panic!("a negative answer with an upstream SOA must carry it out: {result}");
    };
    assert_eq!(no_records.response_code, ResponseCode::NXDomain);
    assert_eq!(no_records.negative_ttl, Some(60));
    let soa = no_records.soa.expect("SOA must ride along");
    assert_eq!(soa.ttl, 60, "record TTL must be clamped to max_ttl");
    assert_eq!(soa.data.minimum, 60, "RDATA MINIMUM must be clamped too");
}

#[tokio::test]
async fn forward_nodata_soa_is_clamped_the_same_way() {
    let upstream = spawn_mock_dns_soa(ResponseCode::NoError, "test.", 3600, 3600).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("no-data.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::AAAA, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
        DnsError::NoRecordsFound(no_records),
    )))) = result
    else {
        panic!("NODATA with an upstream SOA must carry it out: {result}");
    };
    assert_eq!(no_records.response_code, ResponseCode::NoError);
    assert_eq!(no_records.negative_ttl, Some(60));
}

fn short_timeout_forward(port: u16) -> ForwardAuthority {
    let mut server = NameServerConfig::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    server
        .connections
        .first_mut()
        .expect("udp nameserver has a connection")
        .port = port;
    let mut builder = Resolver::builder_with_config(
        ResolverConfig::from_name_servers(vec![server]),
        TokioRuntimeProvider::default(),
    );
    let options = builder.options_mut();
    options.timeout = Duration::from_millis(250);
    options.attempts = 1;
    ForwardAuthority::forward_from_resolver(
        builder.build().expect("failed to build test resolver"),
        1,
        Duration::from_secs(60),
    )
}

#[tokio::test]
async fn forward_uses_resolver_negatives_without_probing_aliases() {
    for code in [ResponseCode::NXDomain, ResponseCode::NoError] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let upstream = spawn_mock_dns_with(ResponseCode::NoError, move |reply, q| {
            count.fetch_add(1, Ordering::Relaxed);
            if q.query_type() != RecordType::A {
                reply.metadata.response_code = ResponseCode::ServFail;
                return true;
            }
            alias_response(reply, q, 2);
            if reply.answers.is_empty() {
                reply.metadata.response_code = code;
            }
            true
        })
        .await;
        let auth = forward_to(upstream).await;
        let name = LowerName::from(Name::from_ascii("n0.example.com.").unwrap());
        for _ in 0..2 {
            let result = auth
                .lookup(&name, RecordType::A, None, LookupOptions::default())
                .await;
            let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
                DnsError::NoRecordsFound(negative),
            )))) = result
            else {
                panic!("expected resolver negative: {result}");
            };
            assert_eq!(negative.response_code, code);
            assert_eq!(negative.soa.unwrap().ttl, 60);
            // Hickory resolves n0, n1 and n2 once. No extra CNAME queries.
            assert_eq!(calls.load(Ordering::Relaxed), 3);
        }
    }
}

#[tokio::test]
async fn forward_preserves_inline_positive_and_explicit_cname() {
    use hickory_server::zone_handler::AuthLookup;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let upstream = spawn_mock_dns_with(ResponseCode::NoError, move |reply, q| {
        count.fetch_add(1, Ordering::Relaxed);
        alias_response(reply, q, 1);
        if q.query_type() == RecordType::A {
            reply.add_answer(Record::from_rdata(
                Name::from_ascii("n1.example.com.").unwrap(),
                30,
                RData::A(A(Ipv4Addr::LOCALHOST)),
            ));
        }
        true
    })
    .await;
    let auth = forward_to(upstream).await;
    let name = LowerName::from(Name::from_ascii("n0.example.com.").unwrap());
    for ty in [RecordType::A, RecordType::CNAME] {
        let result = auth.lookup(&name, ty, None, LookupOptions::default()).await;
        let LookupControlFlow::Break(Ok(AuthLookup::Resolved(lookup))) = result else {
            panic!("expected resolver answer: {result}");
        };
        assert_eq!(lookup.answers()[0].record_type(), RecordType::CNAME);
        assert_eq!(
            lookup.answers().len(),
            if ty == RecordType::A { 2 } else { 1 }
        );
        assert_eq!(lookup.answers().last().unwrap().record_type(), ty);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn bare_nodata_never_probes_for_a_cname() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let addr = spawn_mock_dns_with(ResponseCode::NoError, move |_, _| {
        count.fetch_add(1, Ordering::Relaxed);
        true
    })
    .await;
    let auth = forward_to(addr).await;
    let name = LowerName::from(Name::from_ascii("empty.example.com.").unwrap());
    for expected in 1..=2 {
        let result = auth
            .lookup(&name, RecordType::A, None, LookupOptions::default())
            .await;
        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::NameExists))
        ));
        assert_eq!(calls.load(Ordering::Relaxed), expected);
    }
}
