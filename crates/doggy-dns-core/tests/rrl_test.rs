#![allow(clippy::disallowed_methods)]

//! Response Rate Limiting (RRL) on the authoritative UDP path.
//!
//! The limiter keys on the masked client address and the response category, so
//! a spoofed-source amplification burst is bounded per /24 (IPv4) or /56 (IPv6)
//! without touching recursive answers, TCP, or the in-process refresh path.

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

/// `log_only` returns before the slip check in the kernel, so it never
/// truncates and never resets the run: every verdict is a logged drop.
#[test]
fn log_only_with_slip_never_truncates_or_resets() {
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
async fn recursive_answers_are_not_limited() {
    let handler = handler(recursive_chain(), limiter(1, 0));

    for _ in 0..3 {
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(
                &request_from(NAME, client([10, 0, 0, 1]), Protocol::Udp),
                mock.clone(),
            )
            .await;
        assert!(
            mock.message().is_some(),
            "a native/forward answer is not an authoritative amplification surface"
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
async fn early_errors_are_not_charged() {
    let handler = handler(positive_chain(), limiter(1, 0));

    for _ in 0..3 {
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
        assert_eq!(mock.response_code(), Some(ResponseCode::NotImp));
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
