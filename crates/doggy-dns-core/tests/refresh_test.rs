#![allow(clippy::disallowed_methods)]

use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, SharedHandler, resolve_in_process};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{
    Name, RData, Record, RecordType,
    rdata::{A, NS},
};
use hickory_server::server::RequestHandler;
use hickory_server::zone_handler::ZoneHandler;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;

async fn spawn_mock(rcode: ResponseCode, answer: bool) -> (SocketAddr, Arc<AtomicUsize>) {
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
            response.metadata.recursion_available = true;
            response.metadata.response_code = rcode;
            response.add_query(query.clone());
            if rcode == ResponseCode::NoError && answer {
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 9))),
                ));
            } else if rcode == ResponseCode::NoError {
                // An authority record proves the resolution counts the answer
                // section only.
                response.add_authority(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::NS(NS(query.name().clone())),
                ));
            }
            let _ = socket
                .send_to(&response.to_vec().expect("encode"), src)
                .await;
        }
    });
    (addr, hits)
}

async fn handler_with(upstream: SocketAddr) -> Arc<DoggyDnsHandler> {
    let forward = ForwardAuthority::new(
        vec![upstream],
        128,
        Duration::from_secs(30),
        Duration::from_secs(60),
    )
    .await
    .expect("forward authority");
    let handler: Arc<dyn ZoneHandler> = Arc::new(forward);
    let chain = AuthorityChain::new(vec![("forward".to_string(), handler)]);
    Arc::new(DoggyDnsHandler::new(
        Vec::new(),
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    ))
}

#[tokio::test]
async fn resolve_in_process_reports_the_answers() {
    let (upstream, hits) = spawn_mock(ResponseCode::NoError, true).await;
    let handler = handler_with(upstream).await;
    let name = Name::from_str("refresh.test.").expect("name");

    let resolution = resolve_in_process(&handler, &name, RecordType::A).await;
    assert_eq!(resolution.rcode, ResponseCode::NoError);
    assert_eq!(resolution.status(), "NOERROR");
    assert_eq!(resolution.answers.len(), 1);
    let record = &resolution.answers[0];
    assert_eq!(record.name.to_string(), "refresh.test.");
    assert_eq!(record.record_type(), RecordType::A);
    assert_eq!(record.ttl, 30);
    assert_eq!(record.data.to_string(), "192.0.2.9");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The resolver cache serves the second call; refresh itself is the caller's
    // purge, which this unit does not perform.
    let resolution = resolve_in_process(&handler, &name, RecordType::A).await;
    assert_eq!(resolution.rcode, ResponseCode::NoError);
    assert_eq!(resolution.answers.len(), 1);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resolve_in_process_reports_nodata() {
    let (upstream, _hits) = spawn_mock(ResponseCode::NoError, false).await;
    let handler = handler_with(upstream).await;
    let name = Name::from_str("empty.test.").expect("name");
    let resolution = resolve_in_process(&handler, &name, RecordType::A).await;
    assert_eq!(resolution.rcode, ResponseCode::NoError);
    assert!(resolution.answers.is_empty());
    assert_eq!(resolution.status(), "NODATA");
}

#[tokio::test]
async fn resolve_in_process_reports_servfail() {
    let (upstream, _hits) = spawn_mock(ResponseCode::ServFail, false).await;
    let handler = handler_with(upstream).await;
    let name = Name::from_str("broken.test.").expect("name");
    let resolution = resolve_in_process(&handler, &name, RecordType::A).await;
    assert_eq!(resolution.rcode, ResponseCode::ServFail);
    assert!(resolution.answers.is_empty());
    assert_eq!(resolution.status(), "SERVFAIL");
}

#[test]
fn shared_handler_implements_request_handler() {
    fn assert_handler<H: RequestHandler>(_: &H) {}
    let handler = Arc::new(DoggyDnsHandler::new(
        Vec::new(),
        Arc::new(AuthorityChain::new(Vec::new())),
        false,
        AnswerRotation::new(false),
    ));
    // The orphan rule forbids `impl RequestHandler for Arc<DoggyDnsHandler>`
    // here, so the shared handle reaches the server through a local newtype.
    assert_handler(&SharedHandler::new(handler));
}
