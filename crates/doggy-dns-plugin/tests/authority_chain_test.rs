#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_testutil::{
    MockZoneHandler, authoritative_authority, external_authority, external_negative_soa, test_soa,
};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::{A, NS};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneHandler, ZoneType,
};
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A handler that always breaks with an empty record set, which the
/// authoritative adapter reports as NODATA.
fn zones(names: &[&str]) -> Vec<LowerName> {
    names
        .iter()
        .map(|name| LowerName::from(Name::from_str(name).expect("zone name")))
        .collect()
}

fn break_handler() -> MockZoneHandler {
    MockZoneHandler::new(ZoneType::Primary, "break.local.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![]),
            None,
        )))
    })
}

/// `break_handler` behind the zone-owning adapter.
fn break_authority() -> Arc<dyn AuthorityHandler> {
    authoritative_authority(break_handler(), test_soa("break.local.", 60), 60)
}

/// A handler that always fails the lookup with SERVFAIL.
fn error_handler() -> Arc<dyn AuthorityHandler> {
    authoritative_authority(
        MockZoneHandler::new(ZoneType::Primary, "error.local.", |_, _, _, _| {
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        }),
        test_soa("error.local.", 60),
        60,
    )
}

fn external_servfail() -> Arc<dyn AuthorityHandler> {
    external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| {
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        },
    ))
}

fn external_nxdomain() -> Arc<dyn AuthorityHandler> {
    external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| {
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        },
    ))
}

fn external_skip() -> Arc<dyn AuthorityHandler> {
    external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| LookupControlFlow::Skip,
    ))
}

fn external_answer() -> Arc<dyn AuthorityHandler> {
    external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
            );
            LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record]),
                None,
            )))
        },
    ))
}

fn external_continue_answer() -> Arc<dyn AuthorityHandler> {
    external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |name, _, _, _| {
            let record = Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
            );
            LookupControlFlow::Continue(Ok(AuthLookup::answers(
                LookupRecords::Section(vec![record]),
                None,
            )))
        },
    ))
}

#[test]
fn mock_has_metrics_label() {
    let handler = break_handler();

    assert_eq!(handler.metrics_label(), "mock");
}

