#![cfg(feature = "nacos")]
#![allow(clippy::disallowed_methods)]

use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::test_support::TestCatalog;
use doggy_dns_nacos::watcher::CachedInstance;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::zone_handler::LookupControlFlow;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

fn setup_nacos_cache() -> Arc<TestCatalog> {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "web-app".to_string(),
        vec![CachedInstance {
            ip: "10.0.0.1".parse().unwrap(),
            weight: 1000,
            weighted: false,
        }],
    );
    cache
}

/// The forward plugin behind the external adapter, the shape the runtime
/// wires, pointed at a loopback mock upstream so the suite stays hermetic.
async fn forward_authority() -> Arc<dyn AuthorityHandler> {
    let upstream = doggy_dns_testutil::spawn_mock_upstream().await;
    let forward = Arc::new(
        ForwardAuthority::forward_new(
            vec![upstream],
            256,
            Duration::from_secs(30),
            Duration::from_secs(600),
        )
        .await
        .unwrap(),
    );
    Arc::new(ZoneAuthority::external(forward))
}

fn nacos_zone() -> Vec<LowerName> {
    vec![LowerName::from(
        Name::from_str("nacos.local.").expect("zone name"),
    )]
}

#[tokio::test]
async fn chain_nacos_hit() {
    let cache = setup_nacos_cache();
    let nacos = NacosAuthority::new(cache, nacos_zone(), 6);

    let chain = AuthorityChain::new(vec![
        ("nacos".to_string(), nacos.into_authority(true)),
        ("forward".to_string(), forward_authority().await),
    ]);

    let name = LowerName::from(Name::from_str("web-app.nacos.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    assert!(matches!(result.outcome, LookupControlFlow::Break(Ok(_))));
    assert_eq!(result.handler_name.as_deref(), Some("nacos"));
}

#[tokio::test]
async fn chain_outside_nacos_zone_falls_to_forward() {
    let cache = Arc::new(TestCatalog::new()); // empty cache
    let nacos = NacosAuthority::new(cache, nacos_zone(), 6);

    let chain = AuthorityChain::new(vec![
        ("nacos".to_string(), nacos.into_authority(true)),
        ("forward".to_string(), forward_authority().await),
    ]);

    let name = LowerName::from(Name::from_str("www.google.com.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    let LookupControlFlow::Break(Ok(AuthorityResponse::External(lookup))) = result.outcome else {
        panic!("expected an external forward lookup");
    };
    assert!(
        lookup.iter().any(|record| matches!(
            &record.data,
            hickory_proto::rr::RData::A(address)
                if address.0 == std::net::Ipv4Addr::new(192, 0, 2, 1)
        )),
        "mock upstream answer must be returned"
    );
    assert_eq!(result.handler_name.as_deref(), Some("forward"));
}

#[tokio::test]
async fn chain_unknown_service_in_nacos_zone_does_not_fall_to_forward() {
    let cache = Arc::new(TestCatalog::new()); // empty cache
    let nacos = NacosAuthority::new(cache, nacos_zone(), 6);

    let chain = AuthorityChain::new(vec![
        ("nacos".to_string(), nacos.into_authority(true)),
        ("forward".to_string(), forward_authority().await),
    ]);

    let name = LowerName::from(Name::from_str("missing.nacos.local.").unwrap());
    let result = chain
        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
        .await;

    // The adapter answers the authoritative NXDOMAIN itself, so the forward
    // handler behind it never runs.
    assert!(matches!(
        result.outcome,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert_eq!(result.handler_name.as_deref(), Some("nacos"));
}
