#![allow(clippy::disallowed_methods)]

use doggy_dns_nacos::authority::{CatalogAnswer, CatalogPeek, NacosAuthority, ServiceCatalog};
use doggy_dns_nacos::test_support::{TestCatalog, instances, qname};
use doggy_dns_nacos::watcher::{CachedInstance, usable_instances};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::explain::{
    AuthorityExplain, CacheExplain, ExplainDetail, NacosExplain, ResultExplain,
};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use nacos_sdk::api::naming::ServiceInstance;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

/// Query through the production path: `into_authority` hands the chain an
/// `AuthorityHandler`, and this is the call the handler makes.
async fn lookup(
    authority: &dyn AuthorityHandler,
    name: &LowerName,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse> {
    authority
        .lookup(
            name,
            record_type,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
}

fn make_test_cache() -> Arc<TestCatalog> {
    let cache = Arc::new(TestCatalog::new());
    // Keys are stored lowercase since DNS names are case-insensitive
    cache.insert(
        "user-service".to_string(),
        vec![
            cached_instance("10.0.1.5", 1000, false),
            cached_instance("10.0.1.6", 1000, false),
        ],
    );
    cache
}

fn zones() -> Vec<LowerName> {
    vec![LowerName::from(
        Name::from_str("nacos.local.").expect("zone name"),
    )]
}

#[tokio::test]
async fn resolves_known_service() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.nacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 2);
            assert!(additionals.is_empty());
        }
        other => panic!("expected an authoritative answer, got {other}"),
    }
}

#[tokio::test]
async fn resolves_dotted_service_name() {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "com.example.api".to_string(),
        vec![cached_instance("10.0.2.7", 1000, false)],
    );
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("com.example.api.nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an authoritative answer, got {other}"),
    }
}

#[tokio::test]
async fn unknown_service_in_zone_returns_authoritative_nxdomain() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("unknown.nacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, soa })) => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.name, Name::from_str("nacos.local.").unwrap());
            assert_eq!(soa.ttl, 6);
        }
        other => panic!("unknown service inside the zone must be NXDOMAIN, got {other}"),
    }
}

#[tokio::test]
async fn malformed_name_in_zone_returns_nxdomain() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    // A label whose text contains an escaped dot must not alias the canonical
    // dotted service spelling, so the authority answers NXDOMAIN.
    let name = qname("user\\.service.nacos.local.");

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
}

#[tokio::test]
async fn zone_apex_returns_nodata() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("nacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
}

#[tokio::test]
async fn zone_apex_soa_query_returns_soa_record() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::SOA).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
            let record = &answers[0];
            assert_eq!(&record.name, &Name::from_str("nacos.local.").unwrap());
            assert_eq!(record.ttl, 6);
            let RData::SOA(soa) = &record.data else {
                panic!("expected SOA rdata, got {:?}", record.data);
            };
            assert_eq!(soa.minimum, 6);
            assert_eq!(&soa.mname, &Name::from_str("nacos.local.").unwrap());
        }
        other => panic!("expected an apex SOA answer, got {other}"),
    }
}

#[tokio::test]
async fn zone_apex_ns_without_nameservers_returns_nodata() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::NS).await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
}

#[tokio::test]
async fn zone_apex_ns_query_returns_configured_nameservers() {
    let cache = make_test_cache();
    let authority = NacosAuthority::with_nameservers(
        cache,
        zones(),
        6,
        vec![
            Name::from_str("ns1.example.com.").unwrap(),
            Name::from_str("ns2.example.com.").unwrap(),
        ],
    )
    .into_authority(true);

    let name = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::NS).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 2);
            for (record, expected) in answers.iter().zip(["ns1.example.com.", "ns2.example.com."]) {
                assert_eq!(&record.name, &Name::from_str("nacos.local.").unwrap());
                assert_eq!(record.ttl, 6);
                let RData::NS(target) = &record.data else {
                    panic!("expected NS rdata, got {:?}", record.data);
                };
                assert_eq!(target.0, Name::from_str(expected).unwrap());
            }
        }
        other => panic!("expected an apex NS answer, got {other}"),
    }
}