#[tokio::test]
async fn empty_chain_returns_skip() {
    let chain = AuthorityChain::new(vec![]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;
    assert!(matches!(result.outcome, LookupControlFlow::Skip));
    assert!(result.handler_name.is_none());
}

#[tokio::test]
async fn single_handler_hit_returns_break() {
    use doggy_dns_nacos::authority::NacosAuthority;
    use doggy_dns_nacos::test_support::TestCatalog;
    use doggy_dns_nacos::watcher::CachedInstance;

    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "my-svc".to_string(),
        vec![CachedInstance {
            ip: "10.0.0.1".parse().unwrap(),
            weight: 1000,
            weighted: false,
        }],
    );

    let authority = NacosAuthority::new(cache, zones(&["nacos.local."]), 60);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority.into_authority(true))]);

    let name = LowerName::from(Name::from_str("my-svc.nacos.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("nacos"));
}

#[tokio::test]
async fn single_handler_miss_is_authoritative_nxdomain() {
    use doggy_dns_nacos::authority::NacosAuthority;
    use doggy_dns_nacos::test_support::TestCatalog;

    let cache = Arc::new(TestCatalog::new());
    let authority = NacosAuthority::new(cache, zones(&["nacos.local."]), 60);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority.into_authority(true))]);

    let name = LowerName::from(Name::from_str("unknown.nacos.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("nacos"));
}

#[tokio::test]
async fn first_skips_second_resolves() {
    use doggy_dns_nacos::authority::NacosAuthority;
    use doggy_dns_nacos::test_support::TestCatalog;
    use doggy_dns_nacos::watcher::CachedInstance;

    // First handler has no data → will skip
    let empty_cache = Arc::new(TestCatalog::new());
    let first = NacosAuthority::new(empty_cache, zones(&["zone-a.local."]), 60);

    // Second handler has data → will resolve
    let populated_cache = Arc::new(TestCatalog::new());
    populated_cache.insert(
        "web".to_string(),
        vec![CachedInstance {
            ip: "192.168.1.1".parse().unwrap(),
            weight: 1000,
            weighted: false,
        }],
    );
    let second = NacosAuthority::new(populated_cache, zones(&["zone-b.local."]), 30);

    let chain = AuthorityChain::new(vec![
        ("zone-a".to_string(), first.into_authority(true)),
        ("zone-b".to_string(), second.into_authority(true)),
    ]);

    // Query matches zone-b, not zone-a → first skips, second resolves
    let name = LowerName::from(Name::from_str("web.zone-b.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("zone-b"));
}

#[tokio::test]
async fn all_handlers_skip_returns_skip() {
    use doggy_dns_nacos::authority::NacosAuthority;
    use doggy_dns_nacos::test_support::TestCatalog;

    let cache1 = Arc::new(TestCatalog::new());
    let cache2 = Arc::new(TestCatalog::new());
    let h1 = NacosAuthority::new(cache1, zones(&["zone-a.local."]), 60);
    let h2 = NacosAuthority::new(cache2, zones(&["zone-b.local."]), 60);

    let chain = AuthorityChain::new(vec![
        ("zone-a".to_string(), h1.into_authority(true)),
        ("zone-b".to_string(), h2.into_authority(true)),
    ]);

    let name = LowerName::from(Name::from_str("svc.group.ns.zone-c.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;
    assert!(matches!(result.outcome, LookupControlFlow::Skip));
    assert!(result.handler_name.is_none());
}

#[test]
fn is_empty_true_for_empty_chain() {
    let chain = AuthorityChain::new(vec![]);
    assert!(chain.is_empty());
}

#[test]
fn is_empty_false_for_non_empty_chain() {
    let chain = AuthorityChain::new(vec![("break".to_string(), break_authority())]);
    assert!(!chain.is_empty());
}

#[tokio::test]
async fn break_result_stops_chain_and_returns_handler_name() {
    let chain = AuthorityChain::new(vec![
        ("breaker".to_string(), break_authority()),
        ("should-not-reach".to_string(), error_handler()),
    ]);

    let name = LowerName::from(Name::from_str("anything.example.com.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    // An empty answer set is the authoritative adapter's NODATA.
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("breaker"));
}

#[tokio::test]
async fn break_error_propagated_with_handler_name() {
    let chain = AuthorityChain::new(vec![("error-handler".to_string(), error_handler())]);

    let name = LowerName::from(Name::from_str("anything.example.com.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(result.outcome, LookupControlFlow::Break(Err(_))));
    assert!(
        result.authoritative,
        "an error from a zone owner carries AA"
    );
    assert_eq!(result.handler_name.as_deref(), Some("error-handler"));
}

#[tokio::test]
async fn authoritative_negative_carries_apex_soa() {
    use doggy_dns_nacos::test_support::TestCatalog;

    let authority = doggy_dns_nacos::authority::NacosAuthority::new(
        Arc::new(TestCatalog::new()),
        zones(&["nacos.local."]),
        60,
    );
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority.into_authority(true))]);

    let name = LowerName::from(Name::from_str("missing.nacos.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) = result.outcome
    else {
        panic!("a miss in the zone must be an authoritative negative");
    };
    assert_eq!(soa.name, Name::from_str("nacos.local.").unwrap());
    assert_eq!(soa.ttl, 60);
}

#[tokio::test]
async fn external_servfail_falls_through_to_a_later_answer() {
    let chain = AuthorityChain::new(vec![
        ("native".to_string(), external_servfail()),
        ("forward".to_string(), external_answer()),
    ]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::External(_)))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("forward"));
}

#[tokio::test]
async fn external_servfail_is_returned_when_nothing_else_answers() {
    let chain = AuthorityChain::new(vec![
        ("native".to_string(), external_servfail()),
        ("forward".to_string(), external_skip()),
    ]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(
        result.outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("native"));
}

#[tokio::test]
async fn first_continue_is_kept_when_later_handlers_continue_too() {
    let later = external_authority(MockZoneHandler::new(
        ZoneType::External,
        ".",
        |_, _, _, _| LookupControlFlow::Continue(Err(LookupError::NameExists)),
    ));
    let chain = AuthorityChain::new(vec![
        ("native".to_string(), external_servfail()),
        ("later".to_string(), later),
    ]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(
        result.outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("native"));
}

#[tokio::test]
async fn continue_ok_is_returned_as_a_fallback() {
    let chain = AuthorityChain::new(vec![
        ("external".to_string(), external_continue_answer()),
        ("later".to_string(), external_skip()),
    ]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    match result.outcome {
        LookupControlFlow::Continue(Ok(AuthorityResponse::External(lookup))) => {
            assert_eq!(lookup.iter().count(), 1, "the provisional answer survives");
        }
        other => panic!("expected a Continue(External) fallback, got {other}"),
    }
    assert_eq!(result.handler_name.as_deref(), Some("external"));
}

#[tokio::test]
async fn external_nxdomain_does_not_fall_through() {
    let chain = AuthorityChain::new(vec![
        ("forward".to_string(), external_nxdomain()),
        ("native".to_string(), external_answer()),
    ]);
    let name = LowerName::from(Name::from_str("missing.example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("forward"));
}

#[tokio::test]
async fn external_negative_is_not_authoritative_and_has_no_soa() {
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            |_, _, _, _| LookupControlFlow::Break(Err(LookupError::NameExists)),
        )),
    )]);

    let name = LowerName::from(Name::from_str("missing.example.com.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(!result.authoritative);
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Err(LookupError::NameExists))
    ));
}

/// The adapter owns the apex SOA, so a negative answer costs exactly one
/// handler lookup: the answer itself. It used to cost a second one that went
/// back to the handler for the apex record.
#[tokio::test]
async fn adapter_negative_costs_one_lookup() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let handler = MockZoneHandler::new(ZoneType::Primary, "example.com.", move |_, _, _, _| {
        counted.fetch_add(1, Ordering::Relaxed);
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let chain = AuthorityChain::new(vec![(
        "counting".to_string(),
        authoritative_authority(handler, test_soa("example.com.", 60), 60),
    )]);

    for name in ["missing.example.com.", "other.example.com."] {
        let result = chain
            .resolve(
                &LowerName::from(Name::from_str(name).unwrap()),
                RecordType::A,
                None,
                DEFAULT_VIEW_ID,
            )
            .await;
        assert!(
            matches!(
                result.outcome,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
            ),
            "{name} must answer a negative"
        );
    }

    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "each negative must cost exactly its own answer lookup"
    );
}

#[tokio::test]
async fn non_authoritative_negative_surfaces_its_soa() {
    let chain = AuthorityChain::new(vec![(
        "forward".to_string(),
        external_authority(external_negative_soa(ResponseCode::NXDomain)),
    )]);
    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
        DnsError::NoRecordsFound(no_records),
    )))) = result.outcome
    else {
        panic!("the carried negative must reach the resolve result");
    };
    let soa = no_records
        .soa
        .as_ref()
        .expect("the carried SOA must survive the adapter");
    assert_eq!(soa.ttl, 60);
    assert!(
        !result.authoritative,
        "an external handler does not own the answer"
    );
}

