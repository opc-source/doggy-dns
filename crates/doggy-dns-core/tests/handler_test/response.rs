use super::*;
use doggy_dns_basic::rrl::RrlConfig;
use doggy_dns_core::security::Rrl;
use hickory_server::net::NetError;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponse;

/// Fails the first response send, then captures the replacement.
#[derive(Clone, Default)]
struct FailFirst(CapturingHandler, bool);

#[async_trait::async_trait]
impl ResponseHandler for FailFirst {
    async fn send_response<'a>(
        &mut self,
        response: MessageResponse<
            '_,
            'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
        >,
    ) -> Result<ResponseInfo, NetError> {
        if !std::mem::replace(&mut self.1, true) {
            return Err(NetError::Busy);
        }
        self.0.send_response(response).await
    }
}

/// A TCP request built from the shared query builder, so a failed send can
/// deliver the SERVFAIL replacement and its OPT on the wire.
fn tcp_request(domain: &str, edns: Option<Edns>) -> Request {
    let udp = doggy_dns_testutil::dns_request(1234, domain, RecordType::A, edns);
    Request::from_bytes(udp.as_slice().to_vec(), udp.src(), Protocol::Tcp)
        .expect("valid TCP request")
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
async fn external_record_set_answers_and_additionals_reach_the_wire() {
    let owner = Name::from_str("www.example.com.").expect("answer owner");
    let glue_owner = Name::from_str("ns.example.com.").expect("glue owner");
    let mut answers = hickory_proto::rr::RecordSet::new(owner.clone(), RecordType::A, 0);
    answers.set_records(vec![Record::from_rdata(
        owner,
        60,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 7))),
    )]);
    let mut additionals = hickory_proto::rr::RecordSet::new(glue_owner.clone(), RecordType::A, 0);
    additionals.set_records(vec![Record::from_rdata(
        glue_owner,
        60,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 53))),
    )]);

    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::Records {
                    answers: LookupRecords::new(
                        LookupOptions::default(),
                        Arc::new(answers.clone()),
                    ),
                    additionals: Some(LookupRecords::new(
                        LookupOptions::default(),
                        Arc::new(additionals.clone()),
                    )),
                }))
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
    assert_eq!(message.answers.len(), 1);
    assert_eq!(message.additionals.len(), 1);
    assert_eq!(
        message.additionals[0].data,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 53)))
    );
}

#[tokio::test]
async fn external_many_records_keep_hickory_set_order_without_regression() {
    let owner = Name::from_str("many.example.com.").expect("answer owner");
    let mut first = hickory_proto::rr::RecordSet::new(owner.clone(), RecordType::A, 0);
    first.set_records(vec![Record::from_rdata(
        owner.clone(),
        60,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
    )]);
    let mut second = hickory_proto::rr::RecordSet::new(owner.clone(), RecordType::A, 0);
    second.set_records(vec![Record::from_rdata(
        owner.clone(),
        60,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 2))),
    )]);
    let many = LookupRecords::many(
        LookupOptions::default(),
        vec![Arc::new(first), Arc::new(second)],
    );

    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::Records {
                    answers: many_answers(&many),
                    additionals: None,
                }))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("many.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response not captured");
    assert_eq!(message.answers.len(), 2);
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 1)))
    );
    assert_eq!(
        message.answers[1].data,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 2)))
    );
}

