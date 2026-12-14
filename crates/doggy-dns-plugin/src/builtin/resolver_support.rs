//! Response handling shared by the resolver-backed authorities (`native`,
//! `forward`, `recursive`): classifying a lookup failure, clamping a carried
//! negative SOA, and deciding whether a failure is final or provisional.

use hickory_proto::op::ResponseCode;
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupError};
use std::time::Duration;

/// Clamp the emitted SOA's TTL and RDATA MINIMUM to `max_ttl`, so a client
/// reading either field gets our ceiling, not the upstream zone's. A shorter
/// upstream TTL is kept: `max_ttl` is a cap, not the value to emit.
pub(crate) fn clamp_negative_soa(no_records: &mut NoRecords, max_ttl: Duration) {
    let cap = max_ttl.as_secs().min(u64::from(u32::MAX)) as u32;
    let ttl = no_records
        .negative_ttl
        .or_else(|| no_records.soa.as_ref().map(|soa| soa.ttl))
        .unwrap_or(cap)
        .min(cap);
    if let Some(soa) = no_records.soa.as_mut() {
        soa.ttl = ttl;
        soa.data.minimum = soa.data.minimum.min(ttl);
    }
    no_records.negative_ttl = Some(ttl);
}

/// Map a resolver failure to the DNS result it represents.
pub(crate) fn classify_error(error: &NetError) -> (ResponseCode, LookupError) {
    if error.is_nx_domain() {
        return (
            ResponseCode::NXDomain,
            LookupError::ResponseCode(ResponseCode::NXDomain),
        );
    }
    if error.is_no_records_found() {
        return (ResponseCode::NoError, LookupError::NameExists);
    }

    let code = match error {
        NetError::Dns(DnsError::ResponseCode(code)) => *code,
        _ => ResponseCode::ServFail,
    };
    (code, LookupError::ResponseCode(code))
}

/// `classify_error`'s lookup error, except that an SOA-bearing
/// `NoRecordsFound` carries its SOA clamped to `max_ttl`.
pub(crate) fn carry_negative_soa(
    error: NetError,
    lookup_error: LookupError,
    max_ttl: Duration,
) -> LookupError {
    match error {
        NetError::Dns(DnsError::NoRecordsFound(mut no_records)) if no_records.soa.is_some() => {
            clamp_negative_soa(&mut no_records, max_ttl);
            LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records)))
        }
        _ => lookup_error,
    }
}

/// The `(response code, lookup error)` for a negative carried as `NoRecords`.
#[cfg(feature = "recursor")]
pub(crate) fn no_records_error(no_records: NoRecords) -> (ResponseCode, LookupError) {
    (
        no_records.response_code,
        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))),
    )
}

/// Whether `code` is a negative verdict rather than a failure to answer.
pub(crate) fn is_negative(code: ResponseCode) -> bool {
    matches!(code, ResponseCode::NoError | ResponseCode::NXDomain)
}

/// A SERVFAIL is a failed backend, not a verdict: leave it provisional so a
/// later authority can still answer. Every other code is final.
pub(crate) fn resolver_flow(
    code: ResponseCode,
    error: LookupError,
) -> LookupControlFlow<AuthLookup> {
    if code == ResponseCode::ServFail {
        LookupControlFlow::Continue(Err(error))
    } else {
        LookupControlFlow::Break(Err(error))
    }
}
