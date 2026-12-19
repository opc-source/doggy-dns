//! Which requests the XDP cache may serve, shared by the userspace payload
//! writer and the cache-key builder.
//!
//! Only a plain request or one carrying a single clean OPT RR is admitted. A
//! clean OPT is version 0 with no options and no flags, so its echoed reply is
//! the same 11 bytes for every client; the kernel patches the requestor's
//! payload size from the live query. TSIG, extra additionals, EDNS options
//! (ECS, COOKIE, PADDING, ...), DO=1 and every non-zero EDNS version stay on
//! the userspace path: those replies are client- or version-specific, and DO=1
//! answers may carry DNSSEC records a plain upstream lookup did not fetch.

use hickory_server::net::xfer::Protocol;
use hickory_server::server::Request;

/// The additional-section shape a cacheable request has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdpCacheShape {
    /// No additional section: the cached reply carries no OPT.
    Plain,
    /// One clean OPT RR: version 0, no options, DO=0.
    Edns,
}

/// Classify a request for the XDP cache, or return `None` when its reply must
/// not be shared through a question-keyed entry.
pub fn xdp_cache_shape(request: &Request) -> Option<XdpCacheShape> {
    if request.protocol() != Protocol::Udp
        || request.signature.is_some()
        || !request.additionals.is_empty()
        || !request.answers.is_empty()
        || !request.authorities.is_empty()
    {
        return None;
    }
    let raw = request.as_slice();
    let arcount = raw
        .get(10..12)
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))?;
    let question_end = raw_question_end(raw)?;
    let Some(edns) = request.edns.as_ref() else {
        return (arcount == 0 && raw.len() == question_end).then_some(XdpCacheShape::Plain);
    };
    if arcount != 1
        || edns.version() != 0
        || edns.rcode_high() != 0
        || !edns.options().options.is_empty()
        || edns.flags().dnssec_ok
        || edns.flags().z != 0
    {
        return None;
    }
    raw_opt_is_clean(raw, question_end).then_some(XdpCacheShape::Edns)
}

/// Walk the raw question labels exactly as the kernel parser does: reject
/// compression pointers, reserved label types, labels past the 255-byte wire
/// bound, and embedded zero bytes (the kernel's zero scan stops inside a label
/// containing one and the structural check rejects the shortened name). Returns
/// the offset just past the question section.
fn raw_question_end(raw: &[u8]) -> Option<usize> {
    if raw.len() < 12 {
        return None;
    }
    let mut pos = 12usize;
    let mut name_len = 0usize;
    loop {
        if name_len >= 255 || pos >= raw.len() {
            return None;
        }
        let label_len = raw[pos] as usize;
        pos += 1;
        name_len += 1;
        if label_len == 0 {
            break;
        }
        if label_len > 63 || name_len + label_len > 255 {
            return None;
        }
        let next = pos.checked_add(label_len)?;
        if next > raw.len() || raw[pos..next].contains(&0) {
            return None;
        }
        pos = next;
        name_len += label_len;
    }
    let end = pos.checked_add(4)?;
    (end <= raw.len()).then_some(end)
}

/// The raw OPT check the kernel performs: hickory silently clears a malformed
/// options payload, so its parsed `options` list alone cannot prove the bytes
/// on the wire are the clean 11-byte OPT the kernel admits.
fn raw_opt_is_clean(raw: &[u8], opt: usize) -> bool {
    let Some(end) = opt.checked_add(11) else {
        return false;
    };
    if raw.len() != end {
        return false;
    }
    let Some(opt_bytes) = raw.get(opt..end) else {
        return false;
    };
    opt_bytes[0] == 0
        && opt_bytes[1] == 0
        && opt_bytes[2] == 41
        && opt_bytes[5..11].iter().all(|&byte| byte == 0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use doggy_dns_testutil::dns_request;
    use hickory_proto::op::{Message, MessageType, OpCode, Query};
    use hickory_proto::rr::{Name, RecordType};
    use hickory_server::net::xfer::Protocol;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    fn request_on(protocol: Protocol) -> Request {
        let mut message = Message::new(77, MessageType::Query, OpCode::Query);
        message.metadata.recursion_desired = true;
        let mut query = Query::new();
        query.set_name(Name::from_str("my-svc.example.").unwrap());
        query.set_query_type(RecordType::A);
        query.set_query_class(hickory_proto::rr::DNSClass::IN);
        message.add_query(query);
        let bytes = message.to_vec().unwrap();
        let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 12345));
        Request::from_bytes(bytes, src, protocol).unwrap()
    }

    #[test]
    fn udp_queries_are_cacheable() {
        let request = dns_request(77, "my-svc.example.", RecordType::A, None);
        assert_eq!(xdp_cache_shape(&request), Some(XdpCacheShape::Plain));
    }

    #[test]
    fn non_udp_queries_are_not_cacheable() {
        for protocol in [Protocol::Tcp, Protocol::Tls, Protocol::Https] {
            assert_eq!(
                xdp_cache_shape(&request_on(protocol)),
                None,
                "{protocol:?} must not populate the UDP XDP cache"
            );
        }
    }

    fn request_from_bytes(bytes: Vec<u8>) -> Request {
        let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 12345));
        Request::from_bytes(bytes, src, Protocol::Udp).unwrap()
    }

    #[test]
    fn trailing_bytes_after_a_plain_question_are_not_cacheable() {
        let request = dns_request(77, "my-svc.example.", RecordType::A, None);
        let mut bytes = request.as_slice().to_vec();
        bytes.extend_from_slice(b"junk");
        assert_eq!(xdp_cache_shape(&request_from_bytes(bytes)), None);
    }

    #[test]
    fn trailing_bytes_after_a_clean_opt_are_not_cacheable() {
        let mut edns = hickory_proto::op::Edns::new();
        edns.set_max_payload(1232);
        let request = dns_request(77, "my-svc.example.", RecordType::A, Some(edns));
        let mut bytes = request.as_slice().to_vec();
        bytes.push(0);
        assert_eq!(xdp_cache_shape(&request_from_bytes(bytes)), None);
    }
}
