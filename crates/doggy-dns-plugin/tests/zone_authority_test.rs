#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID, ZoneAuthority};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_testutil::{MockZoneHandler, test_soa};
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::{A, CNAME, NS};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordSet, RecordType};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneType,
};
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;

fn name() -> LowerName {
    LowerName::from(Name::from_str("www.example.com.").expect("valid name"))
}

fn a_record(owner: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
}

fn response_message() -> Message {
    Message::new(0, MessageType::Response, OpCode::Query)
}

fn ns_record(owner: &str, target: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::NS(NS(Name::from_str(target).expect("valid target"))),
    )
}

fn cname_record(owner: &str, target: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::CNAME(CNAME(Name::from_str(target).expect("valid target"))),
    )
}

async fn lookup(handler: &dyn AuthorityHandler) -> LookupControlFlow<AuthorityResponse> {
    lookup_type(handler, RecordType::A).await
}

async fn lookup_type(
    handler: &dyn AuthorityHandler,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse> {
    handler
        .lookup(
            &name(),
            record_type,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
}

fn cname_message(response_code: ResponseCode) -> Message {
    let mut message = response_message();
    message.metadata.response_code = response_code;
    message
        .answers
        .push(cname_record("www.example.com.", "target.example.com."));
    message
}

fn cname_nodata_message() -> Message {
    let mut message = cname_message(ResponseCode::NoError);
    message.authorities.push(test_soa("example.com.", 60));
    message
}

fn resolved_cname(with_soa: bool) -> AuthLookup {
    let mut query = hickory_proto::op::Query::new();
    query.set_name(Name::from_str("www.example.com.").expect("valid query"));
    query.set_query_type(RecordType::A);
    let mut lookup = hickory_resolver::lookup::Lookup::new_with_max_ttl(
        query,
        [cname_record("www.example.com.", "target.example.com.")],
    );
    if with_soa {
        lookup.extend_authorities([test_soa("example.com.", 60)]);
    }
    AuthLookup::Resolved(lookup)
}

#[tokio::test]
async fn authoritative_record_set_answer_keeps_answers_and_additionals() {
    let answer_name = Name::from_str("www.example.com.").expect("valid answer");
    let glue_name = Name::from_str("glue.example.com.").expect("valid glue");
    let mut answers = RecordSet::new(answer_name, RecordType::A, 0);
    answers.set_records(vec![a_record("www.example.com.")]);
    let mut additionals = RecordSet::new(glue_name, RecordType::A, 0);
    additionals.set_records(vec![a_record("glue.example.com.")]);

    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", move |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Records {
            answers: LookupRecords::new(LookupOptions::default(), Arc::new(answers.clone())),
            additionals: Some(LookupRecords::new(
                LookupOptions::default(),
                Arc::new(additionals.clone()),
            )),
        }))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].name, Name::from_str("www.example.com.").unwrap());
            assert_eq!(additionals.len(), 1);
            assert_eq!(
                additionals[0].name,
                Name::from_str("glue.example.com.").unwrap()
            );
        }
        other => panic!("expected an answer, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_resolved_positive_keeps_its_answers() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(resolved_cname(false)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert!(additionals.is_empty());
        }
        other => panic!("expected an answer, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_answer_keeps_additionals() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            Some(LookupRecords::Section(vec![a_record("glue.example.com.")])),
        )))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(additionals.len(), 1);
        }
        other => panic!("expected an answer, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_name_exists_becomes_nodata_with_apex_soa() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 30)), 30);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, soa })) => {
            assert_eq!(response_code, ResponseCode::NoError);
            assert_eq!(
                soa.name,
                Name::from_str("example.com.").expect("valid zone")
            );
            assert_eq!(soa.ttl, 30);
        }
        other => panic!("expected a NODATA negative, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_nxdomain_carries_the_same_soa() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code, soa, ..
        })) => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.record_type(), RecordType::SOA);
        }
        other => panic!("expected NXDOMAIN, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_empty_answer_becomes_nodata() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(Vec::new()),
            None,
        )))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_servfail_stays_an_error() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn external_answer_stays_borrowed_auth_lookup() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Continue(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            None,
        )))
    });
    let authority = ZoneAuthority::external(Arc::new(mock));

    match lookup(&authority).await {
        LookupControlFlow::Continue(Ok(AuthorityResponse::External(lookup))) => {
            assert_eq!(lookup.iter().count(), 1);
        }
        other => panic!("expected a provisional external answer, got {other}"),
    }
}

