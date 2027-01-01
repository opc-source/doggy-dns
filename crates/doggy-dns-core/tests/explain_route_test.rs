#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, ExplainRouteDetail};
use doggy_dns_core::security::Acl;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::explain::{
    AuthorityExplain, CacheExplain, ExplainDetail, ResultExplain, SqlExplain,
};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

struct FakeSql {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AuthorityHandler for FakeSql {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        true
    }

    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Some(AuthorityExplain {
            matched_zone: Some(lower("example.com.")),
            authoritative: Some(true),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("lazy"),
                cache: Some(CacheExplain {
                    state: "hit",
                    remaining_ttl_secs: Some(25),
                }),
                soa_serial: Some(2026121801),
                result: Some(ResultExplain {
                    status: "NOERROR".into(),
                    aa: true,
                    ra: false,
                }),
            }),
            reason: None,
        })
    }
}

struct SkipAuthority;

#[async_trait]
impl AuthorityHandler for SkipAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

fn handler(plugins: Vec<(String, Arc<dyn AuthorityHandler>)>, acl: AclConfig) -> DoggyDnsHandler {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "internal".into(),
            match_clients: vec!["10.0.0.0/8".into()],
        }])
        .expect("views compile"),
    );
    let acl = Acl::new(acl).expect("acl compiles");
    DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(plugins)),
        true,
        acl,
        AnswerRotation::new(false),
    )
    .with_views(views)
}

#[tokio::test]
async fn explain_route_reports_view_acl_sql_route_and_xdp_flag() {
    let calls = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(FakeSql {
        calls: Arc::clone(&calls),
    }) as Arc<dyn AuthorityHandler>;
    let handler = handler(vec![("sql[0]".into(), authority)], AclConfig::default());
    let ip: IpAddr = "10.0.1.20".parse().expect("ip");

    let outcome = handler
        .explain_route(&lower("api.example.com."), RecordType::A, ip)
        .await;

    assert_eq!(outcome.view, "internal");
    assert_eq!(outcome.acl.decision, "allow");
    assert!(outcome.acl.action.is_none());
    assert!(outcome.xdp_enabled);
    assert!(outcome.resolution.is_none());
    assert!(outcome.reason.is_none());
    let route = outcome.route.expect("sql route");
    assert_eq!(route.plugin, "sql[0]");
    assert_eq!(route.kind, "sql");
    assert_eq!(route.matched_zone.as_deref(), Some("example.com."));
    match route.detail {
        ExplainRouteDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.cache.expect("cache").remaining_ttl_secs, Some(25));
            assert_eq!(sql.soa_serial, Some(2026121801));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainRouteDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainRouteDetail::Unsupported => panic!("expected sql detail"),
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn acl_denial_short_circuits_without_counting_or_explaining_chain() {
    let calls = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(FakeSql {
        calls: Arc::clone(&calls),
    }) as Arc<dyn AuthorityHandler>;
    let acl = AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".into()],
        deny: vec![],
        action: AclAction::Refuse,
    };
    let views = Arc::new(ViewCatalog::empty());
    let acl_runtime = Acl::new(acl).expect("acl compiles");
    let handler = DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(vec![("sql[0]".into(), authority)])),
        false,
        Arc::clone(&acl_runtime),
        AnswerRotation::new(false),
    )
    .with_views(views);
    let ip: IpAddr = "203.0.113.9".parse().expect("ip");

    let outcome = handler
        .explain_route(&lower("api.example.com."), RecordType::A, ip)
        .await;

    assert_eq!(outcome.view, "default");
    assert_eq!(outcome.acl.decision, "deny");
    assert_eq!(outcome.acl.action, Some("refuse"));
    assert!(outcome.route.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let status = acl_runtime.status();
    assert_eq!(status.denied, 0);
    assert_eq!(status.dropped, 0);
}

#[tokio::test]
async fn no_matching_entry_returns_reason() {
    let handler = handler(
        vec![("native[0]".into(), Arc::new(SkipAuthority))],
        AclConfig::default(),
    );
    let outcome = handler
        .explain_route(
            &lower("api.example.com."),
            RecordType::A,
            "10.0.1.20".parse().expect("ip"),
        )
        .await;
    assert!(outcome.route.is_none());
    assert_eq!(outcome.reason, Some("no_matching_plugin"));
}