#[tokio::test]
async fn soa_mname_is_the_first_nameserver_when_configured() {
    let cache = make_test_cache();
    let authority = NacosAuthority::with_nameservers(
        cache,
        zones(),
        6,
        vec![
            Name::from_str("ns1.example.com.").unwrap(),
            Name::from_str("ns2.example.com.").unwrap(),
        ],
    )
    .into_authority(true);

    let name = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::SOA).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            let record = answers.first().expect("apex SOA query returns one record");
            let RData::SOA(soa) = &record.data else {
                panic!("expected SOA rdata, got {:?}", record.data);
            };
            assert_eq!(&soa.mname, &Name::from_str("ns1.example.com.").unwrap());
        }
        other => panic!("expected an apex SOA answer, got {other}"),
    }
}

#[tokio::test]
async fn family_without_records_returns_nodata() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.nacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::AAAA).await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                ..
            }))
        ),
        "A-only service queried for AAAA must be NODATA, not NXDOMAIN"
    );
}

#[tokio::test]
async fn a_query_returns_only_a_records() {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "user-service".to_string(),
        vec![
            cached_instance("10.0.1.5", 1000, false),
            cached_instance("2001:db8::1", 1000, false),
        ],
    );
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::A);
        }
        other => panic!("expected an A answer, got {other}"),
    }
}

#[tokio::test]
async fn aaaa_query_returns_only_aaaa_records() {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "user-service".to_string(),
        vec![
            cached_instance("10.0.1.5", 1000, false),
            cached_instance("2001:db8::1", 1000, false),
        ],
    );
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.nacos.local.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::AAAA).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::AAAA);
        }
        other => panic!("expected an AAAA answer, got {other}"),
    }
}

#[tokio::test]
async fn unsupported_query_type_on_known_service_returns_nodata() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.nacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::MX).await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
}

#[tokio::test]
async fn skips_wrong_zone() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("www.google.com.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    assert!(matches!(result, LookupControlFlow::Skip));
}

#[tokio::test]
async fn skips_sibling_zone_with_shared_suffix() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("user-service.evilnacos.local.").unwrap());

    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    assert!(matches!(result, LookupControlFlow::Skip));
}

/// The apex SOA is built once. Rebuilding it per answer was the cost; equal
/// rdata across calls is what a caller can observe, so assert that plus the
/// fact that a negative answer and an apex SOA query publish the same record.
#[tokio::test]
async fn apex_soa_is_identical_across_lookups() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);
    let apex = LowerName::from(Name::from_str("nacos.local.").unwrap());

    let mut soas = Vec::new();
    for _ in 0..3 {
        match lookup(authority.as_ref(), &apex, RecordType::SOA).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
                soas.push(
                    answers
                        .first()
                        .expect("apex SOA query returns one record")
                        .clone(),
                );
            }
            other => panic!("expected an apex SOA answer, got {other}"),
        }
    }

    assert!(
        soas.windows(2).all(|pair| pair[0].data == pair[1].data
            && pair[0].name == pair[1].name
            && pair[0].ttl == pair[1].ttl),
        "repeated apex SOA lookups must return the same record"
    );
}

#[tokio::test]
async fn apex_soa_matches_the_record_a_negative_answer_carries() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);
    let apex = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let missing = LowerName::from(Name::from_str("unknown.nacos.local.").unwrap());

    let published = match lookup(authority.as_ref(), &apex, RecordType::SOA).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            answers.first().cloned()
        }
        other => panic!("expected an apex SOA, got {other}"),
    };

    let result = lookup(authority.as_ref(), &missing, RecordType::A).await;

    let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) = result else {
        panic!("a miss inside the zone must be an authoritative negative");
    };
    let published = published.expect("the apex publishes one SOA");
    assert_eq!(
        (soa.name.clone(), soa.data.clone()),
        (published.name, published.data),
        "the adapter must carry the same SOA the zone publishes"
    );
}

/// Stands in for the Nacos client cache. Every in-zone query goes through it,
/// and it records the names so the test can prove when the catalog is and is not
/// consulted.
struct FakeCatalog {
    answer: CatalogAnswer,
    peek: CatalogPeek,
    asked: Arc<Mutex<Vec<String>>>,
    peeked: Arc<Mutex<Vec<String>>>,
}

