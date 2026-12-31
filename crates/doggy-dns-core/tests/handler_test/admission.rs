use super::*;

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
