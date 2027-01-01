#![allow(clippy::disallowed_methods)]

//! Response Rate Limiting (RRL) on client UDP paths.
//!
//! The limiter keys on the masked client address and the response category, so
//! a spoofed-source amplification burst is bounded per /24 (IPv4) or /56 (IPv6)
//! without touching TCP or the in-process refresh path.

use doggy_dns_basic::rrl::{CompiledRrl, RrlConfig};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, resolve_in_process};
use doggy_dns_core::security::{Rrl, RrlKernelSink};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome, RrlAction, RrlCategory};
use doggy_dns_testutil::{
    CapturingHandler, MockZoneHandler, authoritative_authority, external_authority, test_soa,
};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::{A, NS};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::server::{Request, RequestHandler, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneType,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;

const ZONE: &str = "example.com.";
const NAME: &str = "www.example.com.";

/// One UDP/TCP query from an explicit source address.
fn request_from(domain: &str, src: SocketAddr, protocol: Protocol) -> Request {
    request_from_with_edns(domain, src, protocol, None)
}

fn request_from_with_edns(
    domain: &str,
    src: SocketAddr,
    protocol: Protocol,
    edns: Option<Edns>,
) -> Request {
    let mut message = Message::new(1, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str(domain).unwrap());
    query.set_query_type(RecordType::A);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }
    let bytes = message.to_vec().unwrap();
    Request::from_bytes(bytes, src, protocol).unwrap()
}

fn client(ip: [u8; 4]) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), 53000)
}

fn positive_chain() -> Arc<AuthorityChain> {
    let mock = MockZoneHandler::new(ZoneType::Primary, ZONE, |name, _, _, _| {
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
        authoritative_authority(mock, test_soa(ZONE, 60), 60),
    )]))
}

fn nxdomain_chain() -> Arc<AuthorityChain> {
    let mock = MockZoneHandler::new(ZoneType::Primary, ZONE, |_, _, _, _| {
        LookupControlFlow::Break(Err(
            hickory_server::zone_handler::LookupError::ResponseCode(ResponseCode::NXDomain),
        ))
    });
    Arc::new(AuthorityChain::new(vec![(
        "test".to_string(),
        authoritative_authority(mock, test_soa(ZONE, 60), 60),
    )]))
}

fn nodata_chain() -> Arc<AuthorityChain> {
    let mock = MockZoneHandler::new(ZoneType::Primary, ZONE, |_, _, _, _| {
        LookupControlFlow::Break(Err(hickory_server::zone_handler::LookupError::NameExists))
    });
    Arc::new(AuthorityChain::new(vec![(
        "test".to_string(),
        authoritative_authority(mock, test_soa(ZONE, 60), 60),
    )]))
}

fn recursive_chain() -> Arc<AuthorityChain> {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |name, _, _, _| {
        let record = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![record]),
            None,
        )))
    });
    Arc::new(AuthorityChain::new(vec![(
        "native".to_string(),
        external_authority(mock),
    )]))
}

/// An authority that delegates `sub.example.com.`, the shape a referral has to
/// be charged as its own category.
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
                Name::from_str("sub.example.com.").expect("valid delegation owner"),
                60,
                RData::NS(NS(
                    Name::from_str("ns1.sub.example.com.").expect("valid nameserver")
                )),
            )]
            .into(),
            additionals: vec![Record::from_rdata(
                Name::from_str("ns1.sub.example.com.").expect("valid nameserver"),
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

fn referral_chain() -> Arc<AuthorityChain> {
    Arc::new(AuthorityChain::new(vec![(
        "test".to_string(),
        Arc::new(ReferralHandler) as Arc<dyn AuthorityHandler>,
    )]))
}

/// An authoritative backend that reports `NXDOMAIN` on the error channel as a
/// resolver-shaped `NetError`, the one path that bypasses `AuthorityResponse`.
struct NetErrorNegativeHandler;

#[async_trait::async_trait]
impl AuthorityHandler for NetErrorNegativeHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse> {
        let mut query = Query::new();
        query.set_name(Name::from(name.clone()));
        query.set_query_type(record_type);
        let error = NetError::Dns(DnsError::NoRecordsFound(NoRecords::new(
            query,
            ResponseCode::NXDomain,
        )));
        LookupControlFlow::Break(Err(LookupError::NetError(error)))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

fn error_negative_chain() -> Arc<AuthorityChain> {
    Arc::new(AuthorityChain::new(vec![(
        "test".to_string(),
        Arc::new(NetErrorNegativeHandler) as Arc<dyn AuthorityHandler>,
    )]))
}

fn limiter(rate: u32, slip: u32) -> Arc<Rrl> {
    Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: rate,
        nodata_per_second: rate,
        nxdomain_per_second: rate,
        referral_per_second: rate,
        errors_per_second: rate,
        window_secs: 1,
        slip,
        ..RrlConfig::default()
    })
    .expect("test rrl config compiles")
}

fn handler(chain: Arc<AuthorityChain>, rrl: Arc<Rrl>) -> DoggyDnsHandler {
    DoggyDnsHandler::new(vec![], chain, false, AnswerRotation::new(false)).with_rrl(rrl)
}

#[derive(Default)]
struct OutcomeCapture {
    outcome: Mutex<Option<RequestOutcome>>,
}

impl OutcomeCapture {
    fn take(&self) -> Option<RequestOutcome> {
        self.outcome.lock().unwrap().clone()
    }
}

impl Middleware for OutcomeCapture {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, outcome: &RequestOutcome) {
        *self.outcome.lock().unwrap() = Some(outcome.clone());
    }
}

