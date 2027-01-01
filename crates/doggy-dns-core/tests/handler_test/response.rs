use super::*;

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
