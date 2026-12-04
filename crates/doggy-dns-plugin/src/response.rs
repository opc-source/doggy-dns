//! Plugin-level response model for the authority chain.
//!
//! hickory's `AuthLookup` carries only answers and additionals and has no way
//! to say "referral"; the chain needs AA/RA class and the three wire sections.

use hickory_proto::op::ResponseCode;
use hickory_proto::rr::Record;
use hickory_server::zone_handler::AuthLookup;
use std::sync::Arc;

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
        negative_ttl: u32,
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
    /// native/forward answer, kept as hickory produced it so
    /// `AuthLookup::Resolved` still borrows instead of cloning.
    External(AuthLookup),
}