impl FakeCatalog {
    fn new(answer: CatalogAnswer) -> Arc<Self> {
        let peek = match &answer {
            CatalogAnswer::Unavailable => CatalogPeek::Local(CatalogAnswer::Unavailable),
            _ => CatalogPeek::Cached(answer.clone()),
        };
        Self::with_peek(answer, peek)
    }

    fn with_peek(answer: CatalogAnswer, peek: CatalogPeek) -> Arc<Self> {
        Arc::new(Self {
            answer,
            peek,
            asked: Arc::new(Mutex::new(Vec::new())),
            peeked: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("no poisoned mutex").clone()
    }

    fn peeked(&self) -> Vec<String> {
        self.peeked.lock().expect("no poisoned mutex").clone()
    }
}

impl ServiceCatalog for FakeCatalog {
    async fn instances(&self, service: &str) -> CatalogAnswer {
        self.asked
            .lock()
            .expect("no poisoned mutex")
            .push(service.to_string());
        self.answer.clone()
    }

    async fn peek(&self, service: &str) -> CatalogPeek {
        self.peeked
            .lock()
            .expect("no poisoned mutex")
            .push(service.to_string());
        self.peek.clone()
    }
}

fn catalog_authority(
    answer: Option<Arc<[CachedInstance]>>,
) -> (NacosAuthority<FakeCatalog>, Arc<FakeCatalog>) {
    let answer = match answer {
        Some(instances) => CatalogAnswer::Instances(instances),
        None => CatalogAnswer::Unknown,
    };
    let catalog = FakeCatalog::new(answer);
    let authority = NacosAuthority::new(catalog.clone(), zones(), 6);
    (authority, catalog)
}

fn unavailable_catalog_authority() -> (NacosAuthority<FakeCatalog>, Arc<FakeCatalog>) {
    let catalog = FakeCatalog::new(CatalogAnswer::Unavailable);
    let authority = NacosAuthority::new(catalog.clone(), zones(), 6);
    (authority, catalog)
}

/// The authority keeps no copy of the instance list: both queries for the same
/// name read the catalog, so a deletion the client has already absorbed cannot
/// be answered from a stale second copy.
#[tokio::test]
async fn every_in_zone_address_query_is_answered_from_the_catalog() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    for _ in 0..2 {
        let result = lookup(
            authority.as_ref(),
            &qname("late-service.nacos.local."),
            RecordType::A,
        )
        .await;

        match result {
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
                assert_eq!(answers.len(), 1);
                assert_eq!(answers[0].data.to_string(), "10.9.9.9");
            }
            other => panic!("expected the catalog instance to answer, got {other}"),
        }
    }

    assert_eq!(
        catalog.asked(),
        vec!["late-service".to_string(), "late-service".to_string()],
        "every query must read the catalog, with the service name the labels map to"
    );
}

/// Labels above the zone are the service name; group and namespace are client
/// configuration, not DNS labels.
#[tokio::test]
async fn labels_above_the_zone_are_part_of_the_service_name() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.8.8.8"])));
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("late-service.other_group.public.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(
        catalog.asked(),
        vec!["late-service.other_group.public".to_string()]
    );
}

#[tokio::test]
async fn a_catalog_without_the_service_answers_nxdomain() {
    let (authority, catalog) = catalog_authority(None);
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("never-registered.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                ..
            }))
        ),
        "a name the catalog does not know must stay authoritative NXDOMAIN, got {result}"
    );
    assert_eq!(catalog.asked().len(), 1);
}

/// A backend failure is not a negative answer: SERVFAIL tells the client to try
/// again, where NXDOMAIN would be cached as "this name does not exist" for the
/// whole TTL and outlive a short Nacos outage.
#[tokio::test]
async fn a_catalog_backend_failure_answers_servfail() {
    let (authority, catalog) = unavailable_catalog_authority();
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("during-outage.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "a catalog that cannot answer must not turn an outage into NXDOMAIN, got {result}"
    );
    assert_eq!(catalog.asked().len(), 1);
}

