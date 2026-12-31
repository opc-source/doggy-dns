#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::RequestOutcome;
use hickory_proto::op::ResponseCode;

#[test]
fn default_outcome_has_no_response_bytes() {
    let outcome = RequestOutcome::success(None, 1, None, None);
    assert!(outcome.response_bytes.is_none());
    assert!(outcome.min_answer_ttl.is_none());
    assert!(!outcome.negative);
}

#[test]
fn outcome_carries_response_bytes() {
    let bytes = vec![0u8; 64];
    let outcome =
        RequestOutcome::success(Some("forward".into()), 2, Some(bytes.clone()), Some(300));
    assert_eq!(outcome.response_bytes.as_deref(), Some(bytes.as_slice()));
    assert_eq!(outcome.min_answer_ttl, Some(300));
    assert!(!outcome.negative);
}

#[test]
fn outcome_keeps_an_absent_authority_absent() {
    let outcome = RequestOutcome::authority_error(ResponseCode::ServFail, None);
    assert!(outcome.authority.is_none());
    assert_eq!(outcome.response_code, ResponseCode::ServFail);

    let success = RequestOutcome::success(None, 1, None, None);
    assert!(success.authority.is_none());
}

#[test]
fn recorded_xdp_admission_is_not_reclassified() {
    use doggy_dns_plugin::{XdpAdmission, XdpCacheAdmission, XdpCacheShape};

    let admission = XdpCacheAdmission {
        shape: XdpCacheShape::Plain,
        name_hash: 7,
        question_len: 11,
        qtype: 1,
        qclass: 1,
    };
    let mut outcome = RequestOutcome::success(Some("test".into()), 1, None, None);

    outcome.xdp_admission = Some(XdpAdmission::Admitted(admission));
    assert_eq!(
        outcome.resolve_xdp_admission(|| panic!("admitted request must not be reclassified")),
        Some(admission)
    );

    outcome.xdp_admission = Some(XdpAdmission::Rejected);
    assert_eq!(
        outcome.resolve_xdp_admission(|| panic!("rejected request must not be reclassified")),
        None
    );

    outcome.xdp_admission = None;
    assert_eq!(
        outcome.resolve_xdp_admission(|| Some(admission)),
        Some(admission)
    );
}

#[test]
fn retire_admission_reclassifies_a_rejected_request_only() {
    use doggy_dns_plugin::{XdpAdmission, XdpCacheAdmission, XdpCacheShape};

    let admission = XdpCacheAdmission {
        shape: XdpCacheShape::Plain,
        name_hash: 7,
        question_len: 11,
        qtype: 1,
        qclass: 1,
    };
    let mut outcome = RequestOutcome::success(Some("test".into()), 1, None, None);

    outcome.xdp_admission = Some(XdpAdmission::Admitted(admission));
    assert_eq!(
        outcome.resolve_retire_admission(|| panic!("admitted request must not be reclassified")),
        Some(admission)
    );

    outcome.xdp_admission = Some(XdpAdmission::Rejected);
    assert_eq!(
        outcome.resolve_retire_admission(|| Some(admission)),
        Some(admission),
        "a rejected payload-less request falls back to classifier for the retire key"
    );
    assert_eq!(
        outcome.resolve_retire_admission(|| None),
        None,
        "an unclassifiable request must not retire an entry"
    );

    outcome.xdp_admission = None;
    assert_eq!(
        outcome.resolve_retire_admission(|| Some(admission)),
        Some(admission)
    );
}