#[tokio::test]
async fn external_negative_keeps_its_error_and_carried_soa() {
    let mock = doggy_dns_testutil::external_negative_soa(ResponseCode::NXDomain);
    let authority = ZoneAuthority::external(Arc::new(mock));

    match lookup(&authority).await {
        LookupControlFlow::Break(Err(LookupError::NetError(_))) => {}
        other => panic!("expected the carried negative error, got {other}"),
    }
}

#[tokio::test]
async fn non_authoritative_external_hands_negatives_on() {
    let nxdomain = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(nxdomain), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let nodata = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(nodata), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let carried = doggy_dns_testutil::external_negative_soa(ResponseCode::NXDomain);
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(carried), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let provisional = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::NameExists))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(provisional), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

#[tokio::test]
async fn non_authoritative_external_hands_on_ok_negatives() {
    let response_nxdomain = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        let mut message = response_message();
        message.metadata.response_code = ResponseCode::NXDomain;
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(response_nxdomain), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let cname_nxdomain = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_message(
            ResponseCode::NXDomain,
        ))))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(cname_nxdomain), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let cname_nodata = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_nodata_message())))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(cname_nodata), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let resolved_nodata = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(resolved_cname(true)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(resolved_nodata), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let positive_cname = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_message(
            ResponseCode::NoError,
        ))))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(positive_cname), false);
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::External(_)))
    ));

    let resolved_positive = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(resolved_cname(false)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(resolved_positive), false);
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::External(_)))
    ));

    let empty_records = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(Vec::new()),
            None,
        )))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(empty_records), false);
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let referral = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        let mut message = response_message();
        message
            .authorities
            .push(ns_record("example.com.", "ns.example.com."));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(referral), false);
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::External(_)))
    ));
}

#[tokio::test]
async fn non_authoritative_external_keeps_cname_answer_to_cname_query() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        let mut message = cname_message(ResponseCode::NoError);
        message.authorities.push(test_soa("example.com.", 60));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(mock), false);

    assert!(matches!(
        lookup_type(&authority, RecordType::CNAME).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::External(_)))
    ));
}

#[tokio::test]
async fn non_authoritative_external_keeps_failures_and_other_codes() {
    let servfail = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(servfail), false);
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    let refused = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::Refused)))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(refused), false);
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::Refused)))
    ));
}

#[tokio::test]
async fn non_authoritative_external_positive_still_breaks() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            None,
        )))
    });
    let authority = ZoneAuthority::external_with_authoritative(Arc::new(mock), false);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::External(lookup))) => {
            assert_eq!(lookup.iter().count(), 1);
        }
        other => panic!("expected a breaking external answer, got {other}"),
    }
}

#[tokio::test]
async fn skip_passes_through_either_adapter() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Skip
    });
    let authority = ZoneAuthority::external(Arc::new(mock));
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

#[tokio::test]
async fn authoritative_continue_nodata_is_final() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::NameExists))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("an owner's provisional NODATA must break, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_continue_servfail_is_final() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn authoritative_continue_positive_is_final() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Continue(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            None,
        )))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
}

#[tokio::test]
async fn overlay_positive_breaks_as_overlay_not_answer() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            Some(LookupRecords::Section(vec![a_record("glue.example.com.")])),
        )))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));
    assert!(!authority.is_authoritative());

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(additionals.len(), 1);
        }
        other => panic!("expected an overlay answer, got {other}"),
    }
}

#[tokio::test]
async fn overlay_name_exists_falls_through() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

#[tokio::test]
async fn overlay_nxdomain_falls_through() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

#[tokio::test]
async fn overlay_empty_answer_falls_through() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(Vec::new()),
            None,
        )))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

