#![allow(clippy::disallowed_methods)]

//! Cross-feature matrix at the handler boundary: view selection x EDNS shape x
//! RRL verdict. Each row asserts the contract's interaction clauses rather
//! than re-testing one feature in isolation:
//!
//! - the view is fixed from the source address and stamped on the XDP payload
//!   key even when RRL drops or truncates the response;
//! - only a plain query or one clean OPT produces an XDP cache payload, and the
//!   payload carries the selected view's answer;
//! - RRL keys on the masked client prefix and category, not the view, and an
//!   enforcing verdict never produces cache bytes while `log_only` still does;
//! - a slipped `TC=1` response keeps the original flags and echoes OPT.

use async_trait::async_trait;
use doggy_dns_basic::rrl::RrlConfig;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::security::Rrl;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::{
    Middleware, MiddlewareAction, RequestOutcome, RrlAction, RrlCategory, XdpAdmission,
    XdpCacheShape,
};
use doggy_dns_testutil::CapturingHandler;
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::{A, opt::EdnsOption};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler, RequestInfo};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

const NAME: &str = "www.example.com.";
const DEFAULT_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const CITY_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
const OTHER_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

/// Answers one address per view so a payload leak or a mis-keyed cache entry
/// shows up as the wrong address.
struct ViewAddressAuthority {
    city: Option<u32>,
}

impl ViewAddressAuthority {
    fn address_for(&self, view: u32) -> Ipv4Addr {
        if view == DEFAULT_VIEW_ID {
            DEFAULT_IP
        } else if Some(view) == self.city {
            CITY_IP
        } else {
            OTHER_IP
        }
    }
}

#[async_trait]
impl AuthorityHandler for ViewAddressAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, hickory_server::zone_handler::LookupError> {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers: vec![Record::from_rdata(
                Name::from_str(NAME).expect("valid name"),
                60,
                RData::A(A(self.address_for(view))),
            )]
            .into(),
            additionals: Vec::new().into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

struct OutcomeCapture {
    outcome: Mutex<Option<RequestOutcome>>,
}

impl OutcomeCapture {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(None),
        })
    }

    fn take(&self) -> RequestOutcome {
        self.outcome
            .lock()
            .expect("outcome lock")
            .take()
            .expect("middleware outcome captured")
    }
}

impl Middleware for OutcomeCapture {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, outcome: &RequestOutcome) {
        *self.outcome.lock().expect("outcome lock") = Some(outcome.clone());
    }
}

fn chain(views: &ViewCatalog) -> Arc<AuthorityChain> {
    let authority = ViewAddressAuthority {
        city: views.id("city"),
    };
    Arc::new(AuthorityChain::new(vec![(
        "view-address".to_string(),
        Arc::new(authority) as Arc<dyn AuthorityHandler>,
    )]))
}

fn handler(
    views: Arc<ViewCatalog>,
    rrl: Arc<Rrl>,
    capture: Arc<OutcomeCapture>,
) -> DoggyDnsHandler {
    DoggyDnsHandler::new(
        vec![capture as Arc<dyn Middleware>],
        chain(&views),
        true,
        AnswerRotation::new(false),
    )
    .with_views(views)
    .with_rrl(rrl)
}

fn request(domain: &str, src: SocketAddr, edns: Option<Edns>) -> Request {
    let mut message = Message::new(1, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str(domain).expect("valid name"));
    query.set_query_type(RecordType::A);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }
    Request::from_bytes(
        message.to_vec().expect("encode request"),
        src,
        Protocol::Udp,
    )
    .expect("parse request")
}

fn client(ip: [u8; 4]) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), 53000)
}

fn single_view_catalog() -> Arc<ViewCatalog> {
    Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("compile views"),
    )
}

fn clean_edns(payload: u16, dnssec_ok: bool) -> Edns {
    let mut edns = Edns::new();
    edns.set_max_payload(payload);
    edns.set_dnssec_ok(dnssec_ok);
    edns
}

fn parse(bytes: &[u8]) -> Message {
    Message::from_vec(bytes).expect("cached payload parses as DNS")
}

fn answer_address(message: &Message) -> Ipv4Addr {
    message
        .answers
        .iter()
        .find_map(|record| match &record.data {
            RData::A(A(ip)) => Some(*ip),
            _ => None,
        })
        .expect("an A answer")
}

