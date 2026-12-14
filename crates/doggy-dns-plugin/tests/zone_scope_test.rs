#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::zone_scope::{ZoneScopedAuthority, ZoneSet};
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;

fn name(text: &str) -> LowerName {
    LowerName::from(Name::from_ascii(text).expect("valid test name"))
}

fn zone_set(zones: &[&str]) -> ZoneSet {
    ZoneSet::new(zones.iter().map(|zone| name(zone)).collect())
}

struct BreakHandler;

#[async_trait]
impl AuthorityHandler for BreakHandler {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers: Vec::new().into(),
            additionals: Vec::new().into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

#[test]
fn an_empty_set_matches_every_name() {
    let zones = zone_set(&[]);
    assert!(zones.contains(&name("example.com.")));
    assert!(zones.contains(&name("anything.internal.")));
    assert!(zones.longest_match(&name("example.com.")).is_none());
}

#[test]
fn matching_is_a_label_suffix_not_a_string_suffix() {
    let zones = zone_set(&["example.com."]);
    assert!(zones.contains(&name("example.com.")));
    assert!(zones.contains(&name("www.example.com.")));
    assert!(!zones.contains(&name("evil-example.com.")));
    assert!(!zones.contains(&name("example.com.evil.")));
    assert!(!zones.contains(&name("example.org.")));
}

#[test]
fn the_longest_zone_wins() {
    let zones = zone_set(&["example.com.", "sub.example.com."]);
    assert_eq!(
        zones
            .longest_match(&name("host.sub.example.com."))
            .expect("matches the child")
            .to_string(),
        "sub.example.com."
    );
    assert_eq!(
        zones
            .longest_match(&name("host.example.com."))
            .expect("matches the parent")
            .to_string(),
        "example.com."
    );
}

#[test]
fn the_root_zone_matches_every_name() {
    let zones = zone_set(&["."]);
    assert!(zones.contains(&name("example.com.")));
    assert_eq!(
        zones
            .longest_match(&name("example.com."))
            .expect("root matches")
            .to_string(),
        "."
    );
}

#[test]
fn a_scoped_authority_skips_names_outside_its_zones() {
    let scoped = ZoneScopedAuthority::new(Arc::new(BreakHandler), zone_set(&["example.com."]));

    let inside = futures_lite_block_on(scoped.lookup(
        &name("www.example.com."),
        RecordType::A,
        None,
        LookupOptions::default(),
        0,
    ));
    assert!(matches!(inside, LookupControlFlow::Break(_)));
    assert!(scoped.is_authoritative_for(&name("www.example.com.")));

    let outside = futures_lite_block_on(scoped.lookup(
        &name("www.example.org."),
        RecordType::A,
        None,
        LookupOptions::default(),
        0,
    ));
    assert!(matches!(outside, LookupControlFlow::Skip));
    assert!(!scoped.is_authoritative_for(&name("www.example.org.")));
}

/// Block on one future without pulling a runtime dependency into this test.
fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(future)
}