/// A catalog that distinguishes "known service, no usable address" answers
/// NODATA. The production client cannot: an empty cache read has no presence
/// flag, so it stays a miss and the watcher answers NXDOMAIN. This pins the
/// adapter branch for a catalog that does carry the distinction.
#[tokio::test]
async fn a_catalog_answer_with_no_usable_instance_is_nodata() {
    let (authority, _catalog) = catalog_authority(Some(Arc::from(Vec::<CachedInstance>::new())));
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("draining.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                ..
            }))
        ),
        "an existing service with no usable instance is NODATA, got {result}"
    );
}

/// Non-address queries also read the catalog: without a local copy the authority
/// cannot tell an existing service from an unknown one any other way, and the
/// two must answer NODATA and NXDOMAIN respectively.
#[tokio::test]
async fn non_address_queries_consult_the_catalog_and_answer_nodata() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("late-service.nacos.local."),
        RecordType::MX,
    )
    .await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
    assert_eq!(catalog.asked().len(), 1);
}

#[tokio::test]
async fn non_address_queries_without_a_catalog_answer_are_nxdomain() {
    for rtype in [RecordType::MX, RecordType::SRV, RecordType::TXT] {
        let (authority, catalog) = catalog_authority(None);
        let authority = authority.into_authority(true);

        let result = lookup(
            authority.as_ref(),
            &qname("never-registered.nacos.local."),
            rtype,
        )
        .await;

        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "{rtype} on an unknown name stays NXDOMAIN, got {result}"
        );
        assert_eq!(catalog.asked().len(), 1);
    }
}

#[tokio::test]
async fn names_outside_the_zone_never_consult_the_catalog() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let result = lookup(authority.as_ref(), &qname("www.google.com."), RecordType::A).await;

    assert!(matches!(result, LookupControlFlow::Skip));
    assert!(
        catalog.asked().is_empty(),
        "another zone's names must not be sent to Nacos, got {:?}",
        catalog.asked()
    );
}

#[tokio::test]
async fn the_zone_apex_never_consults_the_catalog() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let result = lookup(authority.as_ref(), &qname("nacos.local."), RecordType::SOA).await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert!(catalog.asked().is_empty(), "{:?}", catalog.asked());
}

#[tokio::test]
async fn a_minimal_service_name_resolves_from_the_catalog() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("user-service.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(catalog.asked(), vec!["user-service".to_string()]);
}

/// A client sends the QNAME in whatever case it likes. The cache key is
/// lowercase, and the only reason it matches is that the server hands every
/// handler a `LowerName` - so this is the contract the refactor relies on.
#[tokio::test]
async fn uppercase_wire_name_resolves_from_the_lowercase_cache() {
    let cache = make_test_cache();
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let name = LowerName::from(Name::from_str("USER-SERVICE.NACOS.LOCAL.").unwrap());
    let result = lookup(authority.as_ref(), &name, RecordType::A).await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 2, "both seeded instances answer");
        }
        other => panic!("uppercase QNAME must still resolve, got {other}"),
    }
}

