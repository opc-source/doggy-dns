use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{
    Name, RData, Record,
    rdata::{CNAME, SOA},
};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;

/// Spawn a UDP DNS server that answers every query with `rcode`, with
/// `decorate` applied to the response before encoding. Return false to drop a query.
pub async fn spawn_mock_dns_with(
    rcode: ResponseCode,
    decorate: impl Fn(&mut Message, &Query) -> bool + Send + 'static,
) -> SocketAddr {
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
            if !decorate(&mut response, &query) {
                continue;
            }
            response.add_query(query);

            let bytes = response.to_vec().expect("failed to encode mock response");
            let _ = socket.send_to(&bytes, src).await;
        }
    });

    addr
}

/// Return one alias per A lookup, then a terminal NXDOMAIN with SOA.
pub fn alias_response(response: &mut Message, query: &Query, hops: usize) {
    let name = |i| Name::from_ascii(format!("n{i}.example.com.")).unwrap();
    if let Some(i) = (0..hops).find(|&i| query.name() == &name(i)) {
        response.add_answer(Record::from_rdata(
            name(i),
            300,
            RData::CNAME(CNAME(name(i + 1))),
        ));
        return;
    }
    response.metadata.response_code = ResponseCode::NXDomain;
    let zone = Name::from_ascii("example.com.").unwrap();
    response.add_authority(Record::from_rdata(
        zone.clone(),
        300,
        RData::SOA(SOA::new(zone.clone(), zone, 1, 60, 60, 600, 300)),
    ));
}