fn ends_with_clean_opt(bytes: &[u8], payload: u16, dnssec_ok: bool) -> bool {
    if bytes.len() < 11 {
        return false;
    }
    let opt = &bytes[bytes.len() - 11..];
    let flags = u16::from_be_bytes([opt[7], opt[8]]);
    opt[0] == 0
        && opt[1..3] == 41u16.to_be_bytes()
        && opt[3..5] == payload.to_be_bytes()
        && opt[5] == 0
        && opt[6] == 0
        && flags == if dnssec_ok { 0x8000 } else { 0 }
        && opt[9..11] == [0, 0]
}

#[derive(Clone, Copy)]
enum EdnsCase {
    Plain,
    CleanOpt,
    DnssecOk,
    WithOption,
    VersionOne,
}

impl EdnsCase {
    fn label(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::CleanOpt => "clean-opt",
            Self::DnssecOk => "do=1",
            Self::WithOption => "edns-option",
            Self::VersionOne => "edns-version-1",
        }
    }

    fn request_edns(self) -> Option<Edns> {
        match self {
            Self::Plain => None,
            Self::CleanOpt => Some(clean_edns(1232, false)),
            Self::DnssecOk => Some(clean_edns(1232, true)),
            Self::WithOption => {
                let mut edns = clean_edns(1232, false);
                edns.options_mut()
                    .insert(EdnsOption::Unknown(65001, vec![1, 2, 3]));
                Some(edns)
            }
            Self::VersionOne => {
                let mut edns = clean_edns(1232, false);
                edns.set_version(1);
                Some(edns)
            }
        }
    }

    fn cacheable(self) -> bool {
        matches!(self, Self::Plain | Self::CleanOpt)
    }
}

#[tokio::test]
async fn view_x_edns_matrix_pins_selection_and_xdp_payload_shape() {
    let views = single_view_catalog();
    let city = views.id("city").expect("city view exists");
    let rrl = Rrl::new(RrlConfig::default()).expect("disabled rrl compiles");
    let cases = [
        (
            [192, 0, 2, 10],
            DEFAULT_VIEW_ID,
            DEFAULT_IP,
            "default source",
        ),
        ([10, 1, 2, 3], city, CITY_IP, "city source"),
    ];
    let edns_cases = [
        EdnsCase::Plain,
        EdnsCase::CleanOpt,
        EdnsCase::DnssecOk,
        EdnsCase::WithOption,
        EdnsCase::VersionOne,
    ];

    for (source, expected_view, expected_ip, source_label) in cases {
        for edns_case in edns_cases {
            let capture = OutcomeCapture::new();
            let handler = handler(Arc::clone(&views), Arc::clone(&rrl), Arc::clone(&capture));
            let reply = CapturingHandler::new();

            let sent = handler
                .handle_request::<_, TokioTime>(
                    &request(NAME, client(source), edns_case.request_edns()),
                    reply.clone(),
                )
                .await;
            let message = reply.message().unwrap_or_else(|| {
                panic!("{source_label}/{} produced no reply", edns_case.label())
            });

            if matches!(edns_case, EdnsCase::VersionOne) {
                assert_eq!(
                    u16::from(message.metadata.response_code),
                    u16::from(ResponseCode::BADVERS),
                    "{source_label}/{}: wire RCODE is BADVERS (16, parsed back as BADSIG)",
                    edns_case.label()
                );
                assert!(
                    message.edns.is_some(),
                    "{source_label}/{}: BADVERS carries OPT",
                    edns_case.label()
                );
                // BADVERS returns before before_request, so no middleware
                // outcome is reported for this early refusal.
                assert!(capture.outcome.lock().expect("outcome lock").is_none());
                continue;
            }

            let outcome = capture.take();

            match (edns_case.cacheable(), outcome.xdp_admission) {
                (true, Some(XdpAdmission::Admitted(admission))) => {
                    let expected_shape = match edns_case {
                        EdnsCase::Plain => XdpCacheShape::Plain,
                        EdnsCase::CleanOpt => XdpCacheShape::Edns,
                        _ => unreachable!("only plain and clean OPT are cacheable"),
                    };
                    assert_eq!(
                        admission.shape,
                        expected_shape,
                        "{source_label}/{}: recorded admission shape",
                        edns_case.label()
                    );
                }
                (true, other) => panic!(
                    "{source_label}/{}: cacheable request must record Admitted, got {other:?}",
                    edns_case.label()
                ),
                (false, Some(XdpAdmission::Rejected)) => {}
                (false, other) => panic!(
                    "{source_label}/{}: uncacheable request must record Rejected, got {other:?}",
                    edns_case.label()
                ),
            }

            assert_eq!(sent.response_code, ResponseCode::NoError);
            assert_eq!(
                answer_address(&message),
                expected_ip,
                "{source_label}/{}: answer belongs to the selected view",
                edns_case.label()
            );
            assert_eq!(
                outcome.xdp_view_id,
                expected_view,
                "{source_label}/{}: outcome carries the selected view",
                edns_case.label()
            );

            match (edns_case.cacheable(), &outcome.response_bytes) {
                (true, Some(bytes)) => {
                    let payload = parse(bytes);
                    assert_eq!(
                        answer_address(&payload),
                        expected_ip,
                        "{source_label}/{}: cached payload carries the view's answer",
                        edns_case.label()
                    );
                    assert_eq!(payload.metadata.response_code, ResponseCode::NoError);
                    match edns_case {
                        EdnsCase::Plain => assert!(
                            !ends_with_clean_opt(bytes, 1232, false),
                            "a plain request must not cache an OPT trailer"
                        ),
                        EdnsCase::CleanOpt => assert!(
                            ends_with_clean_opt(bytes, 1232, false),
                            "a clean OPT request caches the echoed OPT"
                        ),
                        _ => unreachable!("only plain and clean OPT are cacheable"),
                    }
                }
                (true, None) => panic!(
                    "{source_label}/{}: cacheable request produced no payload",
                    edns_case.label()
                ),
                (false, Some(_)) => panic!(
                    "{source_label}/{}: uncacheable request produced a payload",
                    edns_case.label()
                ),
                (false, None) => {
                    if matches!(edns_case, EdnsCase::DnssecOk) {
                        let echoed = message.edns.as_ref().expect("DO=1 request echoes OPT");
                        assert!(echoed.flags().dnssec_ok);
                    }
                    if matches!(edns_case, EdnsCase::WithOption) {
                        let echoed = message.edns.as_ref().expect("option request echoes OPT");
                        assert_eq!(
                            echoed.options().as_ref().len(),
                            0,
                            "request options are not echoed"
                        );
                    }
                }
            }
        }
    }
}

