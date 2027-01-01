use super::*;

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

/// A negative verdict on the error channel echoes the request's OPT.
#[tokio::test]
async fn handler_error_channel_negative_echoes_opt() {
    let chain = AuthorityChain::new(vec![("nacos".to_string(), nxdomain_authority())]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    let request = dns_request(1234, "missing.nacos.local.", RecordType::A, Some(edns));
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    let response_edns = message.edns.expect("the negative response echoes OPT");
    assert_eq!(response_edns.max_payload(), 1232);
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
