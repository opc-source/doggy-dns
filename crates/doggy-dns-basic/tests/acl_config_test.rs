#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::validate_config;
use doggy_dns_basic::{AclAction, AclDecision, AclDefault, DoggyDnsConfig};

const SERVER: &str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

#[test]
fn missing_acl_table_defaults_to_disabled() {
    let config: DoggyDnsConfig = toml::from_str(SERVER).expect("parse config");
    assert!(!config.acl.enabled);
    assert_eq!(config.acl.default, AclDefault::Deny);
    assert_eq!(config.acl.action, AclAction::Refuse);
    validate_config(&config).expect("default ACL validates");
}

#[test]
fn acl_table_parses_and_validates() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
default = "deny"
allow = ["10.0.0.0/8", "2001:db8::/32"]
deny = ["10.9.0.0/16"]
action = "drop"
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    assert!(config.acl.enabled);
    assert_eq!(config.acl.default, AclDefault::Deny);
    assert_eq!(config.acl.action, AclAction::Drop);
    assert_eq!(config.acl.allow.len(), 2);
    validate_config(&config).expect("valid ACL");
}

#[test]
fn partial_acl_table_keeps_documented_defaults() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    assert!(config.acl.enabled);
    assert_eq!(config.acl.default, AclDefault::Deny);
    assert_eq!(config.acl.action, AclAction::Refuse);
    assert!(config.acl.allow.is_empty());
    assert!(config.acl.deny.is_empty());
    validate_config(&config).expect("partial ACL validates");
}

#[test]
fn invalid_cidr_fails_validation() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
allow = ["not-a-cidr"]
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    let error = validate_config(&config).expect_err("invalid CIDR must fail");
    assert!(
        error
            .to_string()
            .contains("acl.allow[0]: invalid address: not-a-cidr"),
        "{error}"
    );
}

/// A dormant `[acl]` table is still validated, like `[rrl]`: a bad CIDR must
/// not wait for the day the policy is switched on to fail.
#[test]
fn invalid_cidr_fails_validation_even_when_disabled() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = false
allow = ["not-a-cidr"]
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    let error = validate_config(&config).expect_err("a dormant bad CIDR still fails");
    assert!(
        error
            .to_string()
            .contains("acl.allow[0]: invalid address: not-a-cidr"),
        "{error}"
    );
}

/// A misspelled key must be a parse error: silently ignoring `denny` would
/// apply a weaker policy than the operator wrote.
#[test]
fn unknown_acl_key_is_rejected() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
denny = ["0.0.0.0/0"]
"#
    );
    let error = toml::from_str::<DoggyDnsConfig>(&raw).expect_err("unknown ACL key must fail");
    assert!(
        error.to_string().contains("denny"),
        "the error must name the unknown key: {error}"
    );
}

/// `default = "allow"` is not the built-in fallback, so this parse is the only
/// thing that pins it: an inverted mapping would still satisfy every
/// `default = "deny"` case.
#[test]
fn acl_table_parses_allow_default() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
default = "allow"
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    assert_eq!(config.acl.default, AclDefault::Allow);
    validate_config(&config).expect("allow default validates");
    let compiled = config.acl.compile().expect("allow default compiles");
    assert!(matches!(
        compiled.decide("203.0.113.9".parse().expect("valid ip")),
        AclDecision::Allow
    ));
}

#[test]
fn xdp_and_acl_are_not_mutually_exclusive() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
allow = ["127.0.0.0/8"]
[xdp]
enabled = true
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    validate_config(&config).expect("XDP + ACL must be accepted");
}
