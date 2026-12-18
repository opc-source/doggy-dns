#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::zone_scope::{ZoneScopedAuthority, ZoneSet};
use doggy_dns_testutil::MockZoneHandler;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions, ZoneType};
use std::str::FromStr;
use std::sync::Arc;

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

struct Fixed(Option<AuthorityExplain>);

#[async_trait]
impl AuthorityHandler for Fixed {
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
        self.0.clone()
    }
}

#[tokio::test]
async fn zone_authority_reports_configured_resolver_mode() {
    let mock = || {
        MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
            LookupControlFlow::Skip
        })
    };
    let authoritative = ZoneAuthority::external(Arc::new(mock()));
    let explain = authoritative
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("resolver claims every name");
    assert_eq!(explain.authoritative, Some(true));

    let overlay_like = ZoneAuthority::external_with_authoritative(Arc::new(mock()), false);
    let explain = overlay_like
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("resolver claims every name");
    assert_eq!(explain.authoritative, Some(false));
}

#[tokio::test]
async fn chain_returns_first_matching_explain() {
    let first = Arc::new(Fixed(None)) as Arc<dyn AuthorityHandler>;
    let matched = AuthorityExplain {
        matched_zone: Some(lower("example.com.")),
        authoritative: Some(true),
        detail: ExplainDetail::Unsupported,
        reason: Some("plugin_not_inspectable"),
    };
    let second = Arc::new(Fixed(Some(matched.clone()))) as Arc<dyn AuthorityHandler>;
    let chain = AuthorityChain::new(vec![
        ("first[0]".into(), first),
        ("second[1]".into(), second),
    ]);

    let (label, explain) = chain
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("second entry explains");

    assert_eq!(&*label, "second[1]");
    assert_eq!(explain, matched);
}

#[tokio::test]
async fn zone_scope_filters_and_fills_matched_zone() {
    let inner = Arc::new(Fixed(Some(AuthorityExplain {
        matched_zone: None,
        authoritative: Some(true),
        detail: ExplainDetail::Unsupported,
        reason: Some("plugin_not_inspectable"),
    }))) as Arc<dyn AuthorityHandler>;
    let scoped = ZoneScopedAuthority::new(
        inner,
        ZoneSet::new(vec![lower("example.com."), lower("sub.example.com.")]),
    );

    assert!(
        scoped
            .explain(&lower("other.test."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );
    let explain = scoped
        .explain(
            &lower("www.sub.example.com."),
            RecordType::A,
            DEFAULT_VIEW_ID,
        )
        .await
        .expect("matched by scope");
    assert_eq!(explain.matched_zone, Some(lower("sub.example.com.")));
}
