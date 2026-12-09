//! Wire payloads the XDP cache middleware stores in the kernel map.

use super::ResponseClass;
use super::response::response_metadata;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::Record;
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::Request;
use hickory_server::zone_handler::MessageResponseBuilder;

/// Maximum DNS response size (in bytes) that can be stored in the XDP cache.
///
/// Must match `MAX_RESPONSE_SIZE` in `doggy-dns-xdp-abi`, which sizes
/// `CacheValue::resp_data`. Core does not depend on that crate outside its
/// tests — the userspace loader's `aya` dependency must stay out of a default
/// build — so `the_probe_cap_matches_the_cache_layout` is what keeps the two
/// values from drifting.
const XDP_CACHE_MAX_SIZE: usize = 512;

/// Serialize a DNS response to wire format for the XDP cache.
///
/// The caller supplies a closure that builds and emits the response into the
/// provided [`BinEncoder`]. The probe is capped at the smaller of the client's
/// advertised max size and [`XDP_CACHE_MAX_SIZE`]: an answer that would
/// overflow the cache is truncated (TC) inside the probe instead of being
/// serialized up to the client's full EDNS buffer only to be thrown away. The
/// payload is admitted only when it fits the cache and is not truncated;
/// returns `None` in all other cases (those responses fall through to
/// userspace).
pub(super) fn serialize_for_xdp(
    request: &Request,
    emit_fn: impl FnOnce(&mut BinEncoder<'_>) -> bool,
) -> Option<Vec<u8>> {
    // Entries are keyed by name/type only, while an EDNS reply carries a
    // client-specific OPT (payload size and DO). Replaying one client's entry
    // to another would add or drop OPT, so queries with any additional section
    // bypass the cache. The kernel applies the same rule from ARCOUNT.
    if carries_additionals(request) {
        return None;
    }

    let max_size = max_message_size(request.protocol(), request.edns.as_ref());

    let mut bytes = Vec::with_capacity(XDP_CACHE_MAX_SIZE);
    let mut encoder = BinEncoder::new(&mut bytes);
    encoder.set_max_size(max_size.min(XDP_CACHE_MAX_SIZE as u16));
    if !emit_fn(&mut encoder) {
        tracing::warn!(
            request_id = request.metadata.id,
            "failed to serialize response for XDP cache"
        );
        return None;
    }

    // The encoder cap above makes the size branch unreachable; it stays as the
    // guard that keeps an oversized payload out of the cache if that cap ever
    // moves. TC, not the length, is the admission gate: a rolled-back record
    // can leave bytes in the buffer while the header still says truncated.
    let skip_reason = if bytes.len() > XDP_CACHE_MAX_SIZE {
        Some("response exceeds XDP cache capacity")
    } else if bytes.get(2).is_some_and(|flags| flags & 0x02 != 0) {
        // TC bit: a partial answer must never be served from cache.
        Some("response is truncated")
    } else {
        None
    };
    if let Some(reason) = skip_reason {
        if let Ok(info) = request.request_info() {
            tracing::debug!(
                request_id = request.metadata.id,
                query = %info.query.name(),
                qtype = %info.query.query_type(),
                protocol = ?info.protocol,
                client = %info.src,
                bytes = bytes.len(),
                limit = XDP_CACHE_MAX_SIZE,
                reason,
                "skipping XDP cache"
            );
        } else {
            tracing::debug!(
                request_id = request.metadata.id,
                bytes = bytes.len(),
                limit = XDP_CACHE_MAX_SIZE,
                reason,
                "skipping XDP cache"
            );
        }
        return None;
    }

    Some(bytes)
}

/// The XDP cache payload for a negative response that carries no answer
/// records: NXDOMAIN and NODATA share this shape, and the SOA in the
/// authority section identifies the zone.
pub(super) fn xdp_error_payload(
    request: &Request,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
) -> Option<Vec<u8>> {
    serialize_for_xdp(request, |probe| {
        MessageResponseBuilder::from_message_request(request)
            .build(
                response_metadata(request, response_code, class),
                std::iter::empty::<&Record>(),
                &[],
                soa,
                &[],
            )
            .destructive_emit(probe)
            .is_ok()
    })
}

/// Whether the request carried anything in its additional section: an OPT
/// record, a TSIG signature or any other additional RR. `MessageRequest`
/// extracts OPT and TSIG into their own fields, so this covers all three.
fn carries_additionals(request: &Request) -> bool {
    request.edns.is_some() || !request.additionals.is_empty() || request.signature.is_some()
}

/// Compute the max message size for the BinEncoder, matching hickory-server's internal logic.
fn max_message_size(protocol: Protocol, edns: Option<&hickory_proto::op::Edns>) -> u16 {
    match protocol {
        Protocol::Udp => match edns {
            Some(edns) => edns.max_payload(),
            None => 512,
        },
        _ => u16::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::{ResponseClass, XDP_CACHE_MAX_SIZE, serialize_for_xdp};
    use doggy_dns_testutil::dns_request;
    use hickory_proto::op::{Edns, ResponseCode};
    use hickory_proto::rr::rdata::A;
    use hickory_proto::rr::{Name, RData, Record, RecordType};
    use hickory_server::zone_handler::MessageResponseBuilder;
    use std::net::Ipv4Addr;
    use std::str::FromStr;

    /// The probe cap is a local constant so a default build stays free of the
    /// userspace loader's `aya` dependency; this is what keeps it equal to the
    /// cache layout's own `MAX_RESPONSE_SIZE`.
    #[test]
    fn the_probe_cap_matches_the_cache_layout() {
        assert_eq!(
            super::XDP_CACHE_MAX_SIZE,
            doggy_dns_xdp_abi::MAX_RESPONSE_SIZE
        );
    }

    /// EDNS replies carry a client-specific OPT, so no request with an
    /// additional section may produce a cache payload.
    #[test]
    fn edns_queries_are_not_serialized_for_the_cache() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        assert!(serialize_for_xdp(&request, |_| true).is_none());
    }

    /// The cap is only worth anything if serialization actually stops at it:
    /// without `set_max_size` the whole 40-record answer fits the client's 512
    /// bytes, and this length check is what turns red.
    #[test]
    fn the_probe_stops_emitting_at_the_cache_cap() {
        let request = dns_request(1234, "my-svc.example.", RecordType::A, None);

        let name = Name::from_str("my-svc.example.").expect("valid name");
        let records: Vec<Record> = (0..40)
            .map(|i| Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, i)))))
            .collect();
        let metadata = super::response_metadata(
            &request,
            ResponseCode::NoError,
            ResponseClass::Authoritative,
        );

        let mut emitted_len = 0;
        let result = serialize_for_xdp(&request, |probe| {
            let builder = MessageResponseBuilder::from_message_request(&request);
            let ok = builder
                .build(metadata, records.iter(), &[], &[], &[])
                .destructive_emit(probe)
                .is_ok();
            emitted_len = probe.len();
            ok
        });

        assert!(result.is_none(), "a truncated probe must not be admitted");
        assert!(
            emitted_len <= XDP_CACHE_MAX_SIZE,
            "probe emitted {emitted_len} bytes past the {XDP_CACHE_MAX_SIZE}-byte cap"
        );
    }
}
