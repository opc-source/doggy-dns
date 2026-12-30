//! Response wire-size estimates for RRL byte budgets and bare errors.

use super::Sections;
use super::response::{response_builder, response_metadata};
use super::xdp_payload::max_message_size;
use hickory_proto::op::Edns;
use hickory_proto::rr::RData;
use hickory_server::server::Request;

// Hickory echoes the original question bytes. Our OPT carries no options.
fn empty_response_size(request: &Request) -> usize {
    12 + request.queries.as_bytes().len() + if request.edns.is_some() { 11 } else { 0 }
}

// A bare error that exceeds the client's wire limit falls back to hickory's
// 12-byte header-only SERVFAIL, the same size the encoder reports below.
pub(super) fn bare_error_size(request: &Request) -> u16 {
    let size = empty_response_size(request);
    if size > usize::from(max_message_size(request.protocol(), request.edns.as_ref())) {
        12
    } else {
        u16::try_from(size).unwrap_or(u16::MAX)
    }
}

/// The O(1) size of the common shapes; `None` means the encoder must decide
/// (a SOA, authorities, additionals or a multi-record answer).
pub(super) fn cheap_candidate_size(request: &Request, sections: &Sections<'_>) -> Option<u16> {
    if !sections.authorities.is_empty()
        || sections.soa.is_some()
        || !sections.additionals.is_empty()
    {
        return None;
    }
    let base = empty_response_size(request);
    let wire_max = usize::from(max_message_size(request.protocol(), request.edns.as_ref()));
    if sections.answers.is_empty() {
        let size = u16::try_from(base).unwrap_or(u16::MAX);
        return (usize::from(size) <= wire_max).then_some(size);
    }
    // Hickory seeds compression with the entire question including QTYPE and
    // QCLASS. A shorter first owner cannot match that byte string.
    let mut answers = sections.answers.iter();
    if let (Some(rr), None) = (answers.next(), answers.next()) {
        let owner = rr.name.len() + usize::from(!rr.name.is_root());
        if request.queries.as_bytes().len() > owner {
            let data = match rr.data {
                RData::A(_) => Some(4),
                RData::AAAA(_) => Some(16),
                _ => None,
            };
            if let Some(data) = data {
                let estimate = base + owner + 10 + data;
                if estimate <= wire_max {
                    return Some(u16::try_from(estimate).unwrap_or(u16::MAX));
                }
            }
        }
    }
    None
}

pub(super) fn candidate_size(
    request: &Request,
    sections: &Sections<'_>,
    edns: Option<&Edns>,
) -> u16 {
    if let Some(size) = cheap_candidate_size(request, sections) {
        return size;
    }

    // General records need the encoder's compression decisions. Never keep
    // large responses in thread-local storage or borrow it across an await.
    thread_local! {
        static BUFFER: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
    }
    BUFFER.with(|slot| {
        let mut bytes = slot.take();
        bytes.clear();
        let mut encoder = hickory_proto::serialize::binary::BinEncoder::new(&mut bytes);
        encoder.set_max_size(max_message_size(request.protocol(), request.edns.as_ref()));
        let result = response_builder(request, edns)
            .build(
                response_metadata(request, sections.response_code, sections.class),
                sections.answers.iter(),
                sections.authorities,
                sections.soa,
                sections.additionals,
            )
            .destructive_emit(&mut encoder);
        let size = if result.is_err() {
            // Hickory's send path falls back to a 12-byte header-only SERVFAIL.
            12
        } else {
            u16::try_from(bytes.len()).unwrap_or(u16::MAX)
        };
        if bytes.capacity() <= 4096 {
            slot.set(bytes);
        }
        size
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::{Records, ResponseClass};
    use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::{Name, RecordType};
    use hickory_server::net::xfer::Protocol;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    #[test]
    fn candidate_size_falls_back_to_the_hickory_error_header() {
        let long_names = [
            format!(
                "{}.{}.{}.{}.",
                "a".repeat(63),
                "b".repeat(63),
                "c".repeat(63),
                "d".repeat(60)
            ),
            format!(
                "{}.{}.{}.{}.",
                "e".repeat(63),
                "f".repeat(63),
                "g".repeat(63),
                "h".repeat(60)
            ),
        ];
        let mut message = Message::new(7, MessageType::Query, OpCode::Query);
        for long_name in &long_names {
            let mut query = Query::new();
            query.set_name(Name::from_str(long_name).expect("long query name"));
            query.set_query_type(RecordType::A);
            message.add_query(query);
        }
        let bytes = message.to_vec().expect("encode request");
        let src = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 53000);
        let request = Request::from_bytes(bytes, src, Protocol::Udp).expect("parse request");
        let sections = Sections {
            class: ResponseClass::NoFlags,
            response_code: ResponseCode::NoError,
            answers: Records::empty(),
            authorities: Records::empty(),
            additionals: Records::empty(),
            soa: None,
        };
        assert_eq!(candidate_size(&request, &sections, None), 12);
        assert_eq!(bare_error_size(&request), 12);
    }
}