fn sparse_view_catalog() -> Arc<ViewCatalog> {
    // city and other overlap the same /24 but select different views: longest
    // prefix wins (10.2.0.5/32 over 10.2.0.0/24), while RRL still masks both
    // sources to the same /24 bucket.
    Arc::new(
        ViewCatalog::compile(&[
            ViewConfig {
                name: "city".into(),
                match_clients: vec!["10.2.0.5/32".into()],
            },
            ViewConfig {
                name: "other".into(),
                match_clients: vec!["10.2.0.0/24".into()],
            },
        ])
        .expect("compile overlapping views"),
    )
}

fn rrl_config(slip: u32, log_only: bool) -> RrlConfig {
    RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 1,
        slip,
        log_only,
        ..RrlConfig::default()
    }
}

#[tokio::test]
async fn view_x_rrl_matrix_keys_the_bucket_by_prefix_not_view() {
    let views = sparse_view_catalog();
    let city = views.id("city").expect("city view exists");
    let other = views.id("other").expect("other view exists");
    let capture = OutcomeCapture::new();
    let handler = handler(
        Arc::clone(&views),
        Rrl::new(rrl_config(0, false)).expect("rrl compiles"),
        Arc::clone(&capture),
    );

    // First query consumes the /24 bucket for the positive category.
    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request(NAME, client([10, 2, 0, 5]), None), first.clone())
        .await;
    let first_message = first.message().expect("first response is served");
    assert_eq!(answer_address(&first_message), CITY_IP);
    let first_outcome = capture.take();
    assert_eq!(first_outcome.xdp_view_id, city);
    assert!(first_outcome.rrl.is_none());
    assert!(first_outcome.response_bytes.is_some());

    // A different view in the same /24 shares the bucket and is dropped, yet
    // the outcome still names its own view and carries no cache payload.
    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request(NAME, client([10, 2, 0, 6]), None), second.clone())
        .await;
    assert!(second.message().is_none(), "over-limit response is dropped");
    let second_outcome = capture.take();
    assert_eq!(second_outcome.xdp_view_id, other);
    assert_eq!(
        second_outcome
            .rrl
            .map(|limited| (limited.category, limited.action, limited.log_only)),
        Some((RrlCategory::Positive, RrlAction::Drop, false))
    );
    assert!(
        second_outcome.response_bytes.is_none(),
        "a dropped response must never be cached"
    );

    // A different /24 is a different bucket and is served normally.
    let third = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request(NAME, client([10, 2, 1, 5]), None), third.clone())
        .await;
    assert_eq!(
        answer_address(&third.message().expect("other /24 is served")),
        DEFAULT_IP
    );
    let third_outcome = capture.take();
    assert_eq!(third_outcome.xdp_view_id, DEFAULT_VIEW_ID);
    assert!(third_outcome.response_bytes.is_some());
}