#[tokio::test]
async fn disabled_rrl_answers_every_positive() {
    // At this rate an enabled limiter would drop everything after the first
    // answer, so serving three proves `enabled = false` is what stops it.
    let rrl = Rrl::new(RrlConfig {
        enabled: false,
        positive_per_second: 1,
        window_secs: 1,
        ..RrlConfig::default()
    })
    .expect("disabled rrl config compiles");
    let handler = handler(positive_chain(), rrl);

    for index in 0..3 {
        let request = request_from(NAME, client([10, 0, 0, index]), Protocol::Udp);
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;
        let message = mock
            .message()
            .expect("a disabled limiter sends every answer");
        assert_eq!(message.answers.len(), 1);
    }
}

#[tokio::test]
async fn positive_answers_are_limited_per_ipv4_prefix() {
    let handler = handler(positive_chain(), limiter(1, 0));

    // First query consumes the only token.
    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            first.clone(),
        )
        .await;
    assert!(first.message().is_some(), "the first answer is served");

    // Same /24: over the limit, dropped.
    let shared = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 2]), Protocol::Udp),
            shared.clone(),
        )
        .await;
    assert!(
        shared.message().is_none(),
        "a second client in the same /24 is dropped"
    );

    // A different /24 has its own bucket.
    let other = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 1, 1]), Protocol::Udp),
            other.clone(),
        )
        .await;
    assert!(
        other.message().is_some(),
        "a different /24 is not charged for the first prefix"
    );
}

#[tokio::test]
async fn slip_sends_a_truncated_response_every_nth_over_limit() {
    let handler = handler(positive_chain(), limiter(1, 2));
    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.set_dnssec_ok(true);

    // 1: served, 2: dropped, 3: slipped (TC=1).
    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from_with_edns(
                NAME,
                client([10, 0, 0, 1]),
                Protocol::Udp,
                Some(edns.clone()),
            ),
            first.clone(),
        )
        .await;
    assert_eq!(first.message().expect("first is served").answers.len(), 1);

    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            second.clone(),
        )
        .await;
    assert!(
        second.message().is_none(),
        "the first over-limit response drops"
    );

    let third = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from_with_edns(NAME, client([10, 0, 0, 1]), Protocol::Udp, Some(edns)),
            third.clone(),
        )
        .await;
    let message = third
        .message()
        .expect("every second over-limit response slips");
    assert!(message.metadata.truncation, "slip sets TC");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(
        message.metadata.authoritative,
        "the authoritative flags are kept"
    );
    assert!(!message.metadata.recursion_available);
    assert!(
        message.answers.is_empty(),
        "a slip carries no answer records"
    );
    assert!(message.authorities.is_empty());
    let opt = message.edns.expect("the request's OPT is echoed");
    assert_eq!(opt.max_payload(), 1232);
    assert!(opt.flags().dnssec_ok);
}

/// Slip counts up to the threshold and resets on the truncation, matching the
/// kernel limiter. A runtime policy change therefore starts a fresh run from
/// zero instead of inheriting the old modulo phase.
#[test]
fn slip_counts_up_to_the_threshold_and_resets_on_truncate() {
    let rrl = limiter(1, 3);
    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(
        rrl.limit(ip, RrlCategory::Positive).is_none(),
        "the first answer is served"
    );

    let action = |rrl: &Rrl| {
        rrl.limit(ip, RrlCategory::Positive)
            .expect("over the limit")
            .action
    };
    assert_eq!(action(&rrl), RrlAction::Drop, "over_limit = 1");
    assert_eq!(action(&rrl), RrlAction::Drop, "over_limit = 2");
    assert_eq!(
        action(&rrl),
        RrlAction::Truncate,
        "over_limit = slip resets"
    );

    rrl.set(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 1,
        slip: 2,
        ..RrlConfig::default()
    })
    .expect("replacement slip config compiles");

    assert_eq!(
        action(&rrl),
        RrlAction::Drop,
        "a fresh run after the reset starts at one"
    );
    assert_eq!(
        action(&rrl),
        RrlAction::Truncate,
        "the second over-limit response reaches the new slip threshold"
    );
}

/// Simulated slips still count as logged verdicts, never actual truncations.
#[test]
fn log_only_with_slip_never_reports_an_actual_truncation() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 1,
        log_only: true,
        ..RrlConfig::default()
    })
    .expect("log-only slip config compiles");
    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    assert!(rrl.limit(ip, RrlCategory::Positive).is_none());

    for run in 1..=3 {
        let limited = rrl
            .limit(ip, RrlCategory::Positive)
            .expect("over the limit");
        assert!(limited.log_only);
        assert_eq!(
            limited.action,
            RrlAction::Drop,
            "log_only never reports a truncation (run {run})"
        );
    }
    let status = rrl.status();
    assert_eq!(status.over_limit, 3);
    assert_eq!(status.logged, 3);
    assert_eq!(status.dropped, 0, "log_only does not enforce drops");
    assert_eq!(status.truncated, 0);
}

#[tokio::test]
async fn exempt_clients_are_never_limited() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        exempt_clients: vec!["10.0.0.0/24".to_string()],
        ..RrlConfig::default()
    })
    .expect("exempt config compiles");
    let handler = handler(positive_chain(), rrl);

    for index in 0..3 {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, index]), Protocol::Udp),
                mock.clone(),
            )
            .await;
        assert!(mock.message().is_some(), "exempt client {index} is served");
    }
}

