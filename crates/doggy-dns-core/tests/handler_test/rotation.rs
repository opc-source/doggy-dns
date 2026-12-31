use super::*;

#[tokio::test]
async fn rotate_answers_cycles_the_answer_sequence() {
    let (handler, _capture) = rotating_handler(AnswerRotation::new(true), false);

    let mut sequences = Vec::new();
    for _ in 0..4 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        assert_eq!(message.answers.len(), 3, "the service has three instances");
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![instance(1), instance(2), instance(3)],
            vec![instance(2), instance(3), instance(1)],
            vec![instance(3), instance(1), instance(2)],
            vec![instance(1), instance(2), instance(3)],
        ],
        "the whole sequence must walk the instance list and wrap, not just the first record"
    );
}

#[tokio::test]
async fn disabled_rotate_answers_keeps_the_authority_order() {
    let (handler, _capture) = rotating_handler(AnswerRotation::new(false), false);

    for _ in 0..4 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        assert_eq!(
            answer_ipv4s(&message),
            [instance(1), instance(2), instance(3)],
            "rotation off must repeat the authority's own order"
        );
    }
}

#[tokio::test]
async fn rotated_answers_reach_the_xdp_cache_payload() {
    // The payload is what the kernel replays on every hit, so it has to be
    // serialised from the rotated records. If it were built from the authority's
    // own order instead, each hit would freeze one arbitrary order and the
    // response-only tests above would stay green.
    let (handler, capture) = rotating_handler(AnswerRotation::new(true), true);

    let mut sent = Vec::new();
    let mut cached = Vec::new();
    for _ in 0..2 {
        let message = ask(&handler, THREE_INSTANCE_SERVICE).await;
        let outcome = capture.outcome().expect("outcome not captured");
        let bytes = outcome
            .response_bytes
            .expect("a three-record answer fits the XDP cache");
        assert!(bytes.len() <= 512, "cached payload exceeds XDP capacity");
        let decoded = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
        assert_eq!(decoded.answers.len(), 3, "the cached reply lost records");
        sent.push(answer_ipv4s(&message));
        cached.push(answer_ipv4s(&decoded));
    }

    assert_eq!(sent, cached, "the cached payload must carry the order sent");
    assert_eq!(
        cached,
        [
            vec![instance(1), instance(2), instance(3)],
            vec![instance(2), instance(3), instance(1)],
        ],
        "the cached payload must advance with the response, not repeat one frozen order"
    );
}

#[tokio::test]
async fn rotated_cname_tail_reaches_the_xdp_cache_payload() {
    // Here the tail starts after the CNAME, so this pins the one place a wrong
    // `tail_start` would hurt the cache: the payload must keep the CNAME first
    // and carry the same address order as the sent response.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(vec![
                        Record::from_rdata(owner.clone(), 60, RData::CNAME(CNAME(target.clone()))),
                        Record::from_rdata(
                            target.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
                        ),
                        Record::from_rdata(
                            target.clone(),
                            60,
                            RData::A(A(Ipv4Addr::new(203, 0, 113, 2))),
                        ),
                    ]),
                    None,
                )))
            },
        )),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(true),
    );

    let expected = [
        vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
    ];
    for want in expected {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(
            message.answers[0].record_type(),
            RecordType::CNAME,
            "the sent response must keep the CNAME first"
        );
        assert_eq!(ipv4s(&message.answers[1..]), want);

        let outcome = capture.outcome().expect("outcome not captured");
        let bytes = outcome
            .response_bytes
            .expect("the reply fits the XDP cache");
        let decoded = Message::from_vec(&bytes).expect("cached bytes must be a valid DNS message");
        assert_eq!(
            decoded.answers[0].record_type(),
            RecordType::CNAME,
            "the cached payload must keep the CNAME first"
        );
        assert_eq!(
            ipv4s(&decoded.answers[1..]),
            want,
            "the cached payload must carry the order sent"
        );
    }
}

