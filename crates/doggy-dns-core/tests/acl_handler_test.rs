#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, resolve_in_process};
use doggy_dns_core::security::Acl;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use doggy_dns_testutil::{CapturingHandler, MockZoneHandler, authoritative_authority, test_soa};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupRecords, ZoneType};
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the middleware calls a request makes, so a test can assert a path
/// skipped the chain.
#[derive(Default)]
struct CountingMiddleware {
    before: AtomicUsize,
    after: AtomicUsize,
}

impl Middleware for CountingMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        self.before.fetch_add(1, Ordering::Relaxed);
        MiddlewareAction::Continue
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, _outcome: &RequestOutcome) {
        self.after.fetch_add(1, Ordering::Relaxed);
    }
}

fn handler_with(
    acl: Arc<Acl>,
    middlewares: Vec<Arc<dyn Middleware>>,
    xdp_enabled: bool,
) -> DoggyDnsHandler {
    let name = Name::from_str("svc.example.").expect("valid name");
    let record = Record::from_rdata(name, 60, RData::A(A(Ipv4Addr::new(192, 0, 2, 10))));
    let authority = MockZoneHandler::new(ZoneType::Primary, "example.", move |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![record.clone()]),
            None,
        )))
    });
    let chain = AuthorityChain::new(vec![(
        "mock".to_string(),
        authoritative_authority(authority, test_soa("example.", 60), 60),
    )]);
    DoggyDnsHandler::with_acl(
        middlewares,
        Arc::new(chain),
        xdp_enabled,
        acl,
        AnswerRotation::new(false),
    )
}

fn handler_with_acl(acl: Arc<Acl>) -> DoggyDnsHandler {
    handler_with(acl, vec![], false)
}

fn allow_only(allow: &[&str]) -> AclConfig {
    AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

fn request_from(src: &str, op: OpCode, edns: Option<Edns>) -> Request {
    let mut message = Message::new(7, MessageType::Query, op);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str("svc.example.").expect("valid name"));
    query.set_query_type(RecordType::A);
    query.set_query_class(DNSClass::IN);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }
    Request::from_bytes(
        message.to_vec().expect("encode request"),
        SocketAddr::new(src.parse().expect("valid source"), 53000),
        Protocol::Udp,
    )
    .expect("parse request")
}

#[tokio::test]
async fn allowed_client_reaches_the_authority() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("10.1.2.3", OpCode::Query, None),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response not captured");
    assert_eq!(message.answers.len(), 1);
}

#[tokio::test]
async fn denied_client_gets_refused() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative);
    assert!(!message.metadata.recursion_available);
    assert!(message.answers.is_empty());
    assert_eq!(acl.status().denied, 1);
    assert_eq!(acl.status().dropped, 0);
}

#[tokio::test]
async fn denied_notify_is_refused_before_notimp() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Notify, None),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}

#[tokio::test]
async fn denied_edns_version_is_refused_before_badvers() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mut edns = Edns::new();
    edns.set_version(1);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, Some(edns)),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}

#[tokio::test]
async fn drop_sends_nothing() {
    let mut config = allow_only(&[]);
    config.action = AclAction::Drop;
    let acl = Acl::new(config).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            mock.clone(),
        )
        .await;

    assert!(mock.message().is_none());
    assert!(mock.bytes().is_empty());
    assert_eq!(acl.status().dropped, 1);
    assert_eq!(acl.status().denied, 0);
}

/// The ACL gate sits ahead of the middleware chain and of `emit`. A denied
/// request therefore never reaches `after_request`, so it produces no
/// `RequestOutcome` — and `emit` is the only place an XDP-cacheable payload is
/// built, which is why a denial can never end up in the fast path. The allowed
/// request in the same test proves the counters are wired: a zero here is the
/// gate, not a broken fixture.
#[tokio::test]
async fn denied_requests_skip_middleware_and_the_xdp_payload() {
    let allowed_acl = Acl::new(allow_only(&["192.0.2.0/24"])).expect("valid ACL");
    let allowed_middleware = Arc::new(CountingMiddleware::default());
    let allowed = handler_with(
        allowed_acl,
        vec![Arc::clone(&allowed_middleware) as Arc<dyn Middleware>],
        true,
    );
    allowed
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            CapturingHandler::new(),
        )
        .await;
    assert_eq!(allowed_middleware.before.load(Ordering::Relaxed), 1);
    assert_eq!(allowed_middleware.after.load(Ordering::Relaxed), 1);

    for action in [AclAction::Refuse, AclAction::Drop] {
        let mut config = allow_only(&[]);
        config.action = action;
        let acl = Acl::new(config).expect("valid ACL");
        let middleware = Arc::new(CountingMiddleware::default());
        // XDP enabled: the denial must still return before the payload builder.
        let handler = handler_with(
            acl,
            vec![Arc::clone(&middleware) as Arc<dyn Middleware>],
            true,
        );
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from("192.0.2.1", OpCode::Query, None),
                mock.clone(),
            )
            .await;

        assert_eq!(
            middleware.before.load(Ordering::Relaxed),
            0,
            "{action:?} must be decided before the middleware chain runs"
        );
        assert_eq!(
            middleware.after.load(Ordering::Relaxed),
            0,
            "{action:?} must not produce a RequestOutcome"
        );
        match action {
            AclAction::Refuse => {
                assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
                let message = mock.message().expect("refusal is answered");
                assert!(message.answers.is_empty());
            }
            AclAction::Drop => assert!(mock.message().is_none()),
        }
    }
}

#[tokio::test]
async fn set_takes_effect_on_the_next_request() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let denied = request_from("192.0.2.1", OpCode::Query, None);

    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));

    acl.set(allow_only(&["192.0.2.0/24"]))
        .expect("valid replacement");

    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
}

/// The `flush_cache` refresh path is internal admin traffic, not a client: a
/// deny-all listener must still let it resolve, and it must not count as a
/// denial.
#[tokio::test]
async fn resolve_in_process_bypasses_the_client_acl() {
    let acl = Acl::new(allow_only(&[])).expect("deny-all ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let name = Name::from_str("svc.example.").expect("valid name");

    let resolution = resolve_in_process(&handler, &name, RecordType::A, None).await;
    assert_eq!(resolution.rcode, ResponseCode::NoError);
    assert_eq!(resolution.answers.len(), 1);
    assert_eq!(
        acl.status().denied,
        0,
        "internal traffic is not a client denial"
    );

    // The same handler still refuses a real client, so the bypass belongs to
    // the internal path and is not a general hole.
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            mock.clone(),
        )
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    assert_eq!(acl.status().denied, 1);
}

#[tokio::test]
async fn reset_restores_the_startup_policy() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let denied = request_from("192.0.2.1", OpCode::Query, None);

    acl.set(allow_only(&["192.0.2.0/24"]))
        .expect("valid replacement");
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));

    acl.reset();
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}
