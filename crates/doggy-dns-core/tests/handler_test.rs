#![allow(clippy::disallowed_methods)]

mod common;

use common::dns_request;
use dashmap::DashMap;
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::watcher::CachedInstance;
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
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

// --- Helpers ---

fn make_dns_request(domain: &str, rtype: RecordType) -> Request {
    dns_request(1234, domain, rtype, None)
}

/// A middleware with a fixed action that counts `after_request` calls.
struct CountingMiddleware {
    short_circuit: bool,
    after_request_count: AtomicU64,
}

impl CountingMiddleware {
    fn short_circuit() -> Self {
        Self {
            short_circuit: true,
            after_request_count: AtomicU64::new(0),
        }
    }

    fn pass_through() -> Self {
        Self {
            short_circuit: false,
            after_request_count: AtomicU64::new(0),
        }
    }

    fn after_request_calls(&self) -> u64 {
        self.after_request_count.load(Ordering::Relaxed)
    }
}

impl Middleware for CountingMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        if self.short_circuit {
            MiddlewareAction::ShortCircuit
        } else {
            MiddlewareAction::Continue
        }
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, _outcome: &RequestOutcome) {
        self.after_request_count.fetch_add(1, Ordering::Relaxed);
    }
}

fn make_nacos_authority_with_hit() -> Arc<dyn AuthorityHandler> {
    make_nacos_authority_with_ips(&["10.0.0.1"])
}

fn make_nacos_authority_with_ips(ips: &[&str]) -> Arc<dyn AuthorityHandler> {
    let cache = Arc::new(DashMap::new());
    cache.insert(
        "my-svc".to_string(),
        ips.iter()
            .map(|ip| CachedInstance {
                ip: ip.parse().unwrap(),
                weight: 1000,
                weighted: false,
            })
            .collect(),
    );
    NacosAuthority::new(
        cache,
        vec![LowerName::from(
            Name::from_str("nacos.local.").expect("zone name"),
        )],
        60,
    )
    .into_authority(true)
}

/// Captures the final `RequestOutcome` so tests can inspect the XDP cache payload.
struct OutcomeCaptureMiddleware {
    outcome: Arc<std::sync::Mutex<Option<RequestOutcome>>>,
}

impl OutcomeCaptureMiddleware {
    fn new() -> Self {
        Self {
            outcome: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn outcome(&self) -> Option<RequestOutcome> {
        self.outcome.lock().unwrap().clone()
    }
}

impl Middleware for OutcomeCaptureMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, outcome: &RequestOutcome) {
        *self.outcome.lock().unwrap() = Some(outcome.clone());
    }
}

// --- Tests ---

#[tokio::test]
async fn handler_resolves_query_returns_no_error() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("my-svc.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    assert!(
        !capture.outcome().expect("outcome not captured").negative,
        "a positive answer is not negative"
    );
    let message = mock.message().expect("response not captured");
    assert!(
        message.edns.is_none(),
        "a query without EDNS must not get an OPT record"
    );
}

#[tokio::test]
async fn handler_all_skip_returns_refused() {
    let chain = AuthorityChain::new(vec![]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("unknown.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative);
    assert!(
        !message.metadata.recursion_available,
        "an authoritative-only server must not advertise RA"
    );
    assert!(message.answers.is_empty());
    assert!(
        message.authorities.is_empty(),
        "REFUSED must not carry an SOA"
    );
}

#[tokio::test]
async fn handler_without_resolver_clears_ra_on_early_errors() {
    let handler = DoggyDnsHandler::new(
        vec![],
        Arc::new(AuthorityChain::new(vec![])),
        false,
        AnswerRotation::new(false),
    );

    let cases = [
        dns_request_with_opcode(1, "unknown.example.", RecordType::A, None, OpCode::Notify),
        {
            let mut edns = Edns::new();
            edns.set_version(1);
            dns_request(2, "unknown.example.", RecordType::A, Some(edns))
        },
    ];

    for request in cases {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;
        let message = mock.message().expect("response not captured");
        assert!(
            !message.metadata.recursion_available,
            "an authoritative-only server must clear RA on {:?}",
            message.metadata.response_code
        );
    }
}

#[tokio::test]
async fn handler_with_resolver_sets_ra_on_early_errors() {
    let resolver = external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| LookupControlFlow::Skip,
    ));
    let handler = DoggyDnsHandler::new(
        vec![],
        Arc::new(AuthorityChain::new(vec![("forward".to_string(), resolver)])),
        false,
        AnswerRotation::new(false),
    );

    let request =
        dns_request_with_opcode(3, "unknown.example.", RecordType::A, None, OpCode::Notify);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    let message = mock.message().expect("response not captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NotImp);
    assert!(
        message.metadata.recursion_available,
        "a configured resolver must advertise RA even on an early error"
    );
}

async fn external_response(
    qname: &str,
    reply: impl Fn(&LowerName) -> Message + Send + Sync + 'static,
) -> (Option<Message>, RequestOutcome) {
    let upstream = MockZoneHandler::new(ZoneType::External, ".", move |name, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(reply(name))))
    });
    let chain = AuthorityChain::new(vec![(
        "recursive".to_string(),
        external_authority(upstream),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );
    let request = make_dns_request(qname, RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    (
        mock.message(),
        capture.outcome().expect("outcome not captured"),
    )
}

#[tokio::test]
async fn external_response_keeps_upstream_rcode_without_upstream_truncation() {
    let (message, outcome) = external_response("chain.example.", |name| {
        let mut message = Message::new(1, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NXDomain;
        message.metadata.truncation = true;
        message.add_answer(Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(10, 0, 0, 1))),
        ));
        message
    })
    .await;
    let message = message.expect("response not captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        !message.metadata.truncation,
        "upstream TC must not dictate the client response"
    );
    assert_eq!(outcome.response_code, ResponseCode::NXDomain);
    assert!(outcome.negative, "an upstream NXDOMAIN is negative");
}