#[tokio::test]
async fn tcp_is_not_limited() {
    let handler = handler(positive_chain(), limiter(1, 0));

    for _ in 0..3 {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, 1]), Protocol::Tcp),
                mock.clone(),
            )
            .await;
        assert!(
            mock.message().is_some(),
            "TCP answers are never rate limited"
        );
    }
}

#[tokio::test]
async fn nxdomain_and_nodata_have_separate_buckets() {
    // One limiter for both chains: the buckets key on category, not on the
    // handler that produced the answer.
    let rrl = limiter(1, 0);
    let nx = handler(nxdomain_chain(), rrl.clone());
    let first = CapturingHandler::new();
    nx.handle_request::<_, TokioTime>(
        &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
        first.clone(),
    )
    .await;
    assert_eq!(first.response_code(), Some(ResponseCode::NXDomain));

    let second = CapturingHandler::new();
    nx.handle_request::<_, TokioTime>(
        &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
        second.clone(),
    )
    .await;
    assert!(
        second.message().is_none(),
        "the NXDOMAIN bucket is exhausted"
    );

    // A NODATA for the same prefix is a different category, so it still has
    // its own token; the second one then exhausts that bucket.
    let nodata = handler(nodata_chain(), rrl);
    let first_nodata = CapturingHandler::new();
    nodata
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            first_nodata.clone(),
        )
        .await;
    assert_eq!(
        first_nodata.response_code(),
        Some(ResponseCode::NoError),
        "NODATA has its own bucket"
    );

    let second_nodata = CapturingHandler::new();
    nodata
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            second_nodata.clone(),
        )
        .await;
    assert!(
        second_nodata.message().is_none(),
        "the NODATA bucket is exhausted too"
    );
}

#[tokio::test]
async fn log_only_counts_without_dropping() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        log_only: true,
        ..RrlConfig::default()
    })
    .expect("log-only config compiles");
    let capture = Arc::new(OutcomeCapture::default());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        positive_chain(),
        false,
        AnswerRotation::new(false),
    )
    .with_rrl(rrl);

    for _ in 0..2 {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
                mock.clone(),
            )
            .await;
        assert!(
            mock.message().is_some(),
            "log_only never suppresses a response"
        );
    }

    let outcome = capture.take().expect("outcome captured");
    let limited = outcome.rrl.expect("the second response is over the limit");
    assert_eq!(limited.category, RrlCategory::Positive);
    assert_eq!(limited.action, RrlAction::Drop);
    assert!(limited.log_only);
}

#[tokio::test]
async fn a_limited_response_is_not_cached_for_xdp() {
    let rrl = limiter(1, 0);
    let capture = Arc::new(OutcomeCapture::default());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        positive_chain(),
        true,
        AnswerRotation::new(false),
    )
    .with_rrl(rrl);

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            first.clone(),
        )
        .await;
    assert!(
        capture
            .take()
            .expect("first outcome")
            .response_bytes
            .is_some(),
        "the served answer is cacheable"
    );

    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            second.clone(),
        )
        .await;
    assert!(second.message().is_none());
    let outcome = capture.take().expect("second outcome");
    assert_eq!(
        outcome.rrl.map(|limited| limited.category),
        Some(RrlCategory::Positive)
    );
    assert!(
        outcome.response_bytes.is_none(),
        "a rate-limited response must not enter the XDP cache"
    );
}

#[tokio::test]
async fn a_truncated_limited_response_is_not_cached_for_xdp() {
    let capture = Arc::new(OutcomeCapture::default());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        positive_chain(),
        true,
        AnswerRotation::new(false),
    )
    .with_rrl(limiter(1, 2));

    // 1: served, 2: dropped, 3: truncated.
    for _ in 0..2 {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
                mock,
            )
            .await;
    }

    let third = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            third.clone(),
        )
        .await;
    let message = third.message().expect("the slip response is sent");
    assert!(message.metadata.truncation);
    let outcome = capture.take().expect("third outcome");
    assert_eq!(
        outcome.rrl.map(|limited| limited.action),
        Some(RrlAction::Truncate)
    );
    assert!(
        outcome.response_bytes.is_none(),
        "a truncated RRL response must not enter the XDP cache"
    );
}

#[tokio::test]
async fn an_authoritative_negative_on_the_error_channel_is_limited() {
    let handler = handler(error_negative_chain(), limiter(1, 0));

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            first.clone(),
        )
        .await;
    assert_eq!(
        first.response_code(),
        Some(ResponseCode::NXDomain),
        "the error-channel NXDOMAIN is still answered"
    );

    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 2]), Protocol::Udp),
            second.clone(),
        )
        .await;
    assert!(
        second.message().is_none(),
        "an authoritative NXDOMAIN on the error channel is charged"
    );
}

#[tokio::test]
async fn early_errors_have_a_separate_budget() {
    let handler = handler(positive_chain(), limiter(1, 0));

    for i in 0..3 {
        let mut message = Message::new(1, MessageType::Query, OpCode::Notify);
        message.metadata.recursion_desired = true;
        let mut query = Query::new();
        query.set_name(Name::from_str(NAME).expect("valid name"));
        query.set_query_type(RecordType::A);
        message.add_query(query);
        let request = Request::from_bytes(
            message.to_vec().expect("serializes"),
            client([10, 0, 0, 1]),
            Protocol::Udp,
        )
        .expect("valid request");
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;
        assert_eq!(
            mock.response_code(),
            (i == 0).then_some(ResponseCode::NotImp)
        );
    }

    let served = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            served.clone(),
        )
        .await;
    assert!(
        served.message().is_some(),
        "early refusals must not spend the positive bucket"
    );
}