#[tokio::test]
async fn bare_nxdomain_error_still_carries_no_soa() {
    let chain = AuthorityChain::new(vec![("forward".to_string(), external_nxdomain())]);
    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    ));
}

/// A plugin-level handler whose per-zone mode differs from its default: exactly
/// what a `sql` plugin holding an authoritative zone beside an overlay looks
/// like on the error path.
struct MixedModeHandler;

#[async_trait]
impl AuthorityHandler for MixedModeHandler {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    }

    fn is_authoritative(&self) -> bool {
        true
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        name.to_string().starts_with("auth.")
    }
}

/// A positive answer that also carries the zone's NS records in the authority
/// section is still a positive, not a referral: the overlay must keep its
/// answers and break with the overlay class.
#[tokio::test]
async fn overlay_answer_with_authority_ns_keeps_its_answers() {
    let handler = MockZoneHandler::new(ZoneType::External, ".", |name, _, _, _| {
        let mut message = Message::new(1, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NoError;
        message.add_answer(Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::A(A(Ipv4Addr::new(203, 0, 113, 1))),
        ));
        message.authorities.push(Record::from_rdata(
            Name::from_str("example.com.").unwrap(),
            60,
            RData::NS(NS(Name::from_str("ns.example.com.").unwrap())),
        ));
        LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
    });
    let chain = AuthorityChain::new(vec![(
        "overlay".to_string(),
        Arc::new(ZoneAuthority::overlay(Arc::new(handler))) as Arc<dyn AuthorityHandler>,
    )]);
    let name = LowerName::from(Name::from_str("www.example.com.").unwrap());

    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    match result.outcome {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { answers, .. })) => {
            assert_eq!(answers.len(), 1, "the answer must survive beside the NS");
        }
        other => panic!("expected an overlay answer, got {other}"),
    }
    assert_eq!(result.handler_name.as_deref(), Some("overlay"));
}

/// A negative verdict on the error channel is a name verdict, not a backend
/// failure: the overlay skips it for a resolver behind it instead of turning it
/// into a final NXDOMAIN/NODATA.
#[tokio::test]
async fn overlay_negative_net_error_is_skipped() {
    for response_code in [ResponseCode::NXDomain, ResponseCode::NoError] {
        let handler =
            MockZoneHandler::new(ZoneType::External, ".", move |name, record_type, _, _| {
                let mut query = Query::new();
                query.set_name(Name::from(name.clone()));
                query.set_query_type(record_type);
                let error = NetError::Dns(DnsError::NoRecordsFound(NoRecords::new(
                    query,
                    response_code,
                )));
                LookupControlFlow::Break(Err(LookupError::NetError(error)))
            });
        let chain = AuthorityChain::new(vec![(
            "overlay".to_string(),
            Arc::new(ZoneAuthority::overlay(Arc::new(handler))) as Arc<dyn AuthorityHandler>,
        )]);
        let name = LowerName::from(Name::from_str("missing.example.com.").unwrap());

        let result = chain
            .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
            .await;

        assert!(
            matches!(result.outcome, LookupControlFlow::Skip),
            "{response_code:?} must fall through, got {}",
            result.outcome
        );
    }
}

#[tokio::test]
async fn an_error_reports_the_mode_of_the_zone_that_failed() {
    let handler: Arc<dyn AuthorityHandler> = Arc::new(MixedModeHandler);
    let chain = AuthorityChain::new(vec![("mixed".to_string(), handler)]);

    for (name, authoritative) in [("auth.example.com.", true), ("overlay.example.com.", false)] {
        let result = chain
            .resolve(
                &LowerName::from(Name::from_str(name).unwrap()),
                RecordType::A,
                None,
                DEFAULT_VIEW_ID,
            )
            .await;
        assert!(matches!(result.outcome, LookupControlFlow::Break(Err(_))));
        assert_eq!(result.authoritative, authoritative, "{name}");
    }
}
