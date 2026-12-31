#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDecision, AclDefault};
use doggy_dns_core::security::Acl;
use std::net::IpAddr;
use std::sync::Arc;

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
fn check_refuses_denied_client() {
    let acl = Acl::new(policy(AclDefault::Deny, &["10.0.0.0/8"], &[])).expect("valid ACL");
    assert_eq!(acl.check(ip("10.1.2.3")), AclDecision::Allow);
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);
}

#[test]
fn check_drops_when_configured() {
    let mut config = policy(AclDefault::Deny, &[], &["192.0.2.0/24"]);
    config.action = AclAction::Drop;
    let acl = Acl::new(config).expect("valid ACL");
    assert_eq!(acl.check(ip("192.0.2.9")), AclDecision::Drop);
    let status = acl.status();
    assert_eq!(status.dropped, 1);
    assert_eq!(status.denied, 0, "a drop is not also a refusal");
}

#[test]
fn set_replaces_and_reset_restores() {
    let startup = policy(AclDefault::Deny, &["10.0.0.0/8"], &[]);
    let acl = Acl::new(startup.clone()).expect("valid ACL");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);

    let replacement = policy(AclDefault::Allow, &[], &[]);
    acl.set(replacement).expect("valid replacement");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Allow);
    assert_eq!(acl.status().config, policy(AclDefault::Allow, &[], &[]));

    acl.reset();
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);
    assert_eq!(acl.status().config, startup);
}

#[test]
fn counters_are_cumulative() {
    let acl = Acl::new(policy(AclDefault::Deny, &[], &[])).expect("valid ACL");
    acl.check(ip("192.0.2.1"));
    acl.check(ip("192.0.2.2"));
    let status = acl.status();
    assert_eq!(status.denied, 2);
    assert_eq!(status.dropped, 0);

    acl.reset();
    assert_eq!(acl.status().denied, 2, "reset must not clear counters");
}

#[test]
fn invalid_set_leaves_the_current_policy() {
    let acl = Acl::new(policy(AclDefault::Deny, &[], &[])).expect("valid ACL");
    let error = acl
        .set(policy(AclDefault::Deny, &["not-a-cidr"], &[]))
        .expect_err("invalid policy must fail");
    assert!(
        error.contains("acl.allow[0]: invalid address: not-a-cidr"),
        "{error}"
    );
    assert_eq!(acl.status().config, policy(AclDefault::Deny, &[], &[]));
}

#[test]
fn disabled_acl_allows_everything() {
    let mut config = policy(AclDefault::Deny, &[], &["0.0.0.0/0"]);
    config.enabled = false;
    let acl = Acl::new(config).expect("valid ACL");
    assert_eq!(acl.check(ip("203.0.113.9")), AclDecision::Allow);
    assert_eq!(acl.status().denied, 0);
}

/// `set`/`reset` are the only places the fast-path flag is armed, so an
/// `enabled = false` startup must not stay in the bypass after a runtime
/// enable: without the flag store the ACL would fail open forever, silently.
#[test]
fn set_enables_a_disabled_acl_and_reset_disables_it_again() {
    let mut startup = policy(AclDefault::Deny, &[], &[]);
    startup.enabled = false;
    let acl = Acl::new(startup).expect("valid ACL");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Allow);

    acl.set(policy(AclDefault::Deny, &[], &[]))
        .expect("valid enabled policy");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);

    acl.reset();
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Allow);
}

/// `set` and `reset` each install two words — the policy pointer and the
/// fast-path flag — and two unsynchronized writers could interleave them. The
/// dangerous order is the enabled deny table landing while the flag says
/// disabled: every client is then allowed while `status` reports deny, a silent
/// fail-open nobody would see. The writer lock makes each call one
/// policy-then-flag install, so the quiescent state must always agree.
///
/// The race only shows up when a writer is mid-install while another finishes,
/// so the whole burst runs several times. Eight threads over eight rounds is a
/// cheap smoke test, not a proof of the store ordering: the writer lock is what
/// makes the quiescent invariant hold, and this pins the common failure mode.
#[test]
fn concurrent_writers_leave_the_flag_matching_the_policy() {
    let mut startup = policy(AclDefault::Deny, &[], &[]);
    startup.enabled = false;
    let acl = Acl::new(startup).expect("valid ACL");

    let enabled_deny = policy(AclDefault::Deny, &[], &[]);
    let mut disabled_policy = policy(AclDefault::Allow, &[], &[]);
    disabled_policy.enabled = false;

    for burst in 0..8 {
        let writers: Vec<_> = (0..8)
            .map(|index| {
                let acl = Arc::clone(&acl);
                let enabled_deny = enabled_deny.clone();
                let disabled_policy = disabled_policy.clone();
                std::thread::spawn(move || {
                    for round in 0..25 {
                        let policy = if (index + round + burst) % 2 == 0 {
                            enabled_deny.clone()
                        } else {
                            disabled_policy.clone()
                        };
                        acl.set(policy).expect("both policies compile");
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("writer thread finishes");
        }

        // No writer is running any more, so the state is whatever the last
        // install left: one complete policy, and a flag that names it.
        let status = acl.status();
        let decision = acl.check(ip("192.0.2.1"));
        if status.config.enabled {
            assert_eq!(
                decision,
                AclDecision::Refuse,
                "burst {burst}: status reports an enabled deny policy, so the check must refuse"
            );
        } else {
            assert_eq!(
                decision,
                AclDecision::Allow,
                "burst {burst}: status reports a disabled policy, so the check must allow"
            );
        }
    }
}

#[test]
fn baseline_update_preserves_override_and_reset_uses_the_latest_baseline() {
    let startup = policy(AclDefault::Deny, &["10.0.0.0/8"], &[]);
    let acl = Acl::new(startup).expect("valid ACL");
    let override_policy = policy(AclDefault::Allow, &[], &[]);
    acl.set(override_policy.clone()).expect("valid override");

    let new_baseline = policy(AclDefault::Deny, &["192.0.2.0/24"], &[]);
    acl.writer()
        .replace_baseline(new_baseline.clone())
        .expect("valid baseline");
    assert_eq!(
        acl.status().config,
        override_policy,
        "an active override remains effective when the baseline changes"
    );
    assert_eq!(acl.check(ip("203.0.113.1")), AclDecision::Allow);

    acl.reset();
    assert_eq!(
        acl.status().config,
        new_baseline,
        "reset restores the latest configured baseline, not the startup one"
    );
    assert_eq!(acl.check(ip("192.0.2.5")), AclDecision::Allow);
    assert_eq!(acl.check(ip("10.0.0.1")), AclDecision::Refuse);
}