fn many_answers(records: &LookupRecords) -> LookupRecords {
    match records {
        LookupRecords::ManyRecords(_, sets) => {
            LookupRecords::ManyRecords(LookupOptions::default(), sets.clone())
        }
        _ => LookupRecords::Empty,
    }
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

/// The SERVFAIL replacement keeps the AA=1/RA=0 class of the authoritative
/// answer that failed instead of falling back to the server-wide error class.
#[tokio::test]
async fn failed_send_of_authoritative_answer_emits_servfail_with_aa() {
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    let request = tcp_request("my-svc.nacos.local.", Some(edns));
    let sender = FailFirst::default();
    let info = handler
        .handle_request::<_, TokioTime>(&request, sender.clone())
        .await;

    assert_eq!(info.response_code, ResponseCode::ServFail);
    let message = sender
        .0
        .message()
        .expect("the SERVFAIL replacement is sent");
    assert_eq!(message.metadata.response_code, ResponseCode::ServFail);
    assert!(
        message.metadata.authoritative,
        "the replacement keeps the failed response's AA"
    );
    assert!(
        !message.metadata.recursion_available,
        "the replacement keeps the failed response's cleared RA"
    );
    let opt = message
        .edns
        .expect("the replacement echoes the request's OPT");
    assert_eq!(opt.max_payload(), 1232);
}

/// A mixed server (an authoritative zone plus a resolver) keeps each failed
/// responder's class on the replacement.
#[tokio::test]
async fn failed_send_on_mixed_server_keeps_the_failed_response_class() {
    let authority = Arc::new(
        ZoneAuthority::authoritative(
            Arc::new(MockZoneHandler::new(
                ZoneType::Primary,
                "auth.example.",
                |name, _, _, _| {
                    let record = Record::from_rdata(
                        Name::from(name.clone()),
                        60,
                        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
                    );
                    LookupControlFlow::Break(Ok(AuthLookup::answers(
                        LookupRecords::Section(vec![record]),
                        None,
                    )))
                },
            )),
            Arc::new(test_soa("auth.example.", 60)),
            60,
        )
        .in_zones(ZoneSet::new(vec![LowerName::from(
            Name::from_str("auth.example.").unwrap(),
        )])),
    ) as Arc<dyn AuthorityHandler>;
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
        ("auth".to_string(), authority),
        ("forward".to_string(), resolver),
    ]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    for (domain, authoritative, recursion_available) in [
        ("www.auth.example.", true, false),
        ("www.example.", false, true),
    ] {
        let request = tcp_request(domain, None);
        let sender = FailFirst::default();
        let info = handler
            .handle_request::<_, TokioTime>(&request, sender.clone())
            .await;
        assert_eq!(info.response_code, ResponseCode::ServFail, "{domain}");
        let message = sender
            .0
            .message()
            .expect("the SERVFAIL replacement is sent");
        assert_eq!(
            message.metadata.response_code,
            ResponseCode::ServFail,
            "{domain}"
        );
        assert_eq!(
            message.metadata.authoritative, authoritative,
            "{domain} AA must match the failed response"
        );
        assert_eq!(
            message.metadata.recursion_available, recursion_available,
            "{domain} RA must match the failed response"
        );
    }
}

/// A failed UDP slip reports the SERVFAIL locally in the class of the response
/// it replaced.
#[tokio::test]
async fn failed_slip_send_reports_servfail_with_the_failed_class() {
    let rrl = Rrl::new(RrlConfig {
        enabled: true,
        positive_per_second: 1,
        window_secs: 1,
        slip: 1,
        ..RrlConfig::default()
    })
    .expect("valid rrl");
    let authority = make_nacos_authority_with_hit();
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false))
        .with_rrl(rrl);

    let request = make_dns_request("my-svc.nacos.local.", RecordType::A);
    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, first.clone())
        .await;
    assert_eq!(first.response_code(), Some(ResponseCode::NoError));

    let sender = FailFirst::default();
    let info = handler
        .handle_request::<_, TokioTime>(&request, sender.clone())
        .await;
    assert_eq!(info.response_code, ResponseCode::ServFail);
    assert!(
        info.authoritative,
        "the local SERVFAIL keeps the failed response's AA"
    );
    assert!(
        !info.recursion_available,
        "the local SERVFAIL keeps the failed response's cleared RA"
    );
    assert!(
        sender.0.message().is_none(),
        "a failed UDP send is not retried"
    );
}
