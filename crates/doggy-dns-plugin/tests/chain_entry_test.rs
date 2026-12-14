#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use doggy_dns_testutil::test_soa;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::Record;
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupError};
use std::sync::Arc;

fn empty() -> Arc<[Record]> {
    Arc::from(Vec::new())
}

fn answer() -> AuthorityResponse {
    AuthorityResponse::Answer {
        answers: empty(),
        additionals: empty(),
    }
}

fn negative() -> AuthorityResponse {
    AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(test_soa("example.com.", 60)),
        negative_ttl: 60,
    }
}

fn referral() -> AuthorityResponse {
    AuthorityResponse::Referral {
        authorities: empty(),
        additionals: empty(),
    }
}

fn overlay() -> AuthorityResponse {
    AuthorityResponse::Overlay {
        answers: empty(),
        additionals: empty(),
    }
}

fn external() -> AuthorityResponse {
    AuthorityResponse::External(AuthLookup::Empty)
}

/// An owner owns its names: every answer class and every error is final.
#[test]
fn an_owner_breaks_on_every_outcome() {
    for response in [answer(), negative(), referral(), overlay(), external()] {
        assert!(
            matches!(
                enter_chain(true, Ok(response)),
                LookupControlFlow::Break(Ok(_))
            ),
            "an owner must break on every answer class"
        );
    }
    let error = LookupError::ResponseCode(ResponseCode::ServFail);
    assert!(matches!(
        enter_chain(true, Err(error)),
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

/// An overlay is not the owner: its positive answer wins as `AA=0`/`RA=1`, a
/// referral still breaks, and its negatives reach a later plugin. A failure is
/// provisional so a resolver after it can answer.
#[test]
fn an_overlay_hands_negatives_and_failures_on() {
    assert!(matches!(
        enter_chain(false, Ok(answer())),
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(matches!(
        enter_chain(false, Ok(referral())),
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert!(matches!(
        enter_chain(false, Ok(overlay())),
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(
        matches!(enter_chain(false, Ok(negative())), LookupControlFlow::Skip),
        "an overlay's negative falls through the chain"
    );
    assert!(
        matches!(enter_chain(false, Ok(external())), LookupControlFlow::Skip),
        "an external answer is not the overlay's to break on"
    );
    assert!(matches!(
        enter_chain(
            false,
            Err(LookupError::ResponseCode(ResponseCode::ServFail))
        ),
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}