#[tokio::test]
async fn clean_opt_x_edns_is_echoed_on_a_slipped_response_and_never_cached() {
    for (edns, payload, dnssec_ok) in [
        (clean_edns(1232, false), 1232u16, false),
        (clean_edns(4096, true), 4096u16, true),
    ] {
        let views = sparse_view_catalog();
        let other = views.id("other").expect("other view exists");
        let capture = OutcomeCapture::new();
        let handler = handler(
            Arc::clone(&views),
            Rrl::new(rrl_config(1, false)).expect("rrl compiles"),
            Arc::clone(&capture),
        );

        let first = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request(NAME, client([10, 2, 0, 5]), Some(edns.clone())),
                first.clone(),
            )
            .await;
        assert!(first.message().is_some());
        let _ = capture.take();

        let second = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request(NAME, client([10, 2, 0, 6]), Some(edns)),
                second.clone(),
            )
            .await;
        let message = second.message().expect("slip sends a truncated response");
        assert!(message.metadata.truncation, "slip sets TC");
        assert_eq!(message.metadata.response_code, ResponseCode::NoError);
        assert!(message.metadata.authoritative);
        assert!(!message.metadata.recursion_available);
        assert!(
            message.answers.is_empty(),
            "a slip carries no answer records"
        );
        assert!(message.authorities.is_empty());

        let echoed = message.edns.as_ref().expect("the request's OPT is echoed");
        assert_eq!(echoed.max_payload(), payload);
        assert_eq!(echoed.flags().dnssec_ok, dnssec_ok);

        let outcome = capture.take();
        assert_eq!(outcome.xdp_view_id, other);
        assert_eq!(
            outcome
                .rrl
                .map(|limited| (limited.category, limited.action, limited.log_only)),
            Some((RrlCategory::Positive, RrlAction::Truncate, false))
        );
        assert!(
            outcome.response_bytes.is_none(),
            "a truncated response must never be cached"
        );
    }
}

#[tokio::test]
async fn log_only_x_edns_still_sends_and_caches_the_view_answer() {
    let views = sparse_view_catalog();
    let other = views.id("other").expect("other view exists");
    let capture = OutcomeCapture::new();
    let handler = handler(
        Arc::clone(&views),
        Rrl::new(rrl_config(0, true)).expect("log-only rrl compiles"),
        Arc::clone(&capture),
    );

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request(NAME, client([10, 2, 0, 5]), Some(clean_edns(1232, false))),
            first.clone(),
        )
        .await;
    let _ = capture.take();

    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request(NAME, client([10, 2, 0, 6]), Some(clean_edns(1232, false))),
            second.clone(),
        )
        .await;
    let message = second.message().expect("log_only still sends the response");
    assert_eq!(answer_address(&message), OTHER_IP);

    let outcome = capture.take();
    assert_eq!(outcome.xdp_view_id, other);
    assert_eq!(outcome.xdp_rrl_category, Some(RrlCategory::Positive));
    assert_eq!(
        outcome
            .rrl
            .map(|limited| (limited.action, limited.log_only)),
        Some((RrlAction::Drop, true))
    );
    let bytes = outcome
        .response_bytes
        .expect("log_only sends and caches the normal response");
    assert!(ends_with_clean_opt(&bytes, 1232, false));
    assert_eq!(answer_address(&parse(&bytes)), OTHER_IP);
}
