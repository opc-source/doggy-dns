#![allow(clippy::disallowed_methods)]

//! Pins the level and fields of middleware and refusal log events.
//!
//! One DEBUG subscriber captures every event so each assertion checks the
//! rendered level, which also proves an event lowered to DEBUG never appears
//! at the default INFO filter.

use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::middleware::logging::LoggingMiddleware;
use doggy_dns_plugin::Middleware;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_testutil::{
    CapturingHandler, MockZoneHandler, authoritative_authority, dns_request,
    dns_request_with_class, test_soa,
};
use hickory_proto::op::{Edns, Message, MessageType, OpCode};
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType, rdata::A};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupRecords, ZoneType};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

const NAME: &str = "www.example.com.";

#[derive(Clone)]
struct SharedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for SharedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_debug_logs() -> (SharedLogs, tracing::subscriber::DefaultGuard) {
    let logs = SharedLogs(Arc::new(std::sync::Mutex::new(Vec::new())));
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

fn positive_chain() -> Arc<AuthorityChain> {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |name, _, _, _| {
        let record = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![record]),
            None,
        )))
    });
    Arc::new(AuthorityChain::new(vec![(
        "test".to_string(),
        authoritative_authority(mock, test_soa("example.com.", 60), 60),
    )]))
}

fn event_line<'a>(text: &'a str, message: &str) -> &'a str {
    text.lines()
        .find(|line| line.contains(message))
        .unwrap_or_else(|| panic!("missing `{message}` in logs: {text}"))
}

#[tokio::test]
async fn middleware_logging_keeps_received_and_completion_at_info() {
    let handler = DoggyDnsHandler::new(
        vec![Arc::new(LoggingMiddleware) as Arc<dyn Middleware>],
        positive_chain(),
        false,
        AnswerRotation::new(false),
    );
    let request = dns_request(1234, NAME, RecordType::A, None);

    let (logs, guard) = capture_debug_logs();
    handler
        .handle_request::<_, TokioTime>(&request, CapturingHandler::new())
        .await;
    drop(guard);

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).expect("log output is UTF-8");
    let received = event_line(&text, "dns query received");
    assert!(received.contains("INFO"), "received level: {received}");
    for field in [
        "request_id=1234",
        "src=127.0.0.1:12345",
        "query_name=www.example.com.",
        "query_type=A",
        "protocol=Udp",
    ] {
        assert!(received.contains(field), "missing `{field}`: {received}");
    }

    let resolved = event_line(&text, "query resolved");
    assert!(resolved.contains("INFO"), "resolved level: {resolved}");

    let completed = event_line(&text, "dns query completed");
    assert!(completed.contains("INFO"), "completion level: {completed}");
    for field in [
        "request_id=1234",
        "query_name=www.example.com.",
        "duration_ms=",
        "response_code=NoError",
        "authority=\"test\"",
        "answers=1",
    ] {
        assert!(completed.contains(field), "missing `{field}`: {completed}");
    }
}

#[tokio::test]
async fn malformed_and_unauthenticated_refusals_log_at_debug() {
    let handler = DoggyDnsHandler::new(
        vec![],
        Arc::new(AuthorityChain::new(vec![])),
        false,
        AnswerRotation::new(false),
    );

    let mut version_one = Edns::new();
    version_one.set_version(1);
    let early = dns_request(1234, NAME, RecordType::A, Some(version_one));
    let unsupported = dns_request_with_class(1234, NAME, RecordType::A, None, DNSClass::CH);
    let header_only = Message::new(1234, MessageType::Query, OpCode::Query)
        .to_vec()
        .expect("encode header-only query");
    let malformed = Request::from_bytes(
        header_only,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 12345)),
        Protocol::Udp,
    )
    .expect("parse header-only request");

    let (logs, guard) = capture_debug_logs();
    for request in [&early, &unsupported, &malformed] {
        handler
            .handle_request::<_, TokioTime>(request, CapturingHandler::new())
            .await;
    }
    drop(guard);

    let text = String::from_utf8(logs.0.lock().unwrap().clone()).expect("log output is UTF-8");
    for message in [
        "request refused before resolution",
        "request refused after middleware",
        "failed to parse request info",
    ] {
        let line = event_line(&text, message);
        assert!(line.contains("DEBUG"), "`{message}` level: {line}");
        assert!(!line.contains("WARN"), "`{message}` still warns: {line}");
    }
}
