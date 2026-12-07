#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::RequestOutcome;

#[test]
fn default_outcome_has_no_response_bytes() {
    let outcome = RequestOutcome::success("test".into(), 1, None, None);
    assert!(outcome.response_bytes.is_none());
    assert!(outcome.min_answer_ttl.is_none());
    assert!(!outcome.negative);
}

#[test]
fn outcome_carries_response_bytes() {
    let bytes = vec![0u8; 64];
    let outcome = RequestOutcome::success("forward".into(), 2, Some(bytes.clone()), Some(300));
    assert_eq!(outcome.response_bytes.as_deref(), Some(bytes.as_slice()));
    assert_eq!(outcome.min_answer_ttl, Some(300));
    assert!(!outcome.negative);
}
