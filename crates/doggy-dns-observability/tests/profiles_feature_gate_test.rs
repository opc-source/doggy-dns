#![cfg(not(feature = "profiles"))]
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::ObservabilityConfig;
use doggy_dns_observability::Observability;

mod common;

#[test]
fn profiles_enabled_requires_the_profiles_feature() {
    let mut config = ObservabilityConfig {
        enabled: true,
        endpoint: "http://127.0.0.1:4318".to_string(),
        ..ObservabilityConfig::default()
    };
    config.profiles.enabled = true;

    let error = Observability::init(&common::full_config(config))
        .err()
        .expect("profiles must require the cargo feature");

    assert!(
        format!("{error:#}").contains("`profiles` cargo feature"),
        "unexpected error: {error:#}"
    );
}
