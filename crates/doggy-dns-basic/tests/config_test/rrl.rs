use super::*;

#[test]
fn rrl_defaults_match_the_documented_policy() {
    let rrl = doggy_dns_basic::RrlConfig::default();
    assert!(!rrl.enabled, "RRL is opt-in");
    assert_eq!(rrl.positive_per_second, 5);
    assert_eq!(rrl.nodata_per_second, 5);
    assert_eq!(rrl.nxdomain_per_second, 5);
    assert_eq!(rrl.referral_per_second, 5);
    assert_eq!(rrl.errors_per_second, 5);
    assert_eq!(rrl.all_per_second, 0);
    assert_eq!(rrl.bytes_per_second, 0);
    assert_eq!(rrl.window_secs, 15);
    assert_eq!(rrl.slip, 2);
    assert_eq!(rrl.ipv4_prefix_len, 24);
    assert_eq!(rrl.ipv6_prefix_len, 56);
    assert!(!rrl.log_only);
    assert!(rrl.exempt_clients.is_empty());
    assert_eq!(rrl.max_table_size, 200_000);
}

#[test]
fn rrl_rejects_out_of_range_prefixes_and_an_empty_window() {
    for (field, config) in [
        (
            "ipv4_prefix_len",
            doggy_dns_basic::RrlConfig {
                ipv4_prefix_len: 33,
                ..Default::default()
            },
        ),
        (
            "ipv6_prefix_len",
            doggy_dns_basic::RrlConfig {
                ipv6_prefix_len: 129,
                ..Default::default()
            },
        ),
        (
            "window_secs",
            doggy_dns_basic::RrlConfig {
                window_secs: 0,
                ..Default::default()
            },
        ),
        (
            "max_table_size",
            doggy_dns_basic::RrlConfig {
                max_table_size: 0,
                ..Default::default()
            },
        ),
        (
            "max_table_size",
            doggy_dns_basic::RrlConfig {
                max_table_size: doggy_dns_basic::MAX_TABLE_SIZE + 1,
                ..Default::default()
            },
        ),
    ] {
        let error = config.compile().expect_err(field);
        assert!(error.contains(field), "{field}: {error}");
    }
}

#[test]
fn rrl_rejects_an_invalid_exempt_cidr() {
    let error = doggy_dns_basic::RrlConfig {
        exempt_clients: vec!["10.0.0.0/33".to_string()],
        ..Default::default()
    }
    .compile()
    .expect_err("a bad CIDR must fail");
    assert!(error.contains("exempt_clients"), "{error}");
    assert!(
        !error.contains("ACL"),
        "an RRL error must not speak in ACL terms: {error}"
    );
}

#[test]
fn rrl_rejects_rates_above_the_upper_bound() {
    use doggy_dns_basic::{MAX_RATE_PER_SECOND, RrlConfig};

    let at_bound = RrlConfig {
        enabled: true,
        positive_per_second: MAX_RATE_PER_SECOND,
        nodata_per_second: MAX_RATE_PER_SECOND,
        nxdomain_per_second: MAX_RATE_PER_SECOND,
        referral_per_second: MAX_RATE_PER_SECOND,
        errors_per_second: MAX_RATE_PER_SECOND,
        all_per_second: MAX_RATE_PER_SECOND,
        bytes_per_second: u32::MAX,
        ..Default::default()
    };
    at_bound
        .compile()
        .expect("the upper bound is inclusive for every category");

    assert!(toml::from_str::<RrlConfig>("bytes_per_second = 4294967296").is_err());
    let above = MAX_RATE_PER_SECOND + 1;
    for (field, config) in [
        (
            "positive_per_second",
            RrlConfig {
                positive_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "nodata_per_second",
            RrlConfig {
                nodata_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "nxdomain_per_second",
            RrlConfig {
                nxdomain_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "referral_per_second",
            RrlConfig {
                referral_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "errors_per_second",
            RrlConfig {
                errors_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "all_per_second",
            RrlConfig {
                all_per_second: above,
                ..at_bound.clone()
            },
        ),
    ] {
        let error = config.compile().expect_err(field);
        assert!(error.contains(field), "{field}: {error}");
    }
}

/// A dormant `[rrl]` table is still validated, like `[acl]`: a typo must not
/// surface only the day the operator turns the limiter on.
#[test]
fn rrl_is_validated_even_when_disabled() {
    for (field, line) in [
        ("ipv4_prefix_len", "ipv4_prefix_len = 33".to_string()),
        (
            "positive_per_second",
            format!(
                "positive_per_second = {}",
                doggy_dns_basic::MAX_RATE_PER_SECOND + 1
            ),
        ),
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[rrl]
enabled = false
{line}

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).unwrap();
        let error = validate_config(&config).expect_err("a dormant bad RRL value still fails");
        assert!(error.to_string().contains(field), "{field}: {error}");
    }
}

#[test]
fn rrl_accepts_ipv6_exemptions_and_zero_rates() {
    let config = doggy_dns_basic::RrlConfig {
        enabled: true,
        positive_per_second: 0,
        nodata_per_second: 0,
        nxdomain_per_second: 0,
        referral_per_second: 0,
        exempt_clients: vec!["2001:db8::/32".to_string()],
        ..Default::default()
    };
    config
        .compile()
        .expect("zero means unlimited; IPv6 CIDRs are valid");
}

#[test]
fn rrl_rejects_an_unknown_key() {
    let result: Result<doggy_dns_basic::RrlConfig, _> =
        toml::from_str("enabled = true\nnxdomian_per_second = 1");
    assert!(
        result.is_err(),
        "a misspelled key must not silently keep the default"
    );
}

#[test]
fn compiled_rrl_looks_up_exempt_clients_by_prefix() {
    use std::net::IpAddr;
    let compiled = doggy_dns_basic::RrlConfig {
        exempt_clients: vec!["10.0.0.0/8".to_string(), "2001:db8::/32".to_string()],
        ..Default::default()
    }
    .compile()
    .expect("policy compiles");
    let ip = |value: &str| value.parse::<IpAddr>().expect("test address");
    assert!(compiled.is_exempt(ip("10.1.2.3")));
    assert!(compiled.is_exempt(ip("::ffff:10.1.2.3")));
    assert!(compiled.is_exempt(ip("2001:db8::1")));
    assert!(!compiled.is_exempt(ip("11.0.0.1")));
    assert!(!compiled.is_exempt(ip("2001:db9::1")));
}
