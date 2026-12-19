#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDecision, AclDefault, CompiledAcl};
use doggy_dns_core::security::{Acl, AclKernelSink};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Recording(Mutex<Vec<(bool, usize)>>);

impl AclKernelSink for Recording {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        self.0
            .lock()
            .expect("recording lock")
            .push((policy.enabled(), policy.allow().len()));
        Ok(())
    }
}

struct Failing;

impl AclKernelSink for Failing {
    fn apply(&self, _policy: &CompiledAcl) -> Result<(), String> {
        Err("map full".to_string())
    }
}

fn enabled_policy() -> AclConfig {
    AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".to_string()],
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

#[test]
fn set_and_reset_push_the_policy_to_the_sink() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    let sink = Arc::new(Recording::default());
    acl.attach_kernel(sink.clone());

    acl.set(enabled_policy()).expect("policy compiles");
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1)]
    );

    acl.reset();
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1), (false, 0)]
    );
}

#[test]
fn invalid_policy_never_reaches_the_sink() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    let sink = Arc::new(Recording::default());
    acl.attach_kernel(sink.clone());

    let mut invalid = enabled_policy();
    invalid.allow = vec!["not-a-cidr".to_string()];
    assert!(acl.set(invalid).is_err());
    assert!(sink.0.lock().expect("recording lock").is_empty());
}

#[test]
fn sink_failure_does_not_roll_back_the_userspace_policy() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    acl.attach_kernel(Arc::new(Failing));

    acl.set(enabled_policy())
        .expect("userspace policy still applies");
    assert_eq!(
        acl.check("1.2.3.4".parse().expect("addr")),
        AclDecision::Refuse
    );
}

#[test]
fn noop_set_and_reset_do_not_reach_the_sink() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    let sink = Arc::new(Recording::default());
    acl.attach_kernel(sink.clone());

    acl.reset();
    assert!(
        sink.0.lock().expect("recording lock").is_empty(),
        "reset without an override must not rebuild the kernel map"
    );

    acl.set(enabled_policy()).expect("policy compiles");
    acl.set(enabled_policy())
        .expect("identical policy compiles");
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1)],
        "an identical override must not republish"
    );

    acl.reset();
    acl.reset();
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1), (false, 0)]
    );
}
