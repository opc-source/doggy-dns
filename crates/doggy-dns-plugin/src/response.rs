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
        Ok(AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            ..
        }) => LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            overlay: true,
        })),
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
    /// Positive weighted answer: `answers[start..]` is an A/AAAA RRset whose
    /// weights are `weights`, and the handler selects one positive-weight record
    /// per response and bypasses the XDP cache. `overlay` selects the AA/RA
    /// class after a non-authoritative chain conversion.
    Weighted {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
        start: usize,
        weights: Arc<[u32]>,
        overlay: bool,
    },
    /// Keep Hickory's resolver result intact so the handler can borrow
    /// the records from both `Resolved` and `Response`.
    External(AuthLookup),
}

/// The index of the weighted record selected from `answers[start..]`, or `None`
/// when the metadata is malformed, the candidates are already a single record,
/// or every weight is zero. SQL and Nacos guarantee positive weights reach the
/// handler.
pub fn pick_weighted_index(answers_len: usize, start: usize, weights: &[u32]) -> Option<usize> {
    if start > answers_len || weights.len() != answers_len - start {
        return None;
    }
    if answers_len - start <= 1 {
        return None;
    }
    crate::weight::pick_weighted(weights).map(|offset| start + offset)
}

/// Selects the weighted record for a `Weighted` response. Malformed metadata
/// or all-zero weights fall back to the full candidate slice.
pub fn resolve_weighted(answers: &Arc<[Record]>, start: usize, weights: &[u32]) -> Arc<[Record]> {
    let Some(index) = pick_weighted_index(answers.len(), start, weights) else {
        return Arc::clone(answers);
    };
    let mut selected = Vec::with_capacity(start + 1);
    selected.extend(answers[..start].iter().cloned());
    selected.push(answers[index].clone());
    selected.into()
}

/// Whether an authority section has the referral shape: NS records and no SOA.
/// Shared by the plugin message adapter and the core response sections so the
/// two cannot drift.
pub fn authorities_form_referral<'a>(records: impl IntoIterator<Item = &'a Record>) -> bool {
    let mut ns = false;
    let mut soa = false;
    for record in records {
        match record.record_type() {
            hickory_proto::rr::RecordType::NS => ns = true,
            hickory_proto::rr::RecordType::SOA => soa = true,
            _ => {}
        }
    }
    ns && !soa
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::RData;
    use hickory_proto::rr::rdata::A;
    use std::net::Ipv4Addr;

    fn a_record(octet: u8) -> Record {
        Record::from_rdata(
            hickory_proto::rr::Name::from_ascii("www.example.com.").expect("name"),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, octet))),
        )
    }

    #[test]
    fn resolve_weighted_keeps_prefix_and_picks_one_positive_record() {
        let records: Arc<[Record]> = vec![a_record(1), a_record(2), a_record(3)].into();
        let selected = resolve_weighted(&records, 1, &[0, 7]);
        assert_eq!(selected.len(), 2, "prefix plus one selected record");
        assert_eq!(selected[0].data, records[0].data);
        assert_eq!(selected[1].data, records[2].data);
    }

    #[test]
    fn resolve_weighted_falls_back_for_malformed_or_all_zero_weights() {
        let records: Arc<[Record]> = vec![a_record(1), a_record(2)].into();
        let malformed = resolve_weighted(&records, 0, &[1]);
        assert_eq!(malformed.len(), 2);
        let zero = resolve_weighted(&records, 0, &[0, 0]);
        assert_eq!(zero.len(), 2);
    }

    #[test]
    fn enter_chain_marks_weighted_overlay_non_authoritative() {
        let answers: Arc<[Record]> = vec![a_record(1)].into();
        let flow = enter_chain(
            false,
            Ok(AuthorityResponse::Weighted {
                answers,
                additionals: [].into(),
                start: 0,
                weights: vec![1].into(),
                overlay: false,
            }),
        );
        let LookupControlFlow::Break(Ok(AuthorityResponse::Weighted { overlay, .. })) = flow else {
            panic!("weighted overlay must break the chain as Weighted");
        };
        assert!(overlay, "overlay flag set for a non-authoritative owner");
    }
}