#[tokio::test]
async fn external_nodata_with_soa_is_negative() {
    let (message, outcome) = external_response("missing.example.com.", |_| {
        let mut message = Message::new(1, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NoError;
        message.authorities.push(test_soa("example.com.", 60));
        message
    })
    .await;
    let message = message.expect("response not captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert_eq!(outcome.response_code, ResponseCode::NoError);
    assert!(
        outcome.negative,
        "an upstream NODATA with an SOA is a negative answer"
    );
}

#[tokio::test]
async fn external_referral_is_not_negative_and_categorized_as_referral() {
    let (_, outcome) = external_response("sub.example.com.", |name| {
        let mut message = Message::new(1, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NoError;
        message.authorities.push(Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::NS(NS(Name::from_str("ns.example.com.").expect("ns name"))),
        ));
        message
    })
    .await;
    assert!(!outcome.negative, "NS-only authorities are a referral");
    assert_eq!(outcome.xdp_rrl_category, Some(RrlCategory::Referral));
}

#[tokio::test]
async fn external_positive_with_authority_ns_is_not_a_referral() {
    let (message, outcome) = external_response("www.example.com.", |name| {
        let mut message = Message::new(1, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NoError;
        message.add_answer(Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(10, 0, 0, 1))),
        ));
        message.authorities.push(Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::NS(NS(Name::from_str("ns.example.com.").expect("ns name"))),
        ));
        message
    })
    .await;
    let message = message.expect("response not captured");
    assert_eq!(message.answers.len(), 1);
    assert!(!outcome.negative, "a positive answer is not negative");
    assert_eq!(outcome.xdp_rrl_category, Some(RrlCategory::Positive));
}