#[tokio::test]
async fn rotate_answers_cycles_the_cloned_record_path() {
    // Rotation lives at the one choke point every record path passes through.
    //
    // The fake authority keeps its records behind an `Arc` rather than an owned
    // `Vec`: that is a record-set shape, which `ExternalView` materializes by
    // clone. `native` and `forward` return `AuthLookup::Resolved` instead, which
    // the next test covers.
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |name, _, _, _| {
                let answer_name = Name::from(name.clone());
                let mut record_set =
                    hickory_proto::rr::RecordSet::new(answer_name.clone(), RecordType::A, 0);
                record_set.set_records(two_a_records(&answer_name).to_vec());
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::new(LookupOptions::default(), Arc::new(record_set)),
                    None,
                )))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "two-a.example.org.").await;
        assert_eq!(
            message.answers.len(),
            2,
            "the fake authority has two records"
        );
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "the clone-collect path must rotate like the move path"
    );
}

#[tokio::test]
async fn rotate_answers_cycles_the_resolved_lookup_path() {
    // `native` and `forward` answer with `AuthLookup::Resolved`. The handler
    // now borrows the resolver's records instead of cloning them, so rotation
    // moves the start offset across that borrowed slice.
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |name, _, _, _| {
                let answer_name = Name::from(name.clone());
                let query = Query::query(answer_name.clone(), RecordType::A);
                let lookup = Lookup::new_with_max_ttl(query, two_a_records(&answer_name));
                LookupControlFlow::Continue(Ok(AuthLookup::Resolved(lookup)))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "two-a.example.org.").await;
        sequences.push(answer_ipv4s(&message));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "the borrowed resolved path must rotate like the owned path"
    );
}

#[tokio::test]
async fn rotate_answers_keeps_cname_ahead_of_its_target_addresses() {
    // A CNAME chain is structure, not an instance list: the CNAME has to stay
    // first, and only the address RRset it points at may rotate.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let mut records = vec![Record::from_rdata(
        owner,
        60,
        RData::CNAME(CNAME(target.clone())),
    )];
    records.extend(
        [Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)]
            .into_iter()
            .map(|ip| Record::from_rdata(target.clone(), 60, RData::A(A(ip)))),
    );
    let handler = rotating_answer_handler(records);

    let mut sequences = Vec::new();
    for _ in 0..3 {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(message.answers.len(), 3, "the chain has three records");
        assert_eq!(
            message.answers[0].record_type(),
            RecordType::CNAME,
            "the CNAME must stay ahead of the addresses it points at"
        );
        sequences.push(ipv4s(&message.answers[1..]));
    }

    assert_eq!(
        sequences,
        [
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
            vec![Ipv4Addr::new(203, 0, 113, 2), Ipv4Addr::new(203, 0, 113, 1)],
            vec![Ipv4Addr::new(203, 0, 113, 1), Ipv4Addr::new(203, 0, 113, 2)],
        ],
        "only the target address RRset rotates"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_a_cname_and_lone_address_unmoved() {
    // Two records, but they are not interchangeable: [CNAME, A] has nothing to
    // rotate, so a later query must not swap them.
    let owner = Name::from_str("www.example.org.").expect("valid owner");
    let target = Name::from_str("canonical.example.org.").expect("valid target");
    let handler = rotating_answer_handler(vec![
        Record::from_rdata(owner, 60, RData::CNAME(CNAME(target.clone()))),
        Record::from_rdata(target, 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 1)))),
    ]);

    for _ in 0..3 {
        let message = ask(&handler, "www.example.org.").await;
        assert_eq!(
            message
                .answers
                .iter()
                .map(Record::record_type)
                .collect::<Vec<_>>(),
            [RecordType::CNAME, RecordType::A],
            "a CNAME and one address have no order to cycle"
        );
    }
}

