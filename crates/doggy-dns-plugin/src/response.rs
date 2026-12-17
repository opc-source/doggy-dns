//! Plugin-level response model for the authority chain.
//!
//! hickory's `AuthLookup` carries only answers and additionals and has no way
//! to say "referral"; the chain needs AA/RA class and the three wire sections.

use hickory_proto::op::ResponseCode;
use hickory_proto::rr::Record;
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupError};
use std::sync::Arc;

/// How one zone's outcome enters the authority chain, from that zone's mode.
///
/// An owner owns its names: an answer or an error is final. An overlay is not
/// the zone owner: a positive becomes [`AuthorityResponse::Overlay`] (an
/// already-classed `Overlay` is a positive and still breaks), a referral still
/// breaks, while a negative is left to a later plugin and a failure stays
/// provisional, so a resolver after it may answer. `External` is never the
/// overlay's to break on, either; both registry and SQL sources emit their own
/// classes.
pub fn enter_chain(
    authoritative: bool,
    outcome: Result<AuthorityResponse, LookupError>,
) -> LookupControlFlow<AuthorityResponse, LookupError> {
    match outcome {
        Ok(response) if authoritative => LookupControlFlow::Break(Ok(response)),
        Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        }) => LookupControlFlow::Break(Ok(AuthorityResponse::Overlay {
            answers,
            additionals,
        })),
        Ok(response @ (AuthorityResponse::Referral { .. } | AuthorityResponse::Overlay { .. })) => {
            LookupControlFlow::Break(Ok(response))
        }
        Ok(_) => LookupControlFlow::Skip,
        Err(error) if authoritative => LookupControlFlow::Break(Err(error)),
        Err(error) => LookupControlFlow::Continue(Err(error)),
    }
}

/// One authority's result for a query.
#[derive(Debug)]
pub enum AuthorityResponse {
    /// Authoritative positive answer (AA=1, RA=0).
    Answer {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    /// Authoritative NXDOMAIN or NODATA (AA=1, RA=0); the SOA is part of the
    /// result so the response cannot be assembled from a newer zone serial.
    Negative {
        response_code: ResponseCode,
        soa: Arc<Record>,
    },
    /// A negative target reached through a CNAME chain.
    ChainedNegative {
        response_code: ResponseCode,
        answers: Arc<[Record]>,
        soa: Arc<Record>,
    },
    /// Delegation referral (AA=0, RA=0).
    Referral {
        authorities: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    /// Overlay positive answer (AA=0, RA=1): a non-authoritative zone owner
    /// that answers names it knows and leaves the rest to a later resolver.
    /// Only an overlay's positive answer reaches this variant; referrals stay
    /// `Referral`, and an overlay's negatives fall through the chain instead.
    Overlay {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    /// Keep Hickory's resolver result intact so the handler can borrow
    /// the records from both `Resolved` and `Response`.
    External(AuthLookup),
}