#[tokio::test]
async fn handler_authority_error_returns_servfail() {
    let chain = AuthorityChain::new(vec![(
        "error".to_string(),
        authoritative_authority(
            MockZoneHandler::new(ZoneType::Primary, "error.local.", |_, _, _, _| {
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }),
            test_soa("error.local.", 60),
            60,
        ),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("anything.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::ServFail));
    assert!(
        !capture.outcome().expect("outcome not captured").negative,
        "SERVFAIL is an error, not a negative verdict"
    );
    let message = mock.message().expect("response not captured");
    assert!(
        message.metadata.authoritative,
        "an authoritative handler's error must still set AA"
    );
}

#[tokio::test]
async fn tsig_signed_queries_are_refused_before_middleware() {
    let chain = AuthorityChain::new(vec![]);
    let middleware = Arc::new(CountingMiddleware::pass_through());
    let handler = DoggyDnsHandler::new(
        vec![middleware.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let base = make_dns_request("www.example.com.", RecordType::A);
    let mut message = Message::from_vec(base.as_slice()).expect("parse base request");
    let tsig = TSIG::new(
        TsigAlgorithm::HmacSha256,
        0,
        300,
        vec![0u8; 32],
        1234,
        None,
        Vec::new(),
    );
    message.add_additional(Record::from_rdata(
        Name::from_str("key.example.").expect("valid name"),
        0,
        RData::TSIG(tsig),
    ));
    let request = Request::from_bytes(
        message.to_vec().expect("encode TSIG request"),
        base.src(),
        base.protocol(),
    )
    .expect("TSIG request parses");

    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    let message = mock.message().expect("response not captured");
    assert_eq!(message.metadata.response_code, ResponseCode::Refused);
    assert!(message.answers.is_empty());
    assert_eq!(
        middleware.after_request_calls(),
        0,
        "TSIG refusal happens before middleware"
    );
}

#[tokio::test]
async fn handler_middleware_short_circuit_returns_refused() {
    let chain = AuthorityChain::new(vec![]);
    let sc_mw = Arc::new(CountingMiddleware::short_circuit());
    let handler = DoggyDnsHandler::new(
        vec![sc_mw.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}

#[tokio::test]
async fn after_request_skips_middlewares_that_never_ran_before_request() {
    // The short-circuiting middleware and everything before it ran
    // `before_request`; a later middleware did not, so its `after_request`
    // must not fire (that is what keeps the in-flight gauge balanced).
    let chain = AuthorityChain::new(vec![]);
    let sc_mw = Arc::new(CountingMiddleware::short_circuit());
    let later = Arc::new(CountingMiddleware::pass_through());
    let handler = DoggyDnsHandler::new(
        vec![
            sc_mw.clone() as Arc<dyn Middleware>,
            later.clone() as Arc<dyn Middleware>,
        ],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    assert_eq!(sc_mw.after_request_calls(), 1);
    assert_eq!(later.after_request_calls(), 0);
}

#[tokio::test]
async fn handler_no_middlewares_resolves_normally() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("my-svc.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
}

fn many_ips() -> Vec<String> {
    (1..=40).map(|i| format!("10.0.0.{i}")).collect()
}

#[tokio::test]
async fn handler_dnssec_ok_query_echoes_opt_and_bypasses_the_cache() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.set_dnssec_ok(true);
    let request = dns_request(1234, "my-svc.nacos.local.", RecordType::A, Some(edns));
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response not captured");
    let response_edns = message.edns.expect("an EDNS response must echo OPT");
    assert_eq!(response_edns.version(), 0);
    assert_eq!(response_edns.max_payload(), 1232);
    assert!(
        response_edns.flags().dnssec_ok,
        "the DO bit must be copied from the request"
    );

    let outcome = capture.outcome().expect("outcome not captured");
    assert!(
        outcome.response_bytes.is_none(),
        "a DO=1 reply may carry DNSSEC records and must not enter the XDP cache"
    );
}

/// One clean OPT is cacheable: the stored reply ends with the 11-byte echo the
/// kernel patches per hit.
#[tokio::test]
async fn handler_clean_edns_query_is_cached_with_the_opt() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    let request = dns_request(1234, "my-svc.nacos.local.", RecordType::A, Some(edns));
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let outcome = capture.outcome().expect("outcome not captured");
    let bytes = outcome
        .response_bytes
        .expect("a clean EDNS reply is cacheable");

    assert_eq!(&bytes[10..12], &1u16.to_be_bytes(), "ARCOUNT is 1");
    let opt = &bytes[bytes.len() - 11..];
    assert_eq!(opt[0], 0, "OPT owner name is the root");
    assert_eq!(&opt[1..3], &41u16.to_be_bytes(), "OPT type");
    assert_eq!(&opt[3..5], &1232u16.to_be_bytes(), "payload size echoed");
    assert_eq!(&opt[5..9], &[0, 0, 0, 0], "version, DO and Z are zero");
    assert_eq!(&opt[9..11], &[0, 0], "no options");
}

#[tokio::test]
async fn handler_unsupported_edns_version_returns_badvers() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let mut edns = Edns::new();
    edns.set_version(1);
    edns.set_max_payload(1232);
    let request = dns_request(1234, "my-svc.nacos.local.", RecordType::A, Some(edns));
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert_eq!(
        u16::from(message.metadata.response_code),
        u16::from(ResponseCode::BADVERS),
        "the wire RCODE is 16; hickory parses 16 back as the BADSIG alias"
    );
    assert!(
        message.answers.is_empty(),
        "BADVERS must not reach the authority chain"
    );
    let response_edns = message.edns.expect("BADVERS must carry OPT");
    assert_eq!(
        response_edns.version(),
        0,
        "the echoed OPT advertises our version"
    );
    assert_eq!(response_edns.max_payload(), 1232);
}

#[tokio::test]
async fn handler_oversized_response_is_not_cached() {
    let ips = many_ips();
    let refs: Vec<&str> = ips.iter().map(String::as_str).collect();
    let authority = make_nacos_authority_with_ips(&refs);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("my-svc.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let outcome = capture.outcome().expect("outcome not captured");
    assert!(
        outcome.response_bytes.is_none(),
        "response larger than 512 bytes must not be cached"
    );
}

/// An in-zone handler that answers NXDOMAIN, behind the authoritative adapter.
fn nxdomain_authority() -> Arc<dyn AuthorityHandler> {
    authoritative_authority(
        MockZoneHandler::new(ZoneType::Primary, "nacos.local.", |_, _, _, _| {
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        }),
        test_soa("nacos.local.", 60),
        60,
    )
}

#[tokio::test]
async fn handler_authority_nxdomain_maps_to_nxdomain() {
    let chain = AuthorityChain::new(vec![("nacos".to_string(), nxdomain_authority())]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("missing.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NXDomain));
}

#[tokio::test]
async fn handler_authority_name_exists_returns_nodata() {
    let chain = AuthorityChain::new(vec![(
        "nacos".to_string(),
        authoritative_authority(
            MockZoneHandler::new(ZoneType::Primary, "nacos.local.", |_, _, _, _| {
                LookupControlFlow::Continue(Err(LookupError::NameExists))
            }),
            test_soa("nacos.local.", 60),
            60,
        ),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("my-svc.nacos.local.", RecordType::AAAA);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    assert!(
        capture.outcome().expect("outcome not captured").negative,
        "a NODATA is a negative verdict"
    );
}

#[tokio::test]
async fn handler_authoritative_nxdomain_is_cached_for_xdp() {
    let chain = AuthorityChain::new(vec![("nacos".to_string(), nxdomain_authority())]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("missing.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NXDomain));
    let outcome = capture.outcome().expect("outcome not captured");
    assert!(outcome.negative, "NXDOMAIN is a negative verdict");
    let bytes = outcome
        .response_bytes
        .expect("authoritative NXDOMAIN should be cached");
    let decoded = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
    assert_eq!(decoded.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        decoded.metadata.authoritative,
        "the cached NXDOMAIN must keep AA"
    );
    assert_eq!(
        decoded.authorities.len(),
        1,
        "the cached NXDOMAIN lost its SOA"
    );
    assert_eq!(decoded.authorities[0].record_type(), RecordType::SOA);
}

/// REFUSED is not cacheable: the XDP middleware stores only NOERROR/NXDOMAIN
/// replies, and an all-skip request must not produce a payload either.
#[tokio::test]
async fn all_skip_refused_is_not_cached_for_xdp() {
    let chain = AuthorityChain::new(vec![]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("unknown.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    let outcome = capture.outcome().expect("outcome not captured");
    assert_eq!(outcome.response_code, ResponseCode::Refused);
    assert!(
        outcome.authority.is_none(),
        "an all-skip chain must not invent a `none` authority"
    );
    assert!(!outcome.negative, "REFUSED is not a negative verdict");
    assert!(
        outcome.response_bytes.is_none(),
        "REFUSED must not enter the XDP cache"
    );
}

fn soa_records(message: &Message) -> Vec<&Record> {
    message
        .authorities
        .iter()
        .filter(|record| record.record_type() == RecordType::SOA)
        .collect()
}

#[tokio::test]
async fn handler_authoritative_answer_sets_aa_and_clears_ra() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("my-svc.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert!(message.metadata.authoritative, "AA must be set");
    assert!(!message.metadata.recursion_available, "RA must be clear");
    assert_eq!(message.answers.len(), 1);
}

#[tokio::test]
async fn handler_authoritative_nxdomain_sets_aa_and_carries_soa() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("missing.nacos.local.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NXDomain));
    let message = mock.message().expect("response not captured");
    assert!(message.metadata.authoritative, "AA must be set");
    assert!(!message.metadata.recursion_available, "RA must be clear");
    let soa = soa_records(&message);
    assert_eq!(soa.len(), 1, "negative answer must carry one SOA");
    assert_eq!(soa[0].name, Name::from_str("nacos.local.").unwrap());
    assert_eq!(soa[0].ttl, 60);
}

#[tokio::test]
async fn handler_authoritative_nodata_sets_aa_and_carries_soa() {
    let authority = make_nacos_authority_with_ips(&["10.0.0.1"]);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("my-svc.nacos.local.", RecordType::AAAA);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response not captured");
    assert!(message.metadata.authoritative, "AA must be set");
    assert!(!message.metadata.recursion_available, "RA must be clear");
    assert!(message.answers.is_empty());
    assert_eq!(soa_records(&message).len(), 1);
}

#[tokio::test]
async fn handler_non_query_opcode_returns_notimp_and_echoes_opcode() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    for op_code in [
        OpCode::Status,
        OpCode::Notify,
        OpCode::Update,
        OpCode::Unknown(7),
    ] {
        // A resolvable name: answering NotImp with no records proves the
        // authority chain was never consulted.
        let request =
            dns_request_with_opcode(1234, "my-svc.nacos.local.", RecordType::A, None, op_code);
        let mock = CapturingHandler::new();
        let _info = handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;

        let message = mock.message().expect("a response must be sent");
        assert_eq!(
            message.metadata.response_code,
            ResponseCode::NotImp,
            "opcode {op_code} must be refused as unimplemented"
        );
        assert_eq!(
            message.metadata.op_code, op_code,
            "the response must echo the request opcode"
        );
        assert!(
            message.answers.is_empty(),
            "an unsupported opcode must not reach the authority chain"
        );
    }
}

#[tokio::test]
async fn handler_non_in_query_class_returns_refused() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    for query_class in [DNSClass::CH, DNSClass::HS, DNSClass::ANY] {
        // A resolvable name: Refused with no records proves the authority
        // chain was never consulted.
        let request = dns_request_with_class(
            1234,
            "my-svc.nacos.local.",
            RecordType::A,
            None,
            query_class,
        );
        let mock = CapturingHandler::new();
        let _info = handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;

        let message = mock.message().expect("a response must be sent");
        assert_eq!(
            message.metadata.response_code,
            ResponseCode::Refused,
            "class {query_class:?} must be refused"
        );
        assert!(!message.metadata.authoritative);
        assert!(
            message.answers.is_empty(),
            "a non-IN class must not reach the authority chain"
        );
    }
}

#[tokio::test]
async fn transfer_queries_are_refused_before_the_chain() {
    let calls = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&calls);
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", move |_, _, _, _| {
        counted.fetch_add(1, Ordering::Relaxed);
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mock, test_soa("example.com.", 60), 60),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    for qtype in [RecordType::AXFR, RecordType::IXFR] {
        let request = make_dns_request("example.com.", qtype);
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;

        assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
        let message = mock.message().expect("response captured");
        assert!(!message.metadata.authoritative);
        assert!(message.answers.is_empty());
        assert!(message.authorities.is_empty());
    }

    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "transfer queries must not reach the authority chain"
    );
}

/// A resolver's final negative answers the upstream verdict instead of
/// `REFUSED`, and keeps the external class: no AA, no SOA, RA set.
#[tokio::test]
async fn external_negative_answers_nxdomain_with_ra() {
    let chain = AuthorityChain::new(vec![(
        "native".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |_, _, _, _| {
                LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
            },
        )),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("missing.test.", RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        capture.outcome().expect("outcome not captured").negative,
        "a resolver NXDOMAIN is a negative verdict"
    );
    assert!(
        !message.metadata.authoritative,
        "native does not own the name"
    );
    assert!(message.metadata.recursion_available, "native is a resolver");
    assert!(
        message.authorities.is_empty(),
        "native's negative carries no SOA"
    );
}

/// A resolver's NODATA (`NameExists`) answers NOERROR with the external class:
/// no AA, no records, RA set, and no SOA because native carries none.
#[tokio::test]
async fn external_name_exists_answers_nodata_with_ra() {
    let chain = AuthorityChain::new(vec![(
        "native".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |_, _, _, _| LookupControlFlow::Break(Err(LookupError::NameExists)),
        )),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("no-data.test.", RecordType::AAAA);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(
        capture.outcome().expect("outcome not captured").negative,
        "a resolver NODATA is a negative verdict"
    );
    assert!(
        !message.metadata.authoritative,
        "native does not own the name"
    );
    assert!(message.metadata.recursion_available, "native is a resolver");
    assert!(message.answers.is_empty(), "NODATA carries no answers");
    assert!(
        message.authorities.is_empty(),
        "native's negative carries no SOA"
    );
}

#[tokio::test]
async fn forward_negative_soa_reaches_the_wire() {
    let chain = AuthorityChain::new(vec![(
        "forward".to_string(),
        external_authority(external_negative_soa(ResponseCode::NXDomain)),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("missing.test.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        !message.metadata.authoritative,
        "forward does not own the answer"
    );
    let soas = soa_records(&message);
    assert_eq!(soas.len(), 1, "the carried SOA must be emitted once");
    assert_eq!(soas[0].ttl, 60);
    let RData::SOA(rdata) = &soas[0].data else {
        panic!("the emitted record must carry SOA rdata");
    };
    assert_eq!(rdata.minimum, 60, "clamped MINIMUM survives to the wire");
}

/// Pins the `NoRecordsFound(NoError)` → NODATA mapping at the wire: without it
/// a forwarded NODATA would regress to SERVFAIL through every suite above.
#[tokio::test]
async fn forward_nodata_soa_reaches_the_wire() {
    let chain = AuthorityChain::new(vec![(
        "forward".to_string(),
        external_authority(external_negative_soa(ResponseCode::NoError)),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("no-data.test.", RecordType::AAAA);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(
        capture.outcome().expect("outcome not captured").negative,
        "a forward NODATA with an SOA is a negative verdict"
    );
    assert!(!message.metadata.authoritative);
    assert!(message.answers.is_empty(), "NODATA carries no answers");
    let soas = soa_records(&message);
    assert_eq!(soas.len(), 1, "the NODATA SOA must be emitted once");
    assert_eq!(soas[0].ttl, 60);
}

#[tokio::test]
async fn handler_external_answer_sets_ra_and_clears_aa() {
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |name, _, _, _| {
                let record = Record::from_rdata(
                    Name::from(name.clone()),
                    60,
                    RData::A(A(Ipv4Addr::new(203, 0, 113, 7))),
                );
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(vec![record]),
                    None,
                )))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative, "AA must be clear");
    assert!(message.metadata.recursion_available, "RA must be set");
    assert!(soa_records(&message).is_empty());
}

#[tokio::test]
async fn handler_overlay_answer_sets_ra_and_clears_aa() {
    let overlay = Arc::new(ZoneAuthority::overlay(Arc::new(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::A(A(Ipv4Addr::new(198, 51, 100, 9))),
            );
            LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record]),
                None,
            )))
        },
    ))));
    let chain = AuthorityChain::new(vec![("overlay".to_string(), overlay)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative, "AA must be clear");
    assert!(message.metadata.recursion_available, "RA must be set");
    assert_eq!(message.answers.len(), 1);
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(198, 51, 100, 9)))
    );
}

#[tokio::test]
async fn handler_overlay_skip_falls_through_to_a_later_resolver() {
    let overlay = Arc::new(ZoneAuthority::overlay(Arc::new(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| LookupControlFlow::Skip,
    ))));
    let resolver = external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
            );
            LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record]),
                None,
            )))
        },
    ));
    let chain = AuthorityChain::new(vec![
        ("overlay".to_string(), overlay),
        ("forward".to_string(), resolver),
    ]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative, "AA must be clear");
    assert!(message.metadata.recursion_available, "RA must be set");
    assert_eq!(message.answers.len(), 1);
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
        "the resolver behind the overlay answers"
    );
}

