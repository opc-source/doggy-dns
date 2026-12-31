use super::*;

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
