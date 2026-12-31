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

use doggy_dns_xdp_abi::CACHE_SHAPE_EDNS;
pub use doggy_dns_xdp_abi::MAX_RESPONSE_SIZE;
use doggy_dns_xdp_abi::admission::classify;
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

/// The cache-key fields classified once from a cacheable request.
///
/// Carrying the ABI's admission model output lets the handler prepare the
/// reply and the cache middleware build the kernel key without hashing the
/// raw wire a second time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XdpCacheAdmission {
    pub shape: XdpCacheShape,
    pub name_hash: u64,
    pub question_len: u32,
    pub qtype: u16,
    pub qclass: u16,
}

/// The handler's recorded XDP cache-admission decision for one request.
///
/// `None` on [`RequestOutcome`](crate::RequestOutcome) means the handler did
/// not classify the request; `Rejected` records that it did and refused, so
/// the cache middleware reuses it instead of walking and hashing the wire
/// again (a payload-less rejected response may still be reclassified to retire
/// a stale entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdpAdmission {
    Admitted(XdpCacheAdmission),
    Rejected,
}

impl XdpAdmission {
    /// The admitted key fields, or `None` when the request was rejected.
    pub fn admitted(self) -> Option<XdpCacheAdmission> {
        match self {
            Self::Admitted(admission) => Some(admission),
            Self::Rejected => None,
        }
    }
}

/// Classify a request for the XDP cache, or return `None` when its reply must
/// not be shared through a question-keyed entry. The wire checks are the ABI's
/// kernel admission model, so userspace and eBPF never drift.
pub fn xdp_cache_admission(request: &Request) -> Option<XdpCacheAdmission> {
    if request.protocol() != Protocol::Udp {
        return None;
    }
    let admission = classify(request.as_slice())?;
    let shape = if admission.shape == CACHE_SHAPE_EDNS {
        XdpCacheShape::Edns
    } else {
        XdpCacheShape::Plain
    };
    Some(XdpCacheAdmission {
        shape,
        name_hash: admission.name_hash,
        question_len: u32::try_from(admission.question_len).ok()?,
        qtype: admission.qtype,
        qclass: admission.qclass,
    })
}

/// Classify a request for the XDP cache, or return `None` when its reply must
/// not be shared through a question-keyed entry.
pub fn xdp_cache_shape(request: &Request) -> Option<XdpCacheShape> {
    xdp_cache_admission(request).map(|admission| admission.shape)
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
