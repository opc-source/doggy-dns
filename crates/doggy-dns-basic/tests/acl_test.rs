#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDecision, AclDefault, Cidr};
use std::net::IpAddr;

fn ip(value: &str) -> IpAddr {
    value.parse().expect("valid test IP")
}

fn policy(default: AclDefault, allow: &[&str], deny: &[&str]) -> AclConfig {
    AclConfig {
        enabled: true,
        default,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: deny.iter().map(|s| s.to_string()).collect(),
        action: AclAction::Refuse,
    }
}

#[test]
fn defaults_are_disabled_and_deny() {
    let config = AclConfig::default();
    assert!(!config.enabled);
    assert_eq!(config.default, AclDefault::Deny);
    assert!(config.allow.is_empty());
    assert!(config.deny.is_empty());
    assert_eq!(config.action, AclAction::Refuse);
}

#[test]
fn cidr_accepts_v4_v6_and_bare_addresses() {
    let v4 = Cidr::parse("10.0.0.0/8").expect("valid v4 CIDR");
    assert!(v4.contains(ip("10.1.2.3")));
    assert!(!v4.contains(ip("11.1.2.3")));

    let v6 = Cidr::parse("2001:db8::/32").expect("valid v6 CIDR");
    assert!(v6.contains(ip("2001:db8::1")));
    assert!(!v6.contains(ip("2001:db9::1")));

    let bare = Cidr::parse("192.0.2.7").expect("bare IP is a host prefix");
    assert!(bare.contains(ip("192.0.2.7")));
    assert!(!bare.contains(ip("192.0.2.8")));
}

#[test]
fn deny_wins_then_allow_then_default() {
    let compiled = policy(AclDefault::Deny, &["10.0.0.0/8"], &["10.1.0.0/16"])
        .compile()
        .expect("valid policy");

    assert_eq!(compiled.decide(ip("10.1.2.3")), AclDecision::Refuse);
    assert_eq!(compiled.decide(ip("10.2.3.4")), AclDecision::Allow);
    assert_eq!(compiled.decide(ip("192.0.2.1")), AclDecision::Refuse);

    let default_allow = policy(AclDefault::Allow, &[], &[])
        .compile()
        .expect("valid policy");
    assert_eq!(default_allow.decide(ip("192.0.2.1")), AclDecision::Allow);
}

#[test]
fn drop_action_selects_drop() {
    let mut config = policy(AclDefault::Deny, &[], &["192.0.2.0/24"]);
    config.action = AclAction::Drop;
    let compiled = config.compile().expect("valid policy");
    assert_eq!(compiled.decide(ip("192.0.2.9")), AclDecision::Drop);
}

#[test]
fn ipv4_mapped_v6_matches_v4_rules() {
    let compiled = policy(AclDefault::Deny, &["10.0.0.0/8"], &[])
        .compile()
        .expect("valid policy");
    assert_eq!(compiled.decide(ip("::ffff:10.1.2.3")), AclDecision::Allow);
}

/// Families never mix: an IPv4 rule is not a shorthand for "the IPv6 client
/// that tunnels to it", and an IPv6 rule does not cover an IPv4 source.
#[test]
fn native_v6_source_does_not_match_a_v4_rule() {
    let v4_rule = policy(AclDefault::Deny, &["10.0.0.0/8"], &[])
        .compile()
        .expect("valid policy");
    assert_eq!(v4_rule.decide(ip("2001:db8::1")), AclDecision::Refuse);
    assert_eq!(v4_rule.decide(ip("::ffff:10.1.2.3")), AclDecision::Allow);

    let v6_rule = policy(AclDefault::Deny, &["2001:db8::/32"], &[])
        .compile()
        .expect("valid policy");
    assert_eq!(v6_rule.decide(ip("2001:db8::1")), AclDecision::Allow);
    assert_eq!(v6_rule.decide(ip("10.1.2.3")), AclDecision::Refuse);
}

#[test]
fn disabled_policy_allows_everything() {
    let mut config = policy(AclDefault::Deny, &[], &["0.0.0.0/0"]);
    config.enabled = false;
    let compiled = config.compile().expect("valid policy");
    assert_eq!(compiled.decide(ip("203.0.113.9")), AclDecision::Allow);
}

#[test]
fn zero_prefix_matches_every_address_in_its_family() {
    // `/0` is the only prefix the shift-based mask has to special-case, so both
    // families are pinned here: `default = allow` proves the match, not the
    // fallback, produced the refusal.
    let compiled = policy(AclDefault::Allow, &[], &["0.0.0.0/0", "::/0"])
        .compile()
        .expect("valid policy");
    assert_eq!(compiled.decide(ip("198.51.100.7")), AclDecision::Refuse);
    assert_eq!(compiled.decide(ip("2001:db8::1")), AclDecision::Refuse);
}

#[test]
fn invalid_cidr_is_rejected() {
    let config = policy(AclDefault::Deny, &["not-an-address"], &[]);
    assert!(config.compile().is_err());

    let config = policy(AclDefault::Deny, &["10.0.0.1/33"], &[]);
    assert!(config.compile().is_err());
}

/// An IPv4-mapped block can never match: query sources are normalized to IPv4,
/// which an IPv6 block does not cover. Accepting one would install a rule that
/// silently matches nothing — a deny list that fails open — so it is rejected
/// with an error naming the plain IPv4 form to write instead.
#[test]
fn ipv4_mapped_cidr_literal_is_rejected() {
    for literal in [
        "::ffff:10.0.0.0/104",
        "::ffff:192.0.2.7/120",
        "::ffff:10.1.2.3",
    ] {
        let error = Cidr::parse(literal).expect_err("an IPv4-mapped block must not parse");
        assert!(
            error.contains("IPv4-mapped") && error.contains("plain IPv4"),
            "the error must explain the rejection for `{literal}`: {error}"
        );
    }

    let config = policy(AclDefault::Deny, &[], &["::ffff:10.0.0.0/104"]);
    assert!(
        config.compile().is_err(),
        "the policy must fail to compile rather than drop the rule"
    );

    // Native IPv6 and plain IPv4 blocks still parse, and a mapped *source* is
    // still matched as its IPv4 address.
    Cidr::parse("2001:db8::/32").expect("native v6 block still parses");
    Cidr::parse("10.0.0.0/8").expect("plain v4 block still parses");
}

#[test]
fn compiled_policy_exposes_its_rules_for_kernel_sync() {
    let config = AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".to_string(), "2001:db8::/32".to_string()],
        deny: vec!["10.1.0.0/16".to_string()],
        action: AclAction::Drop,
    };
    let compiled = config.compile().expect("policy compiles");

    assert!(compiled.enabled());
    assert_eq!(compiled.default(), AclDefault::Deny);
    assert_eq!(compiled.action(), AclAction::Drop);
    assert_eq!(compiled.allow().len(), 2);
    assert_eq!(
        compiled.allow()[0].network(),
        "10.0.0.0".parse::<IpAddr>().expect("v4")
    );
    assert_eq!(compiled.allow()[0].prefix(), 8);
    assert_eq!(
        compiled.allow()[1].network(),
        "2001:db8::".parse::<IpAddr>().expect("v6")
    );
    assert_eq!(compiled.allow()[1].prefix(), 32);
    assert_eq!(compiled.deny().len(), 1);
    assert_eq!(compiled.deny()[0].prefix(), 16);
}
