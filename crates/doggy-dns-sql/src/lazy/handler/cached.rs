//! Cache form and failure backoff for a lazy response.

use super::super::cache::{CacheKey, CachedValue, Slot, min_ttl};
use super::Route;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType};
use std::sync::Arc;
use std::time::Duration;

/// The cache key, value and TTL for a response. `External` is never cached,
/// and neither is `Overlay`: the source only ever produces `Answer` or
/// `Weighted`, so an overlay is finalized by `enter_chain` on lookup after the
/// response was stored, if at all.
pub(super) fn cached_form(
    name: &LowerName,
    record_type: RecordType,
    route: Route,
    response: &AuthorityResponse,
) -> Option<(CacheKey, CachedValue, Option<u32>)> {
    match response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::Positive {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::Negative { response_code, soa } => {
            let key = if *response_code == ResponseCode::NXDomain {
                route.key(name, Slot::NxDomain)
            } else {
                route.key(name, Slot::Typed(record_type))
            };
            Some((
                key,
                CachedValue::Negative {
                    response_code: *response_code,
                    soa: Arc::clone(soa),
                },
                Some(soa.ttl),
            ))
        }
        AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            soa,
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::ChainedNegative {
                response_code: *response_code,
                answers: Arc::clone(answers),
                soa: Arc::clone(soa),
            },
            Some(min_ttl(answers).unwrap_or(soa.ttl).min(soa.ttl)),
        )),
        AuthorityResponse::Referral {
            authorities,
            additionals,
        } => Some((
            // The route determines which questions may share this result.
            // A newly discovered delegation must replace the queried name's
            // old answer before metadata starts routing by the cut.
            route.question(name, record_type),
            CachedValue::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            },
            min_ttl(authorities)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            ..
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::Weighted {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
                start: *start,
                weights: Arc::clone(weights),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::External(_) => None,
        AuthorityResponse::Overlay { .. } => None,
    }
}

/// Exponential backoff after `failures` consecutive refresh failures: 1s, 2s,
/// 4s, 8s, 16s, then 30s.
pub(super) fn backoff(failures: u8) -> Duration {
    let exponent = failures.saturating_sub(1).min(5);
    Duration::from_secs((1u64 << exponent).min(30))
}
