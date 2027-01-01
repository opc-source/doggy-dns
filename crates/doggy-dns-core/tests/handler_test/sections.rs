use super::*;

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