/// An overlay with no resolver behind it leaves every negative unanswered, and
/// the all-skip chain is REFUSED — the documented consequence of configuring
/// one without a fallthrough resolver.
#[tokio::test]
async fn handler_overlay_with_no_resolver_answers_refused() {
    let overlay = Arc::new(ZoneAuthority::overlay(Arc::new(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| LookupControlFlow::Skip,
    ))));
    let chain = AuthorityChain::new(vec![("overlay".to_string(), overlay)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("absent.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative, "AA must be clear");
    assert!(
        !message.metadata.recursion_available,
        "an overlay with no resolver must not advertise RA"
    );
}

/// A failed overlay is provisional, so a resolver behind it still answers; the
/// response is the resolver's, with AA=0/RA=1.
#[tokio::test]
async fn handler_overlay_backend_failure_falls_through() {
    let overlay = Arc::new(ZoneAuthority::overlay(Arc::new(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| {
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        },
    ))));
    let resolver = external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::A(A(Ipv4Addr::new(203, 0, 113, 10))),
            );
            LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record]),
                None,
            )))
        },
    ));
    let chain = AuthorityChain::new(vec![
        ("overlay".to_string(), overlay),
        ("forward".to_string(), resolver),
    ]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative, "AA must be clear");
    assert!(message.metadata.recursion_available, "RA must be set");
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 10)))
    );
}