/// Multiple zones: the longest suffix wins, and each zone publishes its own
/// apex SOA/NS rather than the first zone's.
#[tokio::test]
async fn multiple_zones_use_the_longest_match_and_their_own_apex() {
    let parent = LowerName::from(Name::from_str("parent.test.").expect("parent"));
    let child = LowerName::from(Name::from_str("child.parent.test.").expect("child"));
    let nameservers = vec![Name::from_str("ns1.parent.test.").expect("nameserver")];
    let catalog = FakeCatalog::new(CatalogAnswer::Instances(instances(&["10.7.7.7"])));
    let authority = NacosAuthority::with_nameservers(
        catalog.clone(),
        vec![parent.clone(), child.clone()],
        6,
        nameservers,
    )
    .into_authority(true);

    // `svc.child.parent.` is one label under the child zone, not two under the
    // parent: the longest match must decide which labels form the service.
    let result = lookup(
        authority.as_ref(),
        &qname("svc.child.parent.test."),
        RecordType::A,
    )
    .await;
    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(catalog.asked(), vec!["svc".to_string()]);

    for (apex, expected) in [
        (
            parent.clone(),
            Name::from_str("parent.test.").expect("name"),
        ),
        (
            child.clone(),
            Name::from_str("child.parent.test.").expect("name"),
        ),
    ] {
        let soa = match lookup(authority.as_ref(), &apex, RecordType::SOA).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => answers
                .first()
                .expect("apex SOA query returns one record")
                .clone(),
            other => panic!("expected an apex SOA for {apex}, got {other}"),
        };
        assert_eq!(soa.name, expected, "each zone keeps its own SOA owner");

        let ns = match lookup(authority.as_ref(), &apex, RecordType::NS).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => answers
                .iter()
                .map(|record| record.name.clone())
                .collect::<Vec<_>>(),
            other => panic!("expected apex NS for {apex}, got {other}"),
        };
        assert_eq!(ns, vec![expected], "each zone keeps its own apex NS owner");
    }

    // A negative under the child carries the child's SOA. A fresh catalog
    // answers Unknown, so the name really is a miss.
    let catalog = FakeCatalog::new(CatalogAnswer::Unknown);
    let authority = NacosAuthority::with_nameservers(
        catalog,
        vec![parent, child],
        6,
        vec![Name::from_str("ns1.parent.test.").expect("nameserver")],
    )
    .into_authority(true);
    let result = lookup(
        authority.as_ref(),
        &qname("missing.child.parent.test."),
        RecordType::A,
    )
    .await;
    let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) = result else {
        panic!("a miss under the child must be an authoritative negative");
    };
    assert_eq!(
        soa.name,
        Name::from_str("child.parent.test.").expect("name")
    );
}

/// An overlay Nacos plugin owns no negatives: positives are non-authoritative
/// and every negative goes to a later resolver.
#[tokio::test]
async fn an_overlay_hands_positives_out_and_negatives_on() {
    let (authority, _catalog) = catalog_authority(Some(instances(&["10.6.6.6"])));
    let overlay = authority.into_authority(false);

    let positive = lookup(
        overlay.as_ref(),
        &qname("user-service.nacos.local."),
        RecordType::A,
    )
    .await;
    assert!(
        matches!(
            positive,
            LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
        ),
        "an overlay positive is AA=0/RA=1, got {positive}"
    );

    // A different authority whose catalog answers Unknown for every name.
    let (missing_authority, _catalog) = catalog_authority(None);
    let overlay = missing_authority.into_authority(false);
    let negative = lookup(
        overlay.as_ref(),
        &qname("missing.nacos.local."),
        RecordType::A,
    )
    .await;
    assert!(
        matches!(negative, LookupControlFlow::Skip),
        "an overlay negative falls through, got {negative}"
    );

    let (unavailable, _catalog) = unavailable_catalog_authority();
    let failure = unavailable.into_authority(false);
    let result = lookup(
        failure.as_ref(),
        &qname("during-outage.nacos.local."),
        RecordType::A,
    )
    .await;
    assert!(
        matches!(
            result,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "an overlay failure is provisional, got {result}"
    );
}

#[tokio::test]
async fn a_wildcard_query_is_not_read_as_the_zone_apex() {
    // `num_labels()` discounts a leading `*`, so a label-count comparison would
    // treat `*.nacos.local.` as the apex and answer NODATA instead of the
    // service miss (NXDOMAIN).
    let (authority, _catalog) = catalog_authority(None);
    let authority = authority.into_authority(true);
    let result = lookup(authority.as_ref(), &qname("*.nacos.local."), RecordType::A).await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                ..
            }))
        ),
        "a wildcard label is a service name, not the apex: {result}"
    );
}

fn cached_instance(ip: &str, weight: u32, weighted: bool) -> CachedInstance {
    CachedInstance {
        ip: ip.parse().expect("test address"),
        weight,
        weighted,
    }
}

fn weighted_catalog_authority(
    entries: &[(&str, u32, bool)],
    authoritative: bool,
) -> Arc<dyn AuthorityHandler> {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "weighted-service".to_string(),
        entries
            .iter()
            .map(|(ip, weight, weighted)| cached_instance(ip, *weight, *weighted))
            .collect(),
    );
    NacosAuthority::new(cache, zones(), 6).into_authority(authoritative)
}