#[tokio::test]
async fn the_in_process_refresh_path_bypasses_rrl() {
    let handler = handler(positive_chain(), limiter(1, 0));

    for _ in 0..3 {
        let resolution = resolve_in_process(
            &handler,
            &Name::from_str(NAME).expect("valid name"),
            RecordType::A,
            None,
        )
        .await;
        assert_eq!(resolution.rcode, ResponseCode::NoError);
        assert_eq!(resolution.answers.len(), 1, "refresh is never limited");
    }
}

#[tokio::test]
async fn referral_answers_are_limited() {
    let handler = handler(referral_chain(), limiter(1, 0));

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("www.sub.example.com.", client([10, 0, 0, 1]), Protocol::Udp),
            first.clone(),
        )
        .await;
    assert_eq!(
        first
            .message()
            .expect("the first referral is served")
            .authorities
            .len(),
        1
    );

    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("www.sub.example.com.", client([10, 0, 0, 2]), Protocol::Udp),
            second.clone(),
        )
        .await;
    assert!(
        second.message().is_none(),
        "a referral is an amplification surface and shares the prefix bucket"
    );
}

#[test]
fn ipv6_prefixes_share_a_bucket_per_56() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("ipv6 rrl config compiles");

    let first = IpAddr::V6("2001:db8:0:101::1".parse::<Ipv6Addr>().expect("valid v6"));
    let same_prefix = IpAddr::V6("2001:db8:0:1ff::1".parse::<Ipv6Addr>().expect("valid v6"));
    let other_prefix = IpAddr::V6("2001:db8:0:200::1".parse::<Ipv6Addr>().expect("valid v6"));

    assert!(
        rrl.limit(first, RrlCategory::Positive).is_none(),
        "the first answer consumes the token"
    );
    assert!(
        rrl.limit(same_prefix, RrlCategory::Positive).is_some(),
        "two addresses in one /56 share the bucket"
    );
    assert!(
        rrl.limit(other_prefix, RrlCategory::Positive).is_none(),
        "a different /56 has its own bucket"
    );
}

/// An IPv4-mapped IPv6 source is the same client as its plain IPv4 form, so a
/// dual-stack listener cannot be used to double a prefix's allowance.
#[test]
fn ipv4_mapped_sources_share_the_ipv4_bucket() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("ipv4-mapped rrl config compiles");

    let plain = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    let mapped = IpAddr::V6(
        "::ffff:10.0.0.2"
            .parse::<Ipv6Addr>()
            .expect("valid mapped address"),
    );

    assert!(rrl.limit(plain, RrlCategory::Positive).is_none());
    assert!(
        rrl.limit(mapped, RrlCategory::Positive).is_some(),
        "a mapped address must not open a second bucket for the same /24"
    );
}

/// At the cap a bucket is evicted, so the table is bounded and a prefix that
/// was evicted starts clean instead of staying over the limit forever.
#[test]
fn the_table_evicts_instead_of_growing_past_its_cap() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        max_table_size: 1,
        ..RrlConfig::default()
    })
    .expect("tiny-table rrl config compiles");

    let a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    let b = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1));

    assert!(rrl.limit(a, RrlCategory::Positive).is_none());
    assert!(
        rrl.limit(a, RrlCategory::Positive).is_some(),
        "the bucket for 10.0.0.0/24 is exhausted"
    );
    assert!(
        rrl.limit(b, RrlCategory::Positive).is_none(),
        "a second /24 evicts the first bucket instead of growing the table"
    );
    assert!(
        rrl.limit(a, RrlCategory::Positive).is_none(),
        "the evicted /24 starts a fresh bucket"
    );
}

#[tokio::test]
async fn an_answered_response_carries_its_xdp_rrl_category() {
    // The category is stamped even while RRL is disabled, so a later `set_rrl`
    // can charge XDP entries written before it was switched on.
    let rrl = Rrl::new(RrlConfig {
        enabled: false,
        ..RrlConfig::default()
    })
    .expect("disabled rrl config compiles");
    let capture = Arc::new(OutcomeCapture::default());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone()],
        positive_chain(),
        false,
        AnswerRotation::new(false),
    )
    .with_rrl(rrl);

    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            CapturingHandler::new(),
        )
        .await;

    assert_eq!(
        capture
            .take()
            .expect("the middleware saw the response")
            .xdp_rrl_category,
        Some(RrlCategory::Positive)
    );
}

#[tokio::test]
async fn only_udp_responses_carry_the_xdp_rrl_category() {
    // The category is the replay bucket for cached UDP replies. TCP, DoT and
    // DoH never enter the UDP-only XDP cache, so stamping them would only make
    // the cache middleware reparse a request it can never admit.
    for (chain, protocol, expected) in [
        (positive_chain(), Protocol::Udp, Some(RrlCategory::Positive)),
        (positive_chain(), Protocol::Tcp, None),
        (positive_chain(), Protocol::Tls, None),
        (positive_chain(), Protocol::Https, None),
        (
            error_negative_chain(),
            Protocol::Udp,
            Some(RrlCategory::NxDomain),
        ),
        (error_negative_chain(), Protocol::Tcp, None),
        (error_negative_chain(), Protocol::Tls, None),
        (error_negative_chain(), Protocol::Https, None),
    ] {
        let capture = Arc::new(OutcomeCapture::default());
        let handler = DoggyDnsHandler::new(
            vec![capture.clone()],
            chain,
            true,
            AnswerRotation::new(false),
        );

        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, 1]), protocol),
                CapturingHandler::new(),
            )
            .await;

        assert_eq!(
            capture
                .take()
                .expect("the middleware saw the response")
                .xdp_rrl_category,
            expected,
            "{protocol:?} category"
        );
    }
}