#[tokio::test]
async fn handler_apex_soa_query_returns_authoritative_soa_answer() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("nacos.local.", RecordType::SOA);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response not captured");
    assert!(message.metadata.authoritative);
    assert_eq!(message.answers.len(), 1);
    assert_eq!(message.answers[0].record_type(), RecordType::SOA);
}

// --- Answer rotation ---

fn instance(octet: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, octet)
}

/// The A-record answers of a message, in the order they went out.
fn answer_ipv4s(message: &Message) -> Vec<Ipv4Addr> {
    ipv4s(&message.answers)
}

/// The A records of `records`, in order.
fn ipv4s(records: &[Record]) -> Vec<Ipv4Addr> {
    records
        .iter()
        .map(|record| match &record.data {
            RData::A(address) => address.0,
            other => panic!("expected an A record, got {other:?}"),
        })
        .collect()
}

/// The A and AAAA records of `records`, in order.
fn addresses(records: &[Record]) -> Vec<IpAddr> {
    records
        .iter()
        .map(|record| match &record.data {
            RData::A(address) => IpAddr::V4(address.0),
            RData::AAAA(address) => IpAddr::V6(address.0),
            other => panic!("expected an address record, got {other:?}"),
        })
        .collect()
}

/// The two A records both rotation tests answer with.
fn two_a_records(name: &Name) -> [Record; 2] {
    [
        Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 1)))),
        Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 2)))),
    ]
}

/// One A query against `handler`; the handler is shared, not rebuilt per query.
async fn ask(handler: &DoggyDnsHandler, domain: &str) -> Message {
    ask_type(handler, domain, RecordType::A).await
}

/// One `rtype` query against `handler`, which stays shared across queries.
async fn ask_type(handler: &DoggyDnsHandler, domain: &str, rtype: RecordType) -> Message {
    let request = make_dns_request(domain, rtype);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    mock.message().expect("response not captured")
}

/// An external handler that answers every query with `records`, rotation on.
fn rotating_answer_handler(records: Vec<Record>) -> DoggyDnsHandler {
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(records.clone()),
                    None,
                )))
            },
        )),
    )]);
    DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true))
}

/// A three-instance `nacos` service behind one handler, with the outcome
/// capture that carries the XDP cache payload when `xdp_enabled` is set.
///
/// The handler must stay shared across queries: the rotation cursor lives on
/// it, so a fresh handler per query would restart the cycle and prove nothing.
fn rotating_handler(
    rotation: AnswerRotation,
    xdp_enabled: bool,
) -> (DoggyDnsHandler, Arc<OutcomeCaptureMiddleware>) {
    let authority = make_nacos_authority_with_ips(&["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        xdp_enabled,
        rotation,
    );
    (handler, capture)
}

const THREE_INSTANCE_SERVICE: &str = "my-svc.nacos.local.";

#[tokio::test]
async fn rotate_answers_cycles_the_answer_sequence() {
    let (handler, _capture) = rotating_handler(AnswerRotation::new(true), false);

    let mut sequences = Vec::new();
    for _ in 0..4 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        assert_eq!(message.answers.len(), 3, "the service has three instances");
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![instance(1), instance(2), instance(3)],
            vec![instance(2), instance(3), instance(1)],
            vec![instance(3), instance(1), instance(2)],
            vec![instance(1), instance(2), instance(3)],
        ],
        "the whole sequence must walk the instance list and wrap, not just the first record"
    );
}

#[tokio::test]
async fn disabled_rotate_answers_keeps_the_authority_order() {
    let (handler, _capture) = rotating_handler(AnswerRotation::new(false), false);

    for _ in 0..4 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        assert_eq!(
            answer_ipv4s(&message),
            [instance(1), instance(2), instance(3)],
            "rotation off must repeat the authority's own order"
        );
    }
}

#[tokio::test]
async fn rotated_answers_reach_the_xdp_cache_payload() {
    // The payload is what the kernel replays on every hit, so it has to be
    // serialised from the rotated records. If it were built from the authority's
    // own order instead, each hit would freeze one arbitrary order and the
    // response-only tests above would stay green.
    let (handler, capture) = rotating_handler(AnswerRotation::new(true), true);

    let mut sent = Vec::new();
    let mut cached = Vec::new();
    for _ in 0..2 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        let outcome = capture.outcome().expect("outcome not captured");
        let bytes = outcome
            .response_bytes
            .expect("a three-record answer fits the XDP cache");
        assert!(bytes.len() <= 512, "cached payload exceeds XDP capacity");
        let decoded = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
        assert_eq!(decoded.answers.len(), 3, "the cached reply lost records");
        sent.push(answer_ipv4s(&message));
        cached.push(answer_ipv4s(&decoded));
    }

    assert_eq!(sent, cached, "the cached payload must carry the order sent");
    assert_eq!(
        cached,
        [
            vec![instance(1), instance(2), instance(3)],
            vec![instance(2), instance(3), instance(1)],
        ],
        "the cached payload must advance with the response, not repeat one frozen order"
    );
}