#[tokio::test]
async fn any_usable_instance_metadata_enables_weighted_response() {
    let authority = weighted_catalog_authority(
        &[
            ("10.0.1.5", 500, false),
            ("10.0.1.6", 1500, true),
            ("10.0.1.7", 0, false),
        ],
        true,
    );

    let result = lookup(
        authority.as_ref(),
        &qname("weighted-service.nacos.local."),
        RecordType::A,
    )
    .await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            overlay,
        })) => {
            assert_eq!(start, 0);
            assert!(!overlay);
            assert!(additionals.is_empty());
            assert_eq!(
                answers
                    .iter()
                    .map(|record| record.data.to_string())
                    .collect::<Vec<_>>(),
                ["10.0.1.5", "10.0.1.6", "10.0.1.7"]
            );
            assert_eq!(weights.as_ref(), &[500, 1500, 0]);
        }
        other => panic!("expected a weighted answer, got {other}"),
    }
}

#[tokio::test]
async fn weighted_nacos_overlay_sets_the_overlay_flag() {
    let authority = weighted_catalog_authority(&[("10.0.1.5", 1000, true)], false);

    let result = lookup(
        authority.as_ref(),
        &qname("weighted-service.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Weighted { overlay: true, .. }))
        ),
        "a non-authoritative weighted answer must be a weighted overlay, got {result}"
    );
}

#[tokio::test]
async fn weighted_family_with_all_zero_weights_returns_nodata() {
    let authority = weighted_catalog_authority(
        &[
            ("10.0.1.5", 0, true),
            ("10.0.1.6", 0, false),
            ("2001:db8::1", 700, false),
        ],
        true,
    );
    let name = qname("weighted-service.nacos.local.");

    let v4 = lookup(authority.as_ref(), &name, RecordType::A).await;
    match v4 {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, soa })) => {
            assert_eq!(response_code, ResponseCode::NoError);
            assert_eq!(soa.name, Name::from_str("nacos.local.").expect("zone name"));
        }
        other => panic!("an all-zero A RRset must be NODATA, got {other}"),
    }

    let v6 = lookup(authority.as_ref(), &name, RecordType::AAAA).await;
    match v6 {
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers, weights, ..
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(weights.as_ref(), &[700]);
        }
        other => panic!("a positive AAAA weight must stay answerable, got {other}"),
    }
}

#[tokio::test]
async fn weighted_metadata_does_not_change_non_address_queries() {
    let authority = weighted_catalog_authority(&[("10.0.1.5", 1000, true)], true);

    let result = lookup(
        authority.as_ref(),
        &qname("weighted-service.nacos.local."),
        RecordType::MX,
    )
    .await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
}

async fn explain(
    authority: &dyn AuthorityHandler,
    name: &str,
    record_type: RecordType,
) -> AuthorityExplain {
    authority
        .explain(&qname(name), record_type, DEFAULT_VIEW_ID)
        .await
        .expect("authority claims in-zone names")
}

fn nacos_detail(explain: &AuthorityExplain) -> &NacosExplain {
    match &explain.detail {
        ExplainDetail::Nacos(nacos) => nacos,
        other => panic!("expected nacos detail, got {other:?}"),
    }
}

fn cached_hit() -> Option<CacheExplain> {
    Some(CacheExplain {
        state: "hit",
        remaining_ttl_secs: None,
    })
}

#[tokio::test]
async fn explain_reports_a_plain_hit_without_consulting_instances() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let explained = explain(
        authority.as_ref(),
        "late-service.nacos.local.",
        RecordType::A,
    )
    .await;

    assert_eq!(explained.matched_zone, Some(zones()[0].clone()));
    assert_eq!(explained.authoritative, Some(true));
    assert_eq!(explained.reason, None);
    let detail = nacos_detail(&explained);
    assert_eq!(detail.cache, cached_hit());
    assert_eq!(detail.weighted, Some(false));
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NOERROR".into(),
            aa: true,
            ra: false,
        })
    );
    assert!(
        catalog.asked().is_empty(),
        "explain must not call the query path"
    );
    assert_eq!(catalog.peeked(), vec!["late-service".to_string()]);
}

