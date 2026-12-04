#![allow(clippy::disallowed_methods)]

//! Socket-level EDNS checks: the handler harness serializes with its own
//! encoder, so only a real UDP round trip proves hickory applies the echoed
//! payload size to the response.

use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_testutil::{MockZoneHandler, authoritative_authority, dns_request, test_soa};
use hickory_proto::op::{Edns, Message, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_server::Server;
use hickory_server::server::Request;
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupRecords, ZoneType};
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

fn handler_with_40_answers() -> DoggyDnsHandler {
    let name = Name::from_str("many.example.").expect("valid name");
    let records: Vec<Record> = (0..40)
        .map(|i| Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, i)))))
        .collect();
    let authority = MockZoneHandler::new(ZoneType::Primary, "example.", move |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(records.clone()),
            None,
        )))
    });
    let chain = AuthorityChain::new(vec![(
        "mock".to_string(),
        authoritative_authority(authority, test_soa("example.", 60), 60),
    )]);
    DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false))
}

async fn ask(server: SocketAddr, request: &Request) -> Message {
    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client bind");
    client
        .send_to(request.as_slice(), server)
        .await
        .expect("send query");
    let mut buf = [0u8; 4096];
    let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
        .await
        .expect("server response timed out")
        .expect("receive response");
    Message::from_vec(&buf[..len]).expect("response parses")
}

#[tokio::test]
async fn edns_negotiates_a_larger_udp_payload() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("server bind");
    let addr = socket.local_addr().expect("local addr");
    let mut server = Server::new(handler_with_40_answers());
    server.register_socket(socket);
    let service = tokio::spawn(async move { server.block_until_done().await });

    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    let edns_request = dns_request(1234, "many.example.", RecordType::A, Some(edns));
    let response = ask(addr, &edns_request).await;
    assert_eq!(response.metadata.response_code, ResponseCode::NoError);
    assert!(response.edns.is_some(), "EDNS responses carry OPT");
    assert!(
        !response.metadata.truncation,
        "a 1232-byte payload must fit all 40 A records"
    );
    assert_eq!(response.answers.len(), 40);

    let plain_request = dns_request(1234, "many.example.", RecordType::A, None);
    let response = ask(addr, &plain_request).await;
    assert!(
        response.metadata.truncation,
        "a plain query stays capped at 512 bytes"
    );
    assert!(response.answers.len() < 40);
    assert!(response.edns.is_none());

    service.abort();
}