#[tokio::test]
async fn rotated_cname_tail_reaches_the_xdp_cache_payload() {
    // Here the tail starts after the CNAME, so this pins the one place a wrong
    // `tail_start` would hurt the cache: the payload must keep the CNAME first
    // and carry the same address order as the sent response.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(vec![
                        Record::from_rdata(owner.clone(), 60, RData::CNAME(CNAME(target.clone()))),
                        Record::from_rdata(
                            target.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
                        ),
                        Record::from_rdata(
                            target.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(203, 0, 113, 2))),
                        ),
                    ]),
                    None,
                )))
            },
        )),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(true),
    );

    let expected = [
        vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
    ];
    for want in expected {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(
            message.answers[0].record_type(),
            RecordType::CNAME,
            "the sent response must keep the CNAME first"
        );
        assert_eq!(ipv4s(&message.answers[1..]), want);

        let outcome = capture.outcome().expect("outcome not captured");
        let bytes = outcome
            .response_bytes
            .expect("the reply fits the XDP cache");
        let decoded = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
        assert_eq!(
            decoded.answers[0].record_type(),
            RecordType::CNAME,
            "the cached payload must keep the CNAME first"
        );
        assert_eq!(
            ipv4s(&decoded.answers[1..]),
            want,
            "the cached payload must carry the order sent"
        );
    }
}

#[tokio::test]
async fn rotate_answers_cycles_the_cloned_record_path() {
    // Rotation lives at the one choke point every record path passes through.
    //
    // The fake authority keeps its records behind an `Arc` rather than an owned
    // `Vec`: that is a record-set shape, which `ExternalView` materializes by
    // clone. `native` and `forward` return `AuthLookup::Resolved` instead, which
    // the next test covers.
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |name, _, _, _| {
                let answer_name = Name::from(name.clone());
                let mut record_set =
                    hickory_proto::rr::RecordSet::new(answer_name.clone(), RecordType::A, 0);
                record_set.set_records(two_a_records(&answer_name).to_vec());
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::new(LookupOptions::default(), Arc::new(record_set)),
                    None,
                )))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "two-a.example.org.").await;
        assert_eq!(
            message.answers.len(),
            2,
            "the fake authority has two records"
        );
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "the clone-collect path must rotate like the move path"
    );
}

#[tokio::test]
async fn rotate_answers_cycles_the_resolved_lookup_path() {
    // `native` and `forward` answer with `AuthLookup::Resolved`. The handler
    // now borrows the resolver's records instead of cloning them, so rotation
    // moves the start offset across that borrowed slice.
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |name, _, _, _| {
                let answer_name = Name::from(name.clone());
                let query = Query::query(answer_name.clone(), RecordType::A);
                let lookup = Lookup::new_with_max_ttl(query, two_a_records(&answer_name));
                LookupControlFlow::Continue(Ok(AuthLookup::Resolved(lookup)))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "two-a.example.org.").await;
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "the borrowed resolved path must rotate like the owned path"
    );
}

#[tokio::test]
async fn rotate_answers_keeps_cname_ahead_of_its_target_addresses() {
    // A CNAME chain is structure, not an instance list: the CNAME has to stay
    // first, and only the address RRset it points at may rotate.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let mut records = vec![Record::from_rdata(
        owner,
        60,
        RData::CNAME(CNAME(target.clone())),
    )];
    records.extend(
        [Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)]
            .into_iter()
            .map(|ip| Record::from_rdata(target.clone(), 60, RData::A(A(ip)))),
    );
    let handler = rotating_answer_handler(records);

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(message.answers.len(), 3, "the chain has three records");
        assert_eq!(
            message.answers[0].record_type(),
            RecordType::CNAME,
            "the CNAME must stay ahead of the addresses it points at"
        );
        sequences.push(ipv4s(&message.answers[1..]));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "only the target address RRset rotates"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_a_cname_and_lone_address_unmoved() {
    // Two records, but they are not interchangeable: [CNAME, A] has nothing to
    // rotate, so a later query must not swap them.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let handler = rotating_answer_handler(vec![
        Record::from_rdata(owner, 60, RData::CNAME(CNAME(target.clone()))),
        Record::from_rdata(target, 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 1)))),
    ]);

    for _ in 0..3 {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(
            message
                .answers
                .iter()
                .map(Record::record_type)
                .collect::<Vec<_>>(),
            [RecordType::CNAME, RecordType::A],
            "a CNAME and one address have no order to cycle"
        );
    }
}