#[tokio::test]
async fn explain_reports_weighted_positive_answers() {
    let answer: Arc<[CachedInstance]> = vec![cached_instance("10.0.1.5", 500, true)].into();
    let catalog = FakeCatalog::new(CatalogAnswer::Instances(Arc::clone(&answer)));
    let authority = NacosAuthority::new(catalog, zones(), 6).into_authority(true);

    let explained = explain(
        authority.as_ref(),
        "weighted-service.nacos.local.",
        RecordType::A,
    )
    .await;

    assert_eq!(explained.reason, None);
    let detail = nacos_detail(&explained);
    assert_eq!(detail.cache, cached_hit());
    assert_eq!(detail.weighted, Some(true));
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NOERROR".into(),
            aa: true,
            ra: false,
        })
    );
}

#[tokio::test]
async fn explain_reports_nodata_for_a_family_the_service_lacks() {
    let (authority, _catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    let explained = explain(
        authority.as_ref(),
        "late-service.nacos.local.",
        RecordType::AAAA,
    )
    .await;

    assert_eq!(explained.reason, None);
    let detail = nacos_detail(&explained);
    assert_eq!(detail.cache, cached_hit());
    assert_eq!(detail.weighted, None);
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NODATA".into(),
            aa: true,
            ra: false,
        })
    );
}

#[tokio::test]
async fn explain_reports_nxdomain_for_an_unknown_service() {
    let (authority, _catalog) = catalog_authority(None);
    let authority = authority.into_authority(true);

    let explained = explain(
        authority.as_ref(),
        "never-registered.nacos.local.",
        RecordType::A,
    )
    .await;

    assert_eq!(explained.reason, None);
    let detail = nacos_detail(&explained);
    assert_eq!(detail.cache, cached_hit());
    assert_eq!(detail.weighted, None);
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NXDOMAIN".into(),
            aa: true,
            ra: false,
        })
    );
}

#[tokio::test]
async fn explain_reports_failure_as_lookup_error() {
    let (authority, _catalog) = unavailable_catalog_authority();
    let authority = authority.into_authority(true);

    let explained = explain(
        authority.as_ref(),
        "during-outage.nacos.local.",
        RecordType::A,
    )
    .await;

    assert_eq!(explained.reason, Some("lookup_error"));
    let detail = nacos_detail(&explained);
    assert_eq!(detail.cache, None);
    assert_eq!(detail.result, None);
    assert_eq!(detail.weighted, None);
}

#[tokio::test]
async fn explain_cache_miss_does_not_invent_a_verdict() {
    let catalog = FakeCatalog::with_peek(
        CatalogAnswer::Instances(instances(&["10.9.9.9"])),
        CatalogPeek::Miss,
    );
    let authority = NacosAuthority::new(catalog.clone(), zones(), 6).into_authority(true);

    let explained = explain(authority.as_ref(), "unseen.nacos.local.", RecordType::A).await;

    assert_eq!(explained.reason, Some("cache_miss"));
    let detail = nacos_detail(&explained);
    assert_eq!(
        detail.cache,
        Some(CacheExplain {
            state: "miss",
            remaining_ttl_secs: None,
        })
    );
    assert_eq!(detail.result, None);
    assert_eq!(detail.weighted, None);
    assert!(catalog.asked().is_empty());
}

