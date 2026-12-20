#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::CachePurge;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_plugin::builtin::native::NativeAuthority;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType, rdata::A};
use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions, ZoneHandler};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;

/// Mock upstream that answers every A query and counts the requests it saw.
async fn spawn_counting_mock() -> (SocketAddr, Arc<AtomicUsize>) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = socket.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = true;
            response.metadata.recursion_available = true;
            response.metadata.response_code = ResponseCode::NoError;
            response.add_query(query.clone());
            response.add_answer(Record::from_rdata(
                query.name().clone(),
                30,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
            ));
            let _ = socket
                .send_to(&response.to_vec().expect("encode"), src)
                .await;
        }
    });
    (addr, hits)
}

async fn build_authority(upstream: SocketAddr) -> ForwardAuthority {
    ForwardAuthority::forward_new(
        vec![upstream],
        128,
        Duration::from_secs(30),
        Duration::from_secs(60),
    )
    .await
    .expect("forward authority")
}

/// A native authority whose resolver points at the mock instead of the OS
/// configuration, so the purge behaves the same on both implementations.
async fn build_native_authority(upstream: SocketAddr) -> NativeAuthority {
    let mut server = NameServerConfig::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    server
        .connections
        .first_mut()
        .expect("udp nameserver has a connection")
        .port = upstream.port();
    let resolver = Resolver::builder_with_config(
        ResolverConfig::from_name_servers(vec![server]),
        TokioRuntimeProvider::default(),
    )
    .build()
    .expect("failed to build test resolver");
    NativeAuthority::native_from_resolver(resolver)
}

async fn lookup_a<H: ZoneHandler>(authority: &H) -> usize {
    let name = LowerName::from(Name::from_str("cache.test.").expect("name"));
    match authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await
    {
        LookupControlFlow::Break(Ok(lookup)) => lookup.iter().count(),
        other => panic!("expected a resolved forward lookup, got {other}"),
    }
}

#[tokio::test]
async fn clear_name_forces_a_refetch_for_that_type_only() {
    let (upstream, hits) = spawn_counting_mock().await;
    let authority = build_authority(upstream).await;
    let name = Name::from_str("cache.test.").expect("name");

    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "second lookup served from cache"
    );

    authority.clear_name(&name, &[RecordType::A]);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "A refetched after clear_name"
    );

    authority.clear_name(&name, &[RecordType::AAAA]);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "unrequested type stays cached"
    );

    authority.clear_all();
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 3, "clear_all drops everything");
}

#[tokio::test]
async fn native_clear_name_and_clear_all_drop_cached_answers() {
    let (upstream, hits) = spawn_counting_mock().await;
    let authority = build_native_authority(upstream).await;
    let name = Name::from_str("cache.test.").expect("name");

    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "second lookup served from cache"
    );

    authority.clear_name(&name, &[RecordType::A]);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "A refetched after clear_name"
    );

    authority.clear_all();
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 3, "clear_all drops everything");
}