#[test]
fn runtime_set_and_reset_replace_the_policy() {
    let rrl = limiter(1, 0);
    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    assert!(rrl.limit(ip, RrlCategory::Positive).is_none());
    assert!(rrl.limit(ip, RrlCategory::Positive).is_some());
    let status = rrl.status();
    assert_eq!(status.over_limit, 1);
    assert_eq!(status.dropped, 1);

    rrl.set(RrlConfig {
        enabled: false,
        ..RrlConfig::default()
    })
    .expect("disabled policy compiles");
    assert!(
        rrl.limit(ip, RrlCategory::Positive).is_none(),
        "a disabled replacement stops charging immediately"
    );
    assert!(!rrl.status().config.enabled);

    rrl.reset();
    assert!(rrl.status().config.enabled);
    assert_eq!(
        rrl.status().over_limit,
        1,
        "reset keeps the cumulative counters"
    );
}

#[test]
fn re_enable_and_window_change_reset_the_userspace_budgets() {
    let rrl = limiter(1, 0);
    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    assert!(rrl.limit(ip, RrlCategory::Positive).is_none());
    assert!(rrl.limit(ip, RrlCategory::Positive).is_some());

    rrl.set(RrlConfig {
        enabled: false,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("disabled policy compiles");
    rrl.set(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("re-enabled policy compiles");
    assert!(
        rrl.limit(ip, RrlCategory::Positive).is_none(),
        "re-enabling starts every budget full, matching the XDP reset"
    );
    assert!(rrl.limit(ip, RrlCategory::Positive).is_some());

    rrl.set(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 2,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("window change compiles");
    assert!(
        rrl.limit(ip, RrlCategory::Positive).is_none(),
        "a window change resets the userspace budget, matching the XDP reset"
    );
}

#[test]
fn set_and_reset_sync_the_kernel_sink() {
    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<bool>>);

    impl RrlKernelSink for RecordingSink {
        fn apply(&self, policy: &CompiledRrl) -> Result<(), String> {
            self.0.lock().unwrap().push(policy.config().enabled);
            Ok(())
        }
    }

    let rrl = Rrl::new(RrlConfig::default()).expect("default rrl config compiles");
    let sink = Arc::new(RecordingSink::default());
    rrl.attach_kernel(sink.clone());

    rrl.set(RrlConfig {
        enabled: true,
        ..RrlConfig::default()
    })
    .expect("enabled policy compiles");
    rrl.reset();

    assert_eq!(*sink.0.lock().unwrap(), vec![true, false]);
}

#[test]
fn runtime_shrink() {
    let mut cfg = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 0,
        max_table_size: 4,
        ..RrlConfig::default()
    };
    let rrl = Rrl::new(cfg.clone()).expect("valid policy");
    let limit = |i| {
        rrl.limit(
            IpAddr::V4(Ipv4Addr::new(10, 0, i, 1)),
            RrlCategory::Positive,
        )
        .is_some()
    };
    for i in 0..4 {
        assert!(!limit(i));
    }
    cfg.max_table_size = 1;
    rrl.set(cfg).expect("smaller cap");
    let retained = (0..4).filter(|&i| limit(i)).count();
    assert!(retained <= 1);
}

#[test]
fn fractional_cpu_rate_is_preserved_after_one_window() {
    use doggy_dns_xdp_abi::{RRL_TOKEN_SCALE, rrl_refill};
    // One response/s split across eight CPUs. The minimum burst size is one reply.
    let rate = RRL_TOKEN_SCALE / 8;
    let window_ns = 1_000_000_000;
    let (tokens, _) = rrl_refill(0, 0, window_ns, rate, window_ns, RRL_TOKEN_SCALE);
    assert_eq!(
        tokens, rate,
        "one second must add only one eighth of a token"
    );
}

#[tokio::test]
async fn udp_accounting() {
    use doggy_dns_plugin::authority::ZoneAuthority;
    use doggy_dns_testutil::external_negative_soa;
    let overlay = MockZoneHandler::new(ZoneType::External, ".", |name, _, _, _| {
        let record = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 9))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![record]),
            None,
        )))
    });
    let chain = |plugin: Arc<dyn AuthorityHandler>| {
        Arc::new(AuthorityChain::new(vec![("test".to_owned(), plugin)]))
    };
    let failed = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    for (label, authority) in [
        ("authoritative", positive_chain()),
        ("NXDOMAIN", nxdomain_chain()),
        ("NODATA", nodata_chain()),
        ("referral", referral_chain()),
        ("resolver", recursive_chain()),
        (
            "overlay",
            chain(Arc::new(ZoneAuthority::overlay(Arc::new(overlay)))),
        ),
        (
            "resolver NXDOMAIN",
            chain(external_authority(external_negative_soa(
                ResponseCode::NXDomain,
            ))),
        ),
        (
            "resolver NODATA",
            chain(external_authority(external_negative_soa(
                ResponseCode::NoError,
            ))),
        ),
        ("SERVFAIL", chain(external_authority(failed))),
        ("REFUSED", Arc::new(AuthorityChain::new(vec![]))),
    ] {
        let rrl = limiter(1, 0);
        let capture = Arc::new(OutcomeCapture::default());
        let handler = DoggyDnsHandler::new(
            vec![capture.clone()],
            authority,
            true,
            AnswerRotation::new(false),
        )
        .with_rrl(rrl.clone());
        let req = request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp);
        let first = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&req, first.clone())
            .await;
        let outcome = capture.take().expect("first outcome");
        let second = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&req, second.clone())
            .await;
        if outcome.response_bytes.is_some() {
            assert!(outcome.xdp_rrl_category.is_some(), "{label}");
        }
        assert!(second.message().is_none(), "{label}");
        assert_eq!(rrl.status().over_limit, 1, "{label}");
        assert!(first.message().is_some());
    }
}

