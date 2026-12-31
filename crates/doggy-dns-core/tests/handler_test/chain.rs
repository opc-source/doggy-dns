use super::*;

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