#[tokio::test]
async fn explain_overlay_skips_negatives_and_classes_positives() {
    let (missing, _catalog) = catalog_authority(None);
    let overlay = missing.into_authority(false);
    let explained = explain(overlay.as_ref(), "missing.nacos.local.", RecordType::A).await;
    assert_eq!(explained.reason, Some("overlay_negative_skip"));
    assert_eq!(nacos_detail(&explained).result, None);

    let (positive, _catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let overlay = positive.into_authority(false);
    let explained = explain(overlay.as_ref(), "late-service.nacos.local.", RecordType::A).await;
    assert_eq!(explained.reason, None);
    assert_eq!(
        nacos_detail(&explained).result,
        Some(ResultExplain {
            status: "NOERROR".into(),
            aa: false,
            ra: true,
        })
    );
}

#[tokio::test]
async fn explain_answers_the_zone_apex_locally() {
    let catalog = FakeCatalog::new(CatalogAnswer::Instances(instances(&["10.9.9.9"])));
    let authority = NacosAuthority::new(catalog.clone(), zones(), 6).into_authority(true);

    let soa = explain(authority.as_ref(), "nacos.local.", RecordType::SOA).await;
    assert_eq!(soa.matched_zone, Some(zones()[0].clone()));
    assert_eq!(soa.reason, None);
    let detail = nacos_detail(&soa);
    assert_eq!(detail.cache, None);
    assert_eq!(detail.weighted, None);
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NOERROR".into(),
            aa: true,
            ra: false,
        })
    );

    let nodata = explain(authority.as_ref(), "nacos.local.", RecordType::A).await;
    assert_eq!(nodata.reason, None);
    let detail = nacos_detail(&nodata);
    assert_eq!(detail.cache, None);
    assert_eq!(detail.weighted, None);
    assert_eq!(
        detail.result,
        Some(ResultExplain {
            status: "NODATA".into(),
            aa: true,
            ra: false,
        })
    );
    assert!(catalog.asked().is_empty());
    assert!(catalog.peeked().is_empty());
}

#[tokio::test]
async fn explain_returns_none_outside_the_zone() {
    let (authority, catalog) = catalog_authority(Some(instances(&["10.9.9.9"])));
    let authority = authority.into_authority(true);

    assert!(
        authority
            .explain(&qname("www.google.com."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );
    assert!(catalog.asked().is_empty());
    assert!(catalog.peeked().is_empty());
}

fn service_instance_with_weight(ip: &str, weight: f64, weighted: bool) -> ServiceInstance {
    let mut metadata = std::collections::HashMap::new();
    if weighted {
        metadata.insert("dns.weighted".to_string(), "true".to_string());
    }
    ServiceInstance {
        instance_id: None,
        ip: ip.to_string(),
        port: 8080,
        weight,
        healthy: true,
        enabled: true,
        ephemeral: true,
        cluster_name: None,
        service_name: None,
        metadata,
    }
}

#[tokio::test]
async fn weighted_metadata_edge_weights_are_preserved_or_zeroed() {
    let usable = usable_instances(&[
        service_instance_with_weight("10.0.1.5", 0.0004, true),
        service_instance_with_weight("10.0.1.6", 2.5, true),
        service_instance_with_weight("10.0.1.7", 1e308, true),
        service_instance_with_weight("10.0.1.8", f64::NAN, true),
        service_instance_with_weight("10.0.1.9", -3.0, true),
        service_instance_with_weight("10.0.1.10", f64::MIN_POSITIVE, true),
    ]);
    let cache = Arc::new(TestCatalog::new());
    cache.insert("edge-weighted".to_string(), usable.to_vec());
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("edge-weighted.nacos.local."),
        RecordType::A,
    )
    .await;

    match result {
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers, weights, ..
        })) => {
            assert_eq!(answers.len(), 6);
            assert_eq!(
                weights.as_ref(),
                &[1, 2500, u32::MAX, 0, 0, 1],
                "fractional, zero-scaled, huge, NaN and negative weights follow the contract"
            );
        }
        other => panic!("expected a weighted answer, got {other}"),
    }
}

#[tokio::test]
async fn weighted_metadata_with_only_invalid_weights_answers_nodata() {
    let usable = usable_instances(&[
        service_instance_with_weight("10.0.1.8", f64::NAN, true),
        service_instance_with_weight("10.0.1.9", -3.0, true),
    ]);
    let cache = Arc::new(TestCatalog::new());
    cache.insert("zero-weighted".to_string(), usable.to_vec());
    let authority = NacosAuthority::new(cache, zones(), 6).into_authority(true);

    let result = lookup(
        authority.as_ref(),
        &qname("zero-weighted.nacos.local."),
        RecordType::A,
    )
    .await;

    assert!(matches!(
        result,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
}