#[tokio::test]
async fn early_udp_accounting() {
    use doggy_dns_basic::acl::{AclAction, AclConfig};
    use doggy_dns_core::security::Acl;
    use doggy_dns_testutil::{dns_request, dns_request_with_opcode};
    let mut version_one = Edns::new();
    version_one.set_version(1);
    let empty = Message::new(1, MessageType::Query, OpCode::Query);
    let no_question = Request::from_bytes(
        empty.to_vec().expect("encode"),
        client([10, 0, 0, 1]),
        Protocol::Udp,
    )
    .expect("header");
    for (label, request, action) in [
        (
            "ACL refuse",
            dns_request(1, NAME, RecordType::A, None),
            Some(AclAction::Refuse),
        ),
        (
            "ACL drop",
            dns_request(1, NAME, RecordType::A, None),
            Some(AclAction::Drop),
        ),
        (
            "BADVERS",
            dns_request(1, NAME, RecordType::A, Some(version_one)),
            None,
        ),
        (
            "NOTIMP",
            dns_request_with_opcode(1, NAME, RecordType::A, None, OpCode::Notify),
            None,
        ),
        ("FORMERR", no_question, None),
        (
            "transfer",
            dns_request(1, NAME, RecordType::AXFR, None),
            None,
        ),
    ] {
        let acl = Acl::new(AclConfig {
            enabled: action.is_some(),
            action: action.unwrap_or_default(),
            ..AclConfig::default()
        })
        .expect("valid ACL");
        let rrl = limiter(1, 0);
        let handler = DoggyDnsHandler::with_acl(
            vec![],
            positive_chain(),
            true,
            acl.clone(),
            AnswerRotation::new(false),
        )
        .with_rrl(rrl.clone());
        let mut sent = 0;

        for _ in 0..2 {
            let sink = CapturingHandler::new();
            handler
                .handle_request::<_, TokioTime>(&request, sink.clone())
                .await;
            if sink.response_code().is_some() {
                sent += 1;
            }
        }
        assert_eq!(
            rrl.status().over_limit,
            u64::from(action != Some(AclAction::Drop)),
            "{label}"
        );
        if action == Some(AclAction::Drop) {
            assert_eq!(sent, 0);
        } else {
            assert_eq!(sent, 1, "{label}");
        }
    }
}

#[test]
fn aggregate_budget_includes_slips_and_categories_with_zero_rate() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        all_per_second: 2,
        errors_per_second: 0,
        window_secs: 1,
        slip: 1,
        max_table_size: 1,
        ..RrlConfig::default()
    })
    .expect("aggregate policy");
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert!(rrl.limit(ip, RrlCategory::Positive).is_none());
    assert_eq!(
        rrl.limit(ip, RrlCategory::Positive).expect("slip").action,
        RrlAction::Truncate
    );
    assert_eq!(
        rrl.limit(ip, RrlCategory::Error).expect("total").action,
        RrlAction::Drop
    );
    assert_eq!(rrl.status().candidates, 3);
}

#[tokio::test]
async fn byte_budget_checks_candidate_before_emission() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 0,
        bytes_per_second: 1,
        window_secs: 1,
        slip: 1,
        ..RrlConfig::default()
    })
    .expect("byte policy");
    let handler = handler(recursive_chain(), rrl.clone());
    let sink = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
            sink.clone(),
        )
        .await;
    assert!(sink.message().is_none());
    assert_eq!(rrl.status().dropped, 1);
    assert_eq!(rrl.status().truncated, 0);
}

#[test]
fn enabling_budgets_starts_full_and_preserves_other_debt() {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    for field in ["total", "bytes", "positive"] {
        let mut config = RrlConfig {
            enabled: true,
            window_secs: 1,
            positive_per_second: 10,
            all_per_second: 10,
            errors_per_second: 1,
            slip: 0,
            ..RrlConfig::default()
        };
        match field {
            "total" => config.all_per_second = 1,
            "bytes" => config.bytes_per_second = u32::from(u16::MAX),
            _ => config.positive_per_second = 1,
        }
        let rrl = Rrl::new(config.clone()).expect("policy");
        let charge = || rrl.limit(ip, RrlCategory::Positive);
        assert!(charge().is_none());
        assert!(charge().is_some());
        match field {
            "total" => config.all_per_second = 0,
            "bytes" => config.bytes_per_second = 0,
            _ => config.positive_per_second = 0,
        }
        rrl.set(config).expect("turn one budget off");
        assert!(charge().is_none());
        assert!(rrl.limit(ip, RrlCategory::Error).is_none());
        rrl.reset();
        assert!(charge().is_none(), "{field} should restart full");
        assert!(charge().is_some());
        if field == "positive" {
            assert!(
                rrl.limit(ip, RrlCategory::Error).is_some(),
                "existing error debt survives"
            );
        }
    }
}