struct NotInspectableAuthority;

#[async_trait]
impl AuthorityHandler for NotInspectableAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        false
    }

    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        Some(AuthorityExplain {
            matched_zone: Some(lower("example.com.")),
            authoritative: Some(false),
            detail: ExplainDetail::Unsupported,
            reason: None,
        })
    }
}

#[tokio::test]
async fn unsupported_detail_maps_to_plugin_not_inspectable() {
    let authority = Arc::new(NotInspectableAuthority) as Arc<dyn AuthorityHandler>;
    let handler = handler(vec![("forward[3]".into(), authority)], AclConfig::default());
    let outcome = handler
        .explain_route(
            &lower("api.example.com."),
            RecordType::A,
            "10.0.1.20".parse().expect("ip"),
        )
        .await;

    assert!(outcome.reason.is_none());
    let route = outcome.route.expect("forward route");
    assert_eq!(route.plugin, "forward[3]");
    assert_eq!(route.kind, "forward");
    assert_eq!(route.matched_zone.as_deref(), Some("example.com."));
    assert_eq!(route.authoritative, Some(false));
    assert!(matches!(route.detail, ExplainRouteDetail::Unsupported));
    assert_eq!(route.reason, Some("plugin_not_inspectable"));
}

#[tokio::test]
async fn acl_drop_short_circuits_without_counting_or_explaining_chain() {
    let calls = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(FakeSql {
        calls: Arc::clone(&calls),
    }) as Arc<dyn AuthorityHandler>;
    let acl_runtime = Acl::new(AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".into()],
        deny: vec![],
        action: AclAction::Drop,
    })
    .expect("acl compiles");
    let handler = DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(vec![("sql[0]".into(), authority)])),
        false,
        Arc::clone(&acl_runtime),
        AnswerRotation::new(false),
    )
    .with_views(Arc::new(ViewCatalog::empty()));

    let outcome = handler
        .explain_route(
            &lower("api.example.com."),
            RecordType::A,
            "203.0.113.9".parse().expect("ip"),
        )
        .await;

    assert_eq!(outcome.acl.decision, "deny");
    assert_eq!(outcome.acl.action, Some("drop"));
    assert!(outcome.route.is_none());
    assert_eq!(outcome.reason, None);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let status = acl_runtime.status();
    assert_eq!(status.denied, 0);
    assert_eq!(status.dropped, 0);
}

struct AnsweringAuthority;

#[async_trait]
impl AuthorityHandler for AnsweringAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        let record = Record::from_rdata(
            Name::from(name.clone()),
            30,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 7))),
        );
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers: vec![record].into(),
            additionals: Vec::new().into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn explain_query_resolve_bypasses_acl_and_captures_resolution() {
    let authority = Arc::new(AnsweringAuthority) as Arc<dyn AuthorityHandler>;
    let acl_runtime = Acl::new(AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec![],
        deny: vec![],
        action: AclAction::Refuse,
    })
    .expect("acl compiles");
    let handler = DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(vec![("native[0]".into(), authority)])),
        false,
        Arc::clone(&acl_runtime),
        AnswerRotation::new(false),
    )
    .with_views(Arc::new(ViewCatalog::empty()));

    let outcome = handler
        .explain_query(
            &lower("api.example.com."),
            RecordType::A,
            "10.0.1.20".parse().expect("ip"),
            true,
        )
        .await;

    assert_eq!(outcome.acl.decision, "deny");
    assert!(outcome.route.is_none());
    let resolution = outcome.resolution.expect("resolution captured");
    assert_eq!(resolution.status, "NOERROR");
    assert!(resolution.aa);
    assert!(!resolution.ra);
    assert_eq!(resolution.answered_by.as_deref(), Some("native[0]"));
    assert_eq!(resolution.answers, 1);
    assert_eq!(acl_runtime.status().denied, 0);
}