#[tokio::test]
async fn rotate_answers_cycles_a_mixed_a_and_aaaa_tail() {
    // A and AAAA at one owner are separate RRsets, and order between them
    // carries no meaning either, so both families form one rotating tail.
    let owner = Name::from_str("dual.example.org.").expect("valid owner");
    let handler = rotating_answer_handler(vec![
        Record::from_rdata(
            owner.clone(),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
        ),
        Record::from_rdata(
            owner.clone(),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 2))),
        ),
        Record::from_rdata(
            owner.clone(),
            60,
            RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
        ),
        Record::from_rdata(
            owner,
            60,
            RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2))),
        ),
    ]);

    let v4_1 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
    let v4_2 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 2));
    let v6_1 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
    let v6_2 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2));

    let mut sequences = Vec::new();
    for _ in 0..4 {
        let message = ask_type(&handler, "dual.example.org.", RecordType::ANY).await;
        assert_eq!(message.answers.len(), 4, "two addresses per family");
        sequences.push(addresses(&message.answers));
    }

    assert_eq!(
        sequences,
        [
            vec![v4_1, v4_2, v6_1, v6_2],
            vec![v4_2, v6_1, v6_2, v4_1],
            vec![v6_1, v6_2, v4_1, v4_2],
            vec![v6_2, v4_1, v4_2, v6_1],
        ],
        "the whole address tail must walk, A and AAAA together"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_a_non_address_tail_and_the_cursor_alone() {
    // A trailing non-address record — a DNSSEC RRSIG, say — disables rotation
    // for that answer, and the shared cursor must not advance, so the next
    // rotating answer still starts at the authority's own order.
    let signed = Name::from_str("signed.example.org.").expect("valid name");
    let plain = Name::from_str("plain.example.org.").expect("valid name");
    let mx = Record::from_rdata(
        signed.clone(),
        60,
        RData::MX(MX::new(
            10,
            Name::from_str("mx.example.org.").expect("valid exchange"),
        )),
    );
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |name, _, _, _| {
                let answers = if name.to_string() == "signed.example.org." {
                    vec![
                        Record::from_rdata(signed.clone(), 60, RData::A(A(instance(1)))),
                        Record::from_rdata(signed.clone(), 60, RData::A(A(instance(2)))),
                        mx.clone(),
                    ]
                } else {
                    vec![
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(1)))),
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(2)))),
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(3)))),
                    ]
                };
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(answers),
                    None,
                )))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    for _ in 0..2 {
        let message = ask(&handler, "signed.example.org.").await;
        assert_eq!(
            message
                .answers
                .iter()
                .map(Record::record_type)
                .collect::<Vec<_>>(),
            [RecordType::A, RecordType::A, RecordType::MX],
            "a non-address last record leaves the answer in the authority's order"
        );
        assert_eq!(ipv4s(&message.answers[..2]), [instance(1), instance(2)]);
    }

    let message = ask(&handler, "plain.example.org.").await;
    assert_eq!(
        answer_ipv4s(&message),
        [instance(1), instance(2), instance(3)],
        "a no-op answer must not advance the cursor"
    );
    let message = ask(&handler, "plain.example.org.").await;
    assert_eq!(
        answer_ipv4s(&message),
        [instance(2), instance(3), instance(1)],
        "the cursor resumes from zero"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_non_address_records_in_place() {
    // MX preference is carried by preference values, not record order, and the
    // order still has to match what the authority chose: rotation is for address
    // instances only.
    let owner = Name::from_str("example.org.").expect("valid owner");
    let first = Record::from_rdata(
        owner.clone(),
        60,
        RData::MX(MX::new(
            10,
            Name::from_str("mx1.example.org.").expect("valid exchange"),
        )),
    );
    let second = Record::from_rdata(
        owner,
        60,
        RData::MX(MX::new(
            20,
            Name::from_str("mx2.example.org.").expect("valid exchange"),
        )),
    );
    let handler = rotating_answer_handler(vec![first, second]);

    for _ in 0..3 {
        let message = ask_type(&handler, "example.org.", RecordType::MX).await;
        let preferences: Vec<u16> = message
            .answers
            .iter()
            .map(|record| match &record.data {
                RData::MX(mx) => mx.preference,
                other => panic!("expected an MX record, got {other:?}"),
            })
            .collect();
        assert_eq!(
            preferences,
            [10, 20],
            "MX records must keep the authority's order"
        );
    }
}

// --- Referral and additionals ---

/// An authority that delegates a subzone: an NS in the authority section plus
/// glue in the additional section, and no answer. Only the error path reads
/// `is_authoritative()`, so it cannot influence the AA flag a referral emits.
struct ReferralHandler;

#[async_trait::async_trait]
impl AuthorityHandler for ReferralHandler {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse> {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral {
            authorities: vec![Record::from_rdata(
                Name::from_str("sub.example.com.").unwrap(),
                60,
                RData::NS(NS(Name::from_str("ns1.sub.example.com.").unwrap())),
            )]
            .into(),
            additionals: vec![Record::from_rdata(
                Name::from_str("ns1.sub.example.com.").unwrap(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 53))),
            )]
            .into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

/// A referral has to reach the wire in the two sections a client reads it from:
/// NS in authority, glue in additional, no answer, and neither AA nor RA set
/// (RFC 1034 §4.3.2 — AA belongs to the zone that owns the answer, not to the
/// delegation). The same sections must survive into the XDP payload: a cache hit
/// replays those bytes, so a payload that dropped the authority or additional
/// section would serve a different message than the one that filled the entry.
#[tokio::test]
async fn referral_emits_authority_and_additional_without_aa() {
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        Arc::new(ReferralHandler) as Arc<dyn AuthorityHandler>,
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("www.sub.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(
        !message.metadata.authoritative,
        "referral is not authoritative"
    );
    assert!(
        !message.metadata.recursion_available,
        "referral is not recursive"
    );
    assert!(message.answers.is_empty());
    assert_eq!(message.authorities.len(), 1);
    assert_eq!(message.additionals.len(), 1);
    assert_eq!(message.authorities[0].record_type(), RecordType::NS);
    assert_eq!(message.additionals[0].record_type(), RecordType::A);

    let outcome = capture.outcome().expect("outcome not captured");
    let bytes = outcome
        .response_bytes
        .expect("a referral fits the XDP cache");
    let cached = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
    assert!(
        cached.answers.is_empty(),
        "the cached referral must not carry answers"
    );
    assert_eq!(
        cached.authorities.len(),
        1,
        "the cached referral lost its NS record"
    );
    assert_eq!(cached.authorities[0].record_type(), RecordType::NS);
    assert_eq!(
        cached.additionals.len(),
        1,
        "the cached referral lost its glue"
    );
    assert_eq!(cached.additionals[0].record_type(), RecordType::A);
    assert!(
        !cached.metadata.authoritative,
        "the cached referral must not set AA"
    );
    assert!(
        !cached.metadata.recursion_available,
        "the cached referral must not set RA"
    );
}

/// An authoritative handler answering an MX with its mail server's glue as
/// `additionals`. The adapter splits those out of the `AuthLookup` and the emit
/// path has to carry them into the additional section; a loop that copied only
/// the answer records would drop them. The XDP payload must carry the same two
/// sections: a cache hit replays it instead of building a response again.
fn mx_with_glue_handler() -> MockZoneHandler {
    MockZoneHandler::new(ZoneType::Primary, "example.com.", |name, _, _, _| {
        let mx = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::MX(MX::new(10, Name::from_str("mail.example.com.").unwrap())),
        );
        let glue = Record::from_rdata(
            Name::from_str("mail.example.com.").unwrap(),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 25))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![mx]),
            Some(LookupRecords::Section(vec![glue])),
        )))
    })
}