#[tokio::test]
async fn byte_budget_matches_emitted_wire_length() {
    let addresses = |count| {
        let mock = MockZoneHandler::new(ZoneType::External, ".", move |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::AAAA(hickory_proto::rr::rdata::AAAA(Ipv6Addr::LOCALHOST)),
            );
            LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record; count]),
                None,
            )))
        });
        Arc::new(AuthorityChain::new(vec![(
            "external".to_string(),
            external_authority(mock),
        )]))
    };
    for chain in [
        recursive_chain(),
        addresses(1),
        addresses(2),
        nxdomain_chain(),
        Arc::new(AuthorityChain::new(vec![])),
    ] {
        for edns in [None, Some(Edns::new())] {
            let request = request_from_with_edns(NAME, client([10, 0, 0, 1]), Protocol::Udp, edns);
            let sink = CapturingHandler::new();
            handler(chain.clone(), Rrl::disabled())
                .handle_request::<_, TokioTime>(&request, sink.clone())
                .await;
            let size = sink.bytes().len() as u32;
            assert!(size > 12);
            for budget in [size - 1, size] {
                let rrl = Rrl::new(RrlConfig {
                    enabled: true,
                    bytes_per_second: budget,
                    window_secs: 1,
                    ..RrlConfig::default()
                })
                .expect("byte policy");
                let sink = CapturingHandler::new();
                handler(chain.clone(), rrl)
                    .handle_request::<_, TokioTime>(&request, sink.clone())
                    .await;
                assert_eq!(
                    sink.message().is_some(),
                    budget == size,
                    "size {size}, budget {budget}"
                );
            }
        }
    }
}

async fn byte_budget_result(
    domain: &str,
    budget: u32,
    records: impl Fn(&Name) -> Vec<Record> + Send + Sync + 'static,
) -> bool {
    let mock = MockZoneHandler::new(ZoneType::External, ".", move |name, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(records(&Name::from(name.clone()))),
            None,
        )))
    });
    let chain = Arc::new(AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(mock),
    )]));
    let request = request_from(domain, client([10, 0, 0, 1]), Protocol::Udp);
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        bytes_per_second: budget,
        window_secs: 1,
        ..RrlConfig::default()
    })
    .expect("byte policy");
    let sink = CapturingHandler::new();
    handler(chain, rrl)
        .handle_request::<_, TokioTime>(&request, sink.clone())
        .await;
    sink.message().is_some()
}

#[tokio::test]
async fn byte_budget_does_not_overcharge_a_long_qname_answer() {
    let long_name = format!(
        "{}.{}.{}.{}.",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(60)
    );
    let request = request_from(&long_name, client([10, 0, 0, 1]), Protocol::Udp);
    let wire = u32::try_from(12 + request.queries.as_bytes().len()).expect("wire size");
    // The one-record estimate exceeds 512 bytes, but hickory truncates the
    // wire reply to the client's UDP limit (and drops the answer); the cheap
    // estimate must fall back to an encoder-sized probe instead of charging
    // the untruncated length.
    let answer = |name: &Name| {
        vec![Record::from_rdata(
            name.clone(),
            60,
            RData::AAAA(hickory_proto::rr::rdata::AAAA(Ipv6Addr::LOCALHOST)),
        )]
    };
    assert!(
        byte_budget_result(&long_name, wire, answer).await,
        "a budget matching the truncated wire length must admit the reply"
    );
    assert!(
        !byte_budget_result(&long_name, wire - 1, answer).await,
        "a budget below the truncated wire length must reject the reply"
    );
}

#[tokio::test]
async fn byte_budget_uses_the_client_wire_limit() {
    // A plain UDP client's wire limit is 512 bytes, so the omitted records
    // must not be charged against the RRL byte budget.
    let answer = |name: &Name| {
        vec![Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))); 40]
    };
    assert!(
        byte_budget_result(NAME, 512, answer).await,
        "a budget matching the client's wire limit must admit the reply"
    );
}

#[test]
fn prefix_eviction_is_fifo_even_when_the_oldest_is_hot() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        max_table_size: 2,
        ..RrlConfig::default()
    })
    .expect("two prefixes");
    let limited = |n| {
        rrl.limit(client([10, 0, n, 1]).ip(), RrlCategory::Positive)
            .is_some()
    };
    assert!(!limited(1));
    assert!(!limited(2));
    assert!(limited(1));
    assert!(!limited(3));
    assert!(limited(2));
    assert!(!limited(1));
}

#[test]
fn concurrent_admission_shares_one_budget_and_counts_every_candidate() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        max_table_size: 1,
        slip: 0,
        ..RrlConfig::default()
    })
    .expect("one prefix");
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for host in 1..=8 {
            let rrl = &rrl;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for _ in 0..100 {
                    rrl.limit(client([10, 0, 0, host]).ip(), RrlCategory::Positive);
                }
            });
        }
    });
    let status = rrl.status();
    assert_eq!(status.candidates, 800);
    assert_eq!(status.dropped, 799);
}

#[derive(Clone, Default)]
struct FailFirst(CapturingHandler, bool);

#[async_trait::async_trait]
impl hickory_server::server::ResponseHandler for FailFirst {
    async fn send_response<'a>(
        &mut self,
        response: hickory_server::zone_handler::MessageResponse<
            '_,
            'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
        >,
    ) -> Result<hickory_server::server::ResponseInfo, NetError> {
        if !std::mem::replace(&mut self.1, true) {
            return Err(NetError::Busy);
        }
        self.0.send_response(response).await
    }
}