#[tokio::test]
async fn rotate_answers_cycles_a_mixed_a_and_aaaa_tail() {
    // A and AAAA at one owner are separate RRsets, and order between them
    // carries no meaning either, so both families form one rotating tail.
    let owner = Name::from_str("dual.example.org.").expect("valid owner");
    let handler = rotating_answer_handler(vec![
        Record::from_rdata(
            owner.clone(),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
        ),
        Record::from_rdata(
            owner.clone(),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 2))),
        ),
        Record::from_rdata(
            owner.clone(),
            60,
            RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
        ),
        Record::from_rdata(
            owner,
            60,
            RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2))),
        ),
    ]);

    let v4_1 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
    let v4_2 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 2));
    let v6_1 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
    let v6_2 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2));

    let mut sequences = Vec::new();
    for _ in 0..4 {
        let message = ask_type(&handler, "dual.example.org.", RecordType::ANY).await;
        assert_eq!(message.answers.len(), 4, "two addresses per family");
        sequences.push(addresses(&message.answers));
    }

    assert_eq!(
        sequences,
        [
            vec![v4_1, v4_2, v6_1, v6_2],
            vec![v4_2, v6_1, v6_2, v4_1],
            vec![v6_1, v6_2, v4_1, v4_2],
            vec![v6_2, v4_1, v4_2, v6_1],
        ],
        "the whole address tail must walk, A and AAAA together"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_a_non_address_tail_and_the_cursor_alone() {
    // A trailing non-address record — a DNSSEC RRSIG, say — disables rotation
    // for that answer, and the shared cursor must not advance, so the next
    // rotating answer still starts at the authority's own order.
    let signed = Name::from_str("signed.example.org.").expect("valid name");
    let plain = Name::from_str("plain.example.org.").expect("valid name");
    let mx = Record::from_rdata(
        signed.clone(),
        60,
        RData::MX(MX::new(
            10,
            Name::from_str("mx.example.org.").expect("valid exchange"),
        )),
    );
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |name, _, _, _| {
                let answers = if name.to_string() == "signed.example.org." {
                    vec![
                        Record::from_rdata(signed.clone(), 60, RData::A(A(instance(1)))),
                        Record::from_rdata(signed.clone(), 60, RData::A(A(instance(2)))),
                        mx.clone(),
                    ]
                } else {
                    vec![
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(1)))),
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(2)))),
                        Record::from_rdata(plain.clone(), 60, RData::A(A(instance(3)))),
                    ]
                };
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(answers),
                    None,
                )))
            },
        )),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true));

    for _ in 0..2 {
        let message = ask(&handler, "signed.example.org.").await;
        assert_eq!(
            message
                .answers
                .iter()
                .map(Record::record_type)
                .collect::<Vec<_>>(),
            [RecordType::A, RecordType::A, RecordType::MX],
            "a non-address last record leaves the answer in the authority's order"
        );
        assert_eq!(ipv4s(&message.answers[..2]), [instance(1), instance(2)]);
    }

    let message = ask(&handler, "plain.example.org.").await;
    assert_eq!(
        answer_ipv4s(&message),
        [instance(1), instance(2), instance(3)],
        "a no-op answer must not advance the cursor"
    );
    let message = ask(&handler, "plain.example.org.").await;
    assert_eq!(
        answer_ipv4s(&message),
        [instance(2), instance(3), instance(1)],
        "the cursor resumes from zero"
    );
}

#[tokio::test]
async fn rotate_answers_leaves_non_address_records_in_place() {
    // MX preference is carried by preference values, not record order, and the
    // order still has to match what the authority chose: rotation is for address
    // instances only.
    let owner = Name::from_str("example.org.").expect("valid owner");
    let first = Record::from_rdata(
        owner.clone(),
        60,
        RData::MX(MX::new(
            10,
            Name::from_str("mx1.example.org.").expect("valid exchange"),
        )),
    );
    let second = Record::from_rdata(
        owner,
        60,
        RData::MX(MX::new(
            20,
            Name::from_str("mx2.example.org.").expect("valid exchange"),
        )),
    );
    let handler = rotating_answer_handler(vec![first, second]);

    for _ in 0..3 {
        let message = ask_type(&handler, "example.org.", RecordType::MX).await;
        let preferences: Vec<u16> = message
            .answers
            .iter()
            .map(|record| match &record.data {
                RData::MX(mx) => mx.preference,
                other => panic!("expected an MX record, got {other:?}"),
            })
            .collect();
        assert_eq!(
            preferences,
            [10, 20],
            "MX records must keep the authority's order"
        );
    }
}
