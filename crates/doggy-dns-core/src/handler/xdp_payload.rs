//! Wire payloads the XDP cache middleware stores in the kernel map.

use super::response::{emit_built_response, response_metadata};
use super::{Records, ResponseClass, Sections};
use doggy_dns_plugin::MAX_RESPONSE_SIZE;
use doggy_dns_plugin::XdpCacheShape;
use hickory_proto::op::{Edns, ResponseCode};
use hickory_proto::rr::Record;
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::Request;
use std::cell::Cell;

thread_local! {
    /// Encoding scratch reused by every probe on this worker. Probes run to
    /// completion without awaiting, so the buffer never crosses a task
    /// boundary; only an admitted reply is copied out of it.
    static PROBE_BUFFER: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

// A skipped oversized response must not pin a large buffer to the worker.
const SCRATCH_RETAIN_LIMIT: usize = 4096;

/// Serialize a DNS response to wire format for the XDP cache using the shape
/// and echoed OPT already classified by the caller.
///
/// The probe is capped at the smaller of the client's advertised max size and
/// [`MAX_RESPONSE_SIZE`]: an answer that would overflow the cache is truncated
/// (TC) inside the probe instead of being serialized up to the client's full
/// EDNS buffer only to be thrown away. The payload is admitted only when it
/// fits the cache and is not truncated; returns `None` in all other cases
/// (those responses fall through to userspace).
pub(super) fn serialize_for_xdp_with_shape(
    request: &Request,
    shape: XdpCacheShape,
    edns: Option<&Edns>,
    emit_fn: impl FnOnce(&mut BinEncoder<'_>, Option<&Edns>) -> bool,
) -> Option<Vec<u8>> {
    probe_for_xdp_with_shape(request, shape, edns, false, emit_fn).and_then(|probe| probe.payload)
}

fn log_skipped_xdp(request: &Request, bytes: usize, reason: &str) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    if let Ok(info) = request.request_info() {
        tracing::debug!(
            request_id = request.metadata.id,
            query = %info.query.name(),
            qtype = %info.query.query_type(),
            protocol = ?info.protocol,
            client = %info.src,
            bytes,
            limit = MAX_RESPONSE_SIZE,
            reason,
            "skipping XDP cache"
        );
    } else {
        tracing::debug!(
            request_id = request.metadata.id,
            bytes,
            limit = MAX_RESPONSE_SIZE,
            reason,
            "skipping XDP cache"
        );
    }
}

/// One serialization of a response for the XDP cache. When RRL also needs the
/// response size, `full_size` keeps the encoder at the client's wire limit
/// instead of the cache cap, returning the emitted wire length and any
/// cache-admissible payload together.
pub(super) struct XdpProbe {
    pub(super) payload: Option<Vec<u8>>,
    pub(super) size: u16,
}

pub(super) fn probe_for_xdp_with_shape(
    request: &Request,
    shape: XdpCacheShape,
    edns: Option<&Edns>,
    full_size: bool,
    emit_fn: impl FnOnce(&mut BinEncoder<'_>, Option<&Edns>) -> bool,
) -> Option<XdpProbe> {
    let edns = match shape {
        XdpCacheShape::Plain => None,
        XdpCacheShape::Edns => edns,
    };
    let wire_max = max_message_size(request.protocol(), request.edns.as_ref());
    let max_size = if full_size {
        wire_max
    } else {
        wire_max.min(MAX_RESPONSE_SIZE as u16)
    };
    PROBE_BUFFER.with(|slot| {
        let mut bytes = slot.take();
        bytes.clear();
        let emitted = {
            let mut encoder = BinEncoder::new(&mut bytes);
            encoder.set_max_size(max_size);
            emit_fn(&mut encoder, edns)
        };
        let probe = if !emitted {
            tracing::warn!(
                request_id = request.metadata.id,
                "failed to serialize response for XDP cache"
            );
            None
        } else {
            // TC, not the length, is the admission gate: a rolled-back record
            // can leave bytes in the buffer while the header still says
            // truncated.
            let skip_reason = if bytes.len() > MAX_RESPONSE_SIZE {
                Some("response exceeds XDP cache capacity")
            } else if bytes.get(2).is_some_and(|flags| flags & 0x02 != 0) {
                Some("response is truncated")
            } else {
                None
            };
            let size = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
            match skip_reason {
                Some(reason) => {
                    log_skipped_xdp(request, bytes.len(), reason);
                    Some(XdpProbe {
                        payload: None,
                        size,
                    })
                }
                None => Some(XdpProbe {
                    payload: Some(bytes[..bytes.len()].to_vec()),
                    size,
                }),
            }
        };
        if bytes.capacity() <= SCRATCH_RETAIN_LIMIT {
            slot.set(bytes);
        }
        probe
    })
}

/// The XDP probe for a negative response that carries no answer records:
/// NXDOMAIN and NODATA share this shape, and the SOA in the authority
/// section identifies the zone. `full_size` selects the encoder's wire limit
/// for RRL byte accounting instead of the XDP cache cap.
#[allow(clippy::too_many_arguments)]
pub(super) fn xdp_error(
    request: &Request,
    shape: XdpCacheShape,
    edns: Option<&Edns>,
    full_size: bool,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
) -> Option<XdpProbe> {
    probe_for_xdp_with_shape(request, shape, edns, full_size, |probe, edns| {
        emit_error_response(request, edns, response_code, class, soa, probe)
    })
}

fn emit_error_response(
    request: &Request,
    edns: Option<&Edns>,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
    probe: &mut BinEncoder<'_>,
) -> bool {
    let metadata = response_metadata(request, response_code, class);
    let sections = Sections {
        class,
        response_code,
        answers: Records::empty(),
        authorities: Records::empty(),
        additionals: Records::empty(),
        soa,
    };
    emit_built_response(request, metadata, &sections, 0, 0, probe, edns)
}

/// Compute the max message size for the BinEncoder, matching hickory's response
/// encoder: the echoed response OPT goes through `Edns::set_max_payload`, which
/// floors an advertised UDP payload below 512 to 512 (RFC 6891). The kernel
/// replay gate separately compares the live client's raw advertised payload
/// against the stored reply and passes oversized replays to userspace.
pub(super) fn max_message_size(protocol: Protocol, edns: Option<&hickory_proto::op::Edns>) -> u16 {
    match protocol {
        Protocol::Udp => match edns {
            Some(edns) => edns.max_payload().max(512),
            None => 512,
        },
        _ => u16::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::super::response::{response_builder, response_edns};
    use super::{ResponseClass, serialize_for_xdp_with_shape, xdp_error};
    use doggy_dns_plugin::MAX_RESPONSE_SIZE;
    use doggy_dns_plugin::xdp_cache_admission;
    use doggy_dns_testutil::dns_request;
    use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
    use hickory_proto::rr::rdata::{A, TSIG, opt::EdnsOption};
    use hickory_proto::rr::{Name, RData, Record, RecordType};
    use hickory_proto::serialize::binary::BinEncoder;
    use hickory_server::net::xfer::Protocol;
    use hickory_server::server::Request;
    use hickory_server::zone_handler::MessageResponseBuilder;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    /// A plain request and one clean OPT RR may share a question-keyed entry;
    /// anything else (TSIG, extra additionals, EDNS options, DO=1, a non-zero
    /// version) cannot be replayed to another client. The kernel applies the
    /// same classification from the wire, so the two sides admit the same set.
    fn cache_shape(request: &Request) -> Option<doggy_dns_plugin::XdpCacheShape> {
        xdp_cache_admission(request).map(|admission| admission.shape)
    }

    fn serialize_for_test(
        request: &Request,
        emit: impl FnOnce(&mut BinEncoder<'_>, Option<&Edns>) -> bool,
    ) -> Option<Vec<u8>> {
        let shape = cache_shape(request)?;
        let edns = response_edns(request);
        serialize_for_xdp_with_shape(request, shape, edns.as_ref(), emit)
    }

    /// One clean OPT is cacheable, and the stored reply ends with its 11-byte
    /// echo. The kernel patches the payload class per hit.
    #[test]
    fn clean_edns_queries_are_serialized_with_the_opt() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        let shape = cache_shape(&request).expect("clean OPT is cacheable");
        let edns = response_edns(&request);
        let bytes = xdp_error(
            &request,
            shape,
            edns.as_ref(),
            false,
            ResponseCode::NoError,
            ResponseClass::Authoritative,
            None,
        )
        .and_then(|probe| probe.payload)
        .expect("a clean OPT reply must be admitted");

        assert_eq!(&bytes[10..12], &1u16.to_be_bytes(), "ARCOUNT must be 1");
        let opt = &bytes[bytes.len() - 11..];
        assert_eq!(opt[0], 0, "OPT owner name is the root");
        assert_eq!(&opt[1..3], &41u16.to_be_bytes(), "OPT type");
        assert_eq!(&opt[3..5], &1232u16.to_be_bytes(), "payload size echoed");
        assert_eq!(&opt[5..9], &[0, 0, 0, 0], "version, DO and Z are zero");
        assert_eq!(&opt[9..11], &[0, 0], "no options");
    }

    /// DO=1 is left out even though the OPT itself is clean: a cached answer
    /// may lack the DNSSEC records the client asked for.
    #[test]
    fn dnssec_ok_queries_are_not_serialized_for_the_cache() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        edns.set_dnssec_ok(true);
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        assert!(serialize_for_test(&request, |_, _| true).is_none());
    }

    /// Any EDNS option (ECS, COOKIE, PADDING, ...) makes the reply
    /// client-specific, so the request stays on the userspace path.
    #[test]
    fn edns_option_queries_are_not_serialized_for_the_cache() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        edns.options_mut()
            .insert(EdnsOption::Unknown(65001, vec![1, 2, 3]));
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        assert!(serialize_for_test(&request, |_, _| true).is_none());
    }

    /// A non-zero EDNS version is answered BADVERS before the chain, and its
    /// reply must not be cached under the version-0 key.
    #[test]
    fn unsupported_edns_versions_are_not_serialized_for_the_cache() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        edns.set_version(1);
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        assert!(serialize_for_test(&request, |_, _| true).is_none());
    }

    fn query_message(id: u16) -> Message {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(Name::from_str("my-svc.example.").expect("valid name"));
        query.set_query_type(RecordType::A);
        message.add_query(query);
        message
    }

    fn request_from_message(message: &Message) -> Request {
        let bytes = message.to_vec().expect("message encodes");
        Request::from_bytes(
            bytes,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 12345)),
            Protocol::Udp,
        )
        .expect("request parses")
    }

    /// A TSIG-signed query must stay on the userspace path, where it is refused,
    /// even though the rest of the query looks plain.
    #[test]
    fn tsig_queries_are_not_serialized_for_the_cache() {
        let mut message = query_message(1234);
        let tsig = TSIG::new(
            TsigAlgorithm::HmacSha256,
            0,
            300,
            vec![0u8; 32],
            1234,
            None,
            Vec::new(),
        );
        // `Message::set_signature` is behind hickory-proto's internal
        // `__dnssec` feature, so put the same TSIG RR in the additional section
        // (wire-identical; the parser moves it to `signature` when that feature
        // is on and leaves it in `additionals` otherwise).
        message.add_additional(Record::from_rdata(
            Name::from_str("key.example.").expect("valid name"),
            0,
            RData::TSIG(tsig),
        ));
        let request = request_from_message(&message);
        assert!(
            request.signature.is_some()
                || request
                    .additionals
                    .iter()
                    .any(|record| record.record_type() == RecordType::TSIG),
            "the TSIG record must survive request parsing"
        );

        assert!(serialize_for_test(&request, |_, _| true).is_none());
    }

    /// Any additional record besides one clean OPT makes the reply
    /// client-specific, so the request must not be admitted.
    #[test]
    fn extra_additional_records_are_not_serialized_for_the_cache() {
        let mut message = query_message(1234);
        message.add_additional(Record::from_rdata(
            Name::from_str("extra.example.").expect("valid name"),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
        ));
        let request = request_from_message(&message);
        assert_eq!(request.additionals.len(), 1);

        assert!(serialize_for_test(&request, |_, _| true).is_none());
    }

    /// A full-size probe must still respect the client's wire limit: a
    /// response too large for a plain UDP client is truncated exactly as the
    /// sent reply is, instead of being encoded past the client's buffer.
    #[test]
    fn full_size_probe_matches_the_client_wire_limit() {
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
        let probe = super::probe_for_xdp_with_shape(
            &request,
            cache_shape(&request).expect("plain query is cacheable"),
            None,
            true,
            |encoder, _| {
                MessageResponseBuilder::from_message_request(&request)
                    .build(metadata, records.iter(), &[], &[], &[])
                    .destructive_emit(encoder)
                    .is_ok()
            },
        )
        .expect("probe emits");
        assert!(
            probe.payload.is_none(),
            "a truncated reply must not be cached"
        );
        assert!(
            probe.size <= MAX_RESPONSE_SIZE as u16,
            "full-size probe emitted {} bytes past the 512-byte wire limit",
            probe.size
        );
    }

    /// The cache cap is only worth anything if serialization actually stops at it:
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
        let result = serialize_for_test(&request, |probe, _edns| {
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
            emitted_len <= MAX_RESPONSE_SIZE,
            "probe emitted {emitted_len} bytes past the {MAX_RESPONSE_SIZE}-byte cap"
        );
    }

    /// RFC 6891 treats an advertised UDP payload below 512 as 512, and the
    /// echoed response OPT goes through hickory's clamped setter, so the probe
    /// and RRL size must use 512 too. The kernel replay gate checks the raw
    /// per-client value separately and passes oversized replays to userspace.
    #[test]
    fn advertised_payload_below_512_is_floored_for_response_sizing() {
        let mut record = Record::from_rdata(
            Name::root(),
            0,
            RData::OPT(hickory_proto::rr::rdata::opt::OPT::new(Vec::new())),
        );
        record.dns_class = hickory_proto::rr::DNSClass::from(300);
        let edns = Edns::from(&record);
        assert_eq!(edns.max_payload(), 300);
        assert_eq!(super::max_message_size(Protocol::Udp, Some(&edns)), 512);
        assert_eq!(super::max_message_size(Protocol::Udp, None), 512);

        let mut message = query_message(1234);
        let mut opt = Record::from_rdata(
            Name::root(),
            0,
            RData::OPT(hickory_proto::rr::rdata::opt::OPT::new(Vec::new())),
        );
        opt.dns_class = hickory_proto::rr::DNSClass::from(300);
        message.add_additional(opt);
        let request = request_from_message(&message);
        assert_eq!(
            request
                .edns
                .as_ref()
                .expect("request keeps OPT")
                .max_payload(),
            512,
            "hickory floors an advertised OPT payload below 512 while parsing"
        );
        let response_edns = response_edns(&request).expect("response echoes OPT");
        assert_eq!(
            response_edns.max_payload(),
            512,
            "the response OPT setter floors the advertised payload"
        );
        let name = Name::from_str("my-svc.example.").expect("valid name");
        let records: Vec<Record> = (0..22)
            .map(|i| Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, i)))))
            .collect();
        let metadata = super::response_metadata(
            &request,
            ResponseCode::NoError,
            ResponseClass::Authoritative,
        );
        let probe = super::probe_for_xdp_with_shape(
            &request,
            cache_shape(&request).expect("clean OPT is cacheable"),
            Some(&response_edns),
            false,
            |encoder, edns| {
                response_builder(&request, edns)
                    .build(metadata, records.iter(), &[], &[], &[])
                    .destructive_emit(encoder)
                    .is_ok()
            },
        )
        .expect("probe emits");
        let payload = probe
            .payload
            .expect("a complete reply under the floored 512 limit is admitted");
        assert!(
            payload.len() > 300 && payload.len() <= MAX_RESPONSE_SIZE,
            "expected a complete reply above the raw advertised size, got {} bytes",
            payload.len()
        );
    }
}