#[tokio::test]
async fn overlay_cname_negatives_fall_through() {
    let cname_nxdomain = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_message(
            ResponseCode::NXDomain,
        ))))
    });
    let authority = ZoneAuthority::overlay(Arc::new(cname_nxdomain));
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let cname_nodata = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_nodata_message())))
    });
    let authority = ZoneAuthority::overlay(Arc::new(cname_nodata));
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let resolved_nodata = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(resolved_cname(true)))
    });
    let authority = ZoneAuthority::overlay(Arc::new(resolved_nodata));
    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));

    let positive_cname = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_message(
            ResponseCode::NoError,
        ))))
    });
    let authority = ZoneAuthority::overlay(Arc::new(positive_cname));
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));

    let cname_query = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = cname_message(ResponseCode::NoError);
        message.authorities.push(test_soa("example.com.", 60));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::overlay(Arc::new(cname_query));
    assert!(matches!(
        lookup_type(&authority, RecordType::CNAME).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
}

#[tokio::test]
async fn overlay_servfail_stays_provisional() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn overlay_skip_passes_through() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Skip
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(lookup(&authority).await, LookupControlFlow::Skip));
}

/// The adapter owns the clamp: a caller that hands over a long-lived SOA still
/// emits a record that matches the negative TTL the response reports.
#[tokio::test]
async fn a_negative_soa_is_clamped_to_the_negative_ttl() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let mut soa = test_soa("example.com.", 3600);
    if let RData::SOA(inner) = &mut soa.data {
        inner.minimum = 3600;
    }
    let authority = ZoneAuthority::authoritative(Arc::new(mock), Arc::new(soa), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => {
            assert_eq!(soa.ttl, 60);
            match &soa.data {
                RData::SOA(inner) => assert_eq!(inner.minimum, 60),
                other => panic!("expected an SOA, got {other:?}"),
            }
        }
        other => panic!("expected a negative, got {other}"),
    }
}

#[tokio::test]
async fn a_response_nxdomain_keeps_its_code_and_the_configured_soa() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = response_message();
        message.metadata.response_code = ResponseCode::NXDomain;
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code, soa, ..
        })) => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(
                soa.name,
                Name::from_str("example.com.").expect("valid zone")
            );
        }
        other => panic!("expected NXDOMAIN, got {other}"),
    }
}

#[tokio::test]
async fn a_response_nodata_soa_is_not_mistaken_for_a_referral() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = response_message();
        message.authorities.push(test_soa("example.com.", 60));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError)
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_cname_negatives_become_chained_negative() {
    for (code, with_soa) in [
        (ResponseCode::NXDomain, false),
        (ResponseCode::NoError, true),
    ] {
        let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", move |_, _, _, _| {
            let mut message = cname_message(code);
            if with_soa {
                message.authorities.push(test_soa("example.com.", 60));
            }
            LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
        });
        let authority = ZoneAuthority::authoritative(
            Arc::new(mock),
            Arc::new(test_soa("example.com.", 60)),
            60,
        );

        match lookup(&authority).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                soa,
            })) => {
                assert_eq!(response_code, code);
                assert_eq!(answers.len(), 1);
                assert_eq!(answers[0].record_type(), RecordType::CNAME);
                assert_eq!(
                    soa.name,
                    Name::from_str("example.com.").expect("valid zone")
                );
            }
            other => panic!("expected chained negative for {code:?}, got {other}"),
        }
    }

    let resolved = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(resolved_cname(true)))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(resolved),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );
    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            ..
        })) => {
            assert_eq!(response_code, ResponseCode::NoError);
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected chained negative for a resolved lookup, got {other}"),
    }

    let positive = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(cname_message(
            ResponseCode::NoError,
        ))))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(positive),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));

    let cname_query = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = cname_message(ResponseCode::NoError);
        message.authorities.push(test_soa("example.com.", 60));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(cname_query),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );
    assert!(matches!(
        lookup_type(&authority, RecordType::CNAME).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
}

#[tokio::test]
async fn a_response_referral_keeps_ns_and_glue() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = response_message();
        message
            .authorities
            .push(ns_record("sub.example.com.", "ns.sub.example.com."));
        message.additionals.push(a_record("ns.sub.example.com."));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority =
        ZoneAuthority::authoritative(Arc::new(mock), Arc::new(test_soa("example.com.", 60)), 60);

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral {
            authorities,
            additionals,
        })) => {
            assert_eq!(authorities.len(), 1);
            assert_eq!(additionals.len(), 1);
        }
        other => panic!("expected a referral, got {other}"),
    }
}

#[tokio::test]
async fn an_overlay_response_referral_breaks() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        let mut message = response_message();
        message
            .authorities
            .push(ns_record("sub.example.com.", "ns.sub.example.com."));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let authority = ZoneAuthority::overlay(Arc::new(mock));

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}