#[tokio::test]
async fn authoritative_answer_emits_additionals() {
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mx_with_glue_handler(), test_soa("example.com.", 60), 60),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );

    let request = make_dns_request("example.com.", RecordType::MX);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert!(message.metadata.authoritative);
    assert_eq!(message.answers.len(), 1);
    assert_eq!(message.additionals.len(), 1);
    assert_eq!(message.additionals[0].record_type(), RecordType::A);

    let outcome = capture.outcome().expect("outcome not captured");
    let bytes = outcome
        .response_bytes
        .expect("an MX answer with one glue record fits the XDP cache");
    let cached = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
    assert_eq!(cached.answers.len(), 1, "the cached answer lost its MX");
    assert_eq!(cached.answers[0].record_type(), RecordType::MX);
    assert_eq!(
        cached.additionals.len(),
        1,
        "the cached answer lost its glue"
    );
    assert_eq!(cached.additionals[0].record_type(), RecordType::A);
    assert!(
        cached.metadata.authoritative,
        "the cached answer must still set AA"
    );
}

/// The same authority, the same query: with rotation off and the XDP cache out
/// of the path, two responses must be identical byte for byte. Anything that
/// leaked between requests — a cursor, a cached payload rebuilt differently
/// from the sent response — would show up here.
#[tokio::test]
async fn repeated_responses_match_byte_for_byte() {
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mx_with_glue_handler(), test_soa("example.com.", 60), 60),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));
    let request = make_dns_request("example.com.", RecordType::MX);

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, first.clone())
        .await;
    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, second.clone())
        .await;

    assert_eq!(first.bytes(), second.bytes());
    assert!(!first.bytes().is_empty());
}

struct ChainedNegativeHandler(ResponseCode);

#[async_trait::async_trait]
impl AuthorityHandler for ChainedNegativeHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse> {
        LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
            response_code: self.0,
            answers: vec![Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::CNAME(CNAME(Name::from_str("missing.example.com.").unwrap())),
            )]
            .into(),
            soa: Arc::new(test_soa("example.com.", 60)),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn chained_negative_preserves_wire_and_xdp_sections() {
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        Arc::new(ChainedNegativeHandler(ResponseCode::NXDomain)) as Arc<dyn AuthorityHandler>,
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );
    let request = make_dns_request("alias.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    let wire = mock.message().expect("wire response");
    let outcome = capture.outcome().expect("outcome");
    let cached = Message::from_vec(&outcome.response_bytes.expect("XDP payload")).expect("decode");
    assert!(outcome.negative);
    assert_eq!(outcome.answers, wire.answers.len());
    for message in [wire, cached] {
        assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
        assert!(message.metadata.authoritative);
        assert_eq!(message.answers.len(), 1);
        assert_eq!(message.answers[0].record_type(), RecordType::CNAME);
        assert_eq!(message.authorities.len(), 1);
        assert_eq!(message.authorities[0].record_type(), RecordType::SOA);
    }
}

#[tokio::test]
async fn chained_nodata_keeps_its_negative_verdict_on_rrl_slip() {
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let chain = AuthorityChain::new(vec![(
        "sql".into(),
        Arc::new(ChainedNegativeHandler(ResponseCode::NoError)),
    )]);
    let rrl = doggy_dns_core::security::Rrl::new(doggy_dns_basic::RrlConfig {
        enabled: true,
        nodata_per_second: 1,
        window_secs: 1,
        slip: 1,
        ..Default::default()
    })
    .expect("rrl");
    let handler = DoggyDnsHandler::new(
        vec![capture.clone()],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    )
    .with_rrl(rrl);
    let request = make_dns_request("alias.example.com.", RecordType::A);
    handler
        .handle_request::<_, TokioTime>(&request, CapturingHandler::new())
        .await;
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    assert!(mock.message().expect("wire").metadata.truncation);
    let outcome = capture.outcome().expect("outcome");
    assert!(outcome.negative);
    assert_eq!(outcome.answers, 0);
    assert!(outcome.response_bytes.is_none());
}

struct WeightedAuthority {
    overlay: bool,
}

#[async_trait::async_trait]
impl AuthorityHandler for WeightedAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if record_type != RecordType::A {
            return LookupControlFlow::Skip;
        }
        let owner = Name::from(name.clone());
        let record = |octet: u8| {
            Record::from_rdata(
                owner.clone(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, octet))),
            )
        };
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers: vec![record(1), record(2)].into(),
            additionals: [].into(),
            start: 0,
            weights: vec![0, 5].into(),
            overlay: self.overlay,
        }))
    }

    fn is_authoritative(&self) -> bool {
        !self.overlay
    }
}

#[tokio::test]
async fn weighted_answer_selects_one_record_and_bypasses_xdp() {
    let chain = AuthorityChain::new(vec![(
        "weighted".to_string(),
        Arc::new(WeightedAuthority { overlay: false }) as Arc<dyn AuthorityHandler>,
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );
    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response");
    assert!(message.metadata.authoritative, "AA must be set");
    assert!(!message.metadata.recursion_available, "RA must be clear");
    assert_eq!(
        message.answers.len(),
        1,
        "weighted answer selects one record"
    );
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))
    );
    let outcome = capture.outcome().expect("outcome not captured");
    assert_eq!(
        outcome.xdp_admission,
        Some(XdpAdmission::Rejected),
        "weighted answer must bypass the XDP cache"
    );
    assert!(
        outcome.response_bytes.is_none(),
        "no XDP payload for a weighted answer"
    );
}

#[tokio::test]
async fn weighted_overlay_answer_sets_ra_and_clears_aa() {
    let chain = AuthorityChain::new(vec![(
        "weighted".to_string(),
        Arc::new(WeightedAuthority { overlay: true }) as Arc<dyn AuthorityHandler>,
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );
    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response");
    assert!(
        !message.metadata.authoritative,
        "an overlay weighted answer clears AA"
    );
    assert!(
        message.metadata.recursion_available,
        "an overlay weighted answer sets RA"
    );
    assert_eq!(message.answers.len(), 1);
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))
    );
    let outcome = capture.outcome().expect("outcome not captured");
    assert_eq!(
        outcome.xdp_admission,
        Some(XdpAdmission::Rejected),
        "an overlay weighted answer still bypasses the XDP cache"
    );
    assert!(outcome.response_bytes.is_none());
}