#[tokio::test(start_paused = true)]
async fn failed_udp_answers_and_slips_never_send_an_unmetered_servfail() {
    let rrl = limiter(1, 1);
    let src = client([10, 0, 0, 1]);
    assert!(rrl.limit(src.ip(), RrlCategory::Error).is_none());
    let handler = handler(positive_chain(), rrl.clone());
    for protocol in [Protocol::Udp, Protocol::Udp, Protocol::Tcp] {
        let req = request_from(NAME, src, protocol);
        let sender = FailFirst::default();
        let info = handler
            .handle_request::<_, TokioTime>(&req, sender.clone())
            .await;
        assert_eq!(info.response_code, ResponseCode::ServFail);
        assert_eq!(
            sender.0.response_code(),
            (protocol == Protocol::Tcp).then_some(ResponseCode::ServFail)
        );
    }
    let status = rrl.status();
    assert_eq!(status.truncated, 1);
    assert_eq!(status.candidates, 3);
}

#[tokio::test(start_paused = true)]
async fn logged_byte_excess_preserves_the_remaining_window() {
    for log_only in [true, false] {
        let rrl = Rrl::new(RrlConfig {
            enabled: true,
            errors_per_second: 0,
            bytes_per_second: 100,
            all_per_second: 2,
            window_secs: 1,
            log_only,
            ..RrlConfig::default()
        })
        .expect("aggregate policy");
        let server = handler(Arc::new(AuthorityChain::new(vec![])), rrl.clone());
        // Bare REFUSED adds 18 bytes to the single label. Only 50 exceeds
        // the remaining 30 bytes. The final 20 still fits both budgets.
        for size in [70, 50, 20] {
            let qname = format!("{}.", "a".repeat(size - 18));
            let req = request_from(&qname, client([10, 0, 0, 1]), Protocol::Udp);
            let sink = CapturingHandler::new();
            server
                .handle_request::<_, TokioTime>(&req, sink.clone())
                .await;
            assert_eq!(
                sink.bytes().len(),
                if log_only || size != 50 { size } else { 0 }
            );
        }
        assert_eq!(rrl.status().over_limit, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn logged_category_drops_leave_aggregate_capacity_for_other_categories() {
    for slip in [0, 1, 2] {
        let rrl = Rrl::new(RrlConfig {
            enabled: true,
            positive_per_second: 1,
            all_per_second: 2,
            window_secs: 1,
            log_only: true,
            slip,
            ..RrlConfig::default()
        })
        .expect("aggregate policy");
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(rrl.limit(ip, RrlCategory::Positive).is_none());
        assert!(rrl.limit(ip, RrlCategory::Positive).is_some());
        // A simulated slip reserves a response, a simulated drop does not.
        assert_eq!(rrl.limit(ip, RrlCategory::Error).is_some(), slip == 1);
    }
}

#[tokio::test(start_paused = true)]
async fn failed_udp_sends_report_servfail_without_cache_payload_or_second_charge() {
    for (chain, category, log_only) in [
        (error_negative_chain(), RrlCategory::NxDomain, true),
        (error_negative_chain(), RrlCategory::NxDomain, false),
        (positive_chain(), RrlCategory::Positive, true),
        (
            Arc::new(AuthorityChain::new(vec![])),
            RrlCategory::Error,
            true,
        ),
    ] {
        let capture = Arc::new(OutcomeCapture::default());
        let rrl = Rrl::new(RrlConfig {
            enabled: true,
            positive_per_second: 1,
            nxdomain_per_second: 1,
            errors_per_second: 1,
            window_secs: 1,
            slip: 1,
            log_only,
            ..Default::default()
        })
        .expect("valid policy");
        let handler = DoggyDnsHandler::new(
            vec![capture.clone() as Arc<dyn Middleware>],
            chain,
            true,
            AnswerRotation::new(false),
        )
        .with_rrl(rrl.clone());
        let req = request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp);
        for over_limit in [false, true] {
            let sender = FailFirst::default();
            let info = handler
                .handle_request::<_, TokioTime>(&req, sender.clone())
                .await;
            let outcome = capture.take().expect("middleware outcome");
            assert_eq!(info.response_code, ResponseCode::ServFail);
            assert_eq!(outcome.response_code, ResponseCode::ServFail);
            assert!(!outcome.negative);
            assert!(outcome.response_bytes.is_none() && outcome.xdp_rrl_category.is_none());
            assert_eq!(
                outcome.rrl.map(|v| (v.category, v.log_only)),
                over_limit.then_some((category, log_only))
            );
            assert!(sender.0.message().is_none());
        }
        assert_eq!(rrl.status().candidates, 2);
    }
}

#[test]
fn baseline_update_preserves_override_and_reset_uses_the_latest_baseline() {
    let startup = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        ..RrlConfig::default()
    };
    let rrl = Rrl::new(startup).expect("valid rrl");
    let override_policy = RrlConfig {
        enabled: false,
        ..RrlConfig::default()
    };
    rrl.set(override_policy.clone()).expect("valid override");
    let new_baseline = RrlConfig {
        enabled: true,
        positive_per_second: 5,
        ..RrlConfig::default()
    };
    rrl.writer()
        .replace_baseline(new_baseline.clone())
        .expect("valid baseline");
    assert_eq!(
        rrl.status().config,
        override_policy,
        "an active override remains effective when the baseline changes"
    );
    rrl.reset();
    assert_eq!(rrl.status().config, new_baseline);
}
