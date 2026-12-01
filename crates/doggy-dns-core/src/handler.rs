use async_trait::async_trait;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::naming::{protocol_name, response_code_name};
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_proto::op::{Header, HeaderCounts, MessageType, Metadata, OpCode, ResponseCode};
use hickory_proto::rr::{LowerName, Record, RecordType};
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::xfer::Protocol;
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, RequestHandler, RequestInfo, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupRecords, MessageResponseBuilder,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::Instant;
use tracing::Instrument;

/// Cycles the address records of a multi-record response, one step per rotated response.
///
/// A DNS client that takes the first record — which is what most resolvers and every
/// `getaddrinfo` caller effectively do — otherwise keeps landing on the same instance, because
/// the authority emits them in registration order.
/// Only the answer's trailing A/AAAA records rotate: records ahead of them stay put, because a
/// CNAME at the head of a chain is answer structure, and no other record type carries a set of
/// interchangeable instances to spread across. Address order is free to move — RFC 4034 §6.3
/// sorts an RRset canonically before signing — so rotating anything else would only reorder an
/// authority's output for no benefit.
/// The cursor is one counter for the whole handler, not one per name: every rotated response
/// moves it by one, whereas a per-name cursor would need a table that grows with the names seen
/// and an eviction policy to go with it. Traffic on other names only makes a given name's step
/// jump further ahead, which spreads no worse.
/// Rotation returns the start of the trailing address records and an offset into them, so the
/// emit path replays the records from there without moving or cloning them.
#[derive(Debug)]
pub struct AnswerRotation {
    enabled: bool,
    cursor: AtomicUsize,
}

impl AnswerRotation {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            cursor: AtomicUsize::new(0),
        }
    }

    /// Advances the cursor and returns the start of the rotating tail and the offset into it, so
    /// its first entry walks the instance list. Tails of one record and empty answers are left
    /// alone; one instance is the common case.
    pub fn turn(&self, answers: &[Record]) -> (usize, usize) {
        if !self.enabled {
            return (0, 0);
        }
        let start = rotating_tail(answers);
        let tail_len = answers.len() - start;
        if tail_len < 2 {
            return (start, 0);
        }
        (
            start,
            self.cursor.fetch_add(1, Ordering::Relaxed) % tail_len,
        )
    }
}

/// Where the rotating tail begins: the last answer and every A/AAAA record before it. The scan
/// compares record types only, not owner names: a compliant answer holds one address RRset at
/// the question's final name, so an adjacent same-type run of another owner only appears in
/// non-compliant upstream data. A and AAAA are separate RRsets whose order carries no meaning
/// either way (RFC 4034 §6.3), so one RRset can end up split across the wrap point.
fn rotating_tail(answers: &[Record]) -> usize {
    let Some(last) = answers.last() else {
        return 0;
    };
    if !is_address(last.record_type()) {
        return answers.len();
    }
    let mut start = answers.len() - 1;
    while start > 0 && is_address(answers[start - 1].record_type()) {
        start -= 1;
    }
    start
}

fn is_address(record_type: RecordType) -> bool {
    matches!(record_type, RecordType::A | RecordType::AAAA)
}

/// The answer records with the tail starting at `tail_start` rotated to begin at `offset`;
/// everything ahead of the tail keeps its place.
fn rotated(records: &[Record], tail_start: usize, offset: usize) -> impl Iterator<Item = &Record> {
    let (head, tail) = records.split_at(tail_start);
    head.iter()
        .chain(tail[offset..].iter())
        .chain(tail[..offset].iter())
}

/// The per-query facts every response path logs and reports, fixed once the
/// authority has answered.
struct QueryContext<'a> {
    request_id: u16,
    query: &'a LowerName,
    qtype: RecordType,
    /// The handler that answered, or `None` when the chain skipped everything.
    authority: Option<&'a Arc<str>>,
    authoritative: bool,
    start: Instant,
}

impl QueryContext<'_> {
    /// The name the logs print; "none" when no handler claimed the query.
    fn authority_name(&self) -> &str {
        self.authority.map_or("none", |name| &**name)
    }

    /// The same name for [`RequestOutcome`], which keeps its own handle.
    fn authority_owned(&self) -> Arc<str> {
        self.authority.cloned().unwrap_or_else(|| Arc::from("none"))
    }
}

pub struct DoggyDnsHandler {
    middlewares: Vec<Arc<dyn Middleware>>,
    authority_chain: Arc<AuthorityChain>,
    xdp_enabled: bool,
    rotation: AnswerRotation,
}

impl DoggyDnsHandler {
    pub fn new(
        middlewares: Vec<Arc<dyn Middleware>>,
        authority_chain: Arc<AuthorityChain>,
        xdp_enabled: bool,
        rotation: AnswerRotation,
    ) -> Self {
        Self {
            middlewares,
            authority_chain,
            xdp_enabled,
            rotation,
        }
    }

    /// Report the outcome to the middlewares whose `before_request` ran, which
    /// is the first `started` entries: a short-circuit never unbalances a
    /// counter that `before_request` incremented.
    fn finish(
        &self,
        request: &Request,
        start: Instant,
        span: &tracing::Span,
        outcome: &RequestOutcome,
        started: usize,
    ) {
        let duration_ms = start.elapsed().as_millis() as u64;
        record_outcome(span, outcome, duration_ms);
        for middleware in &self.middlewares[..started] {
            middleware.after_request(request, duration_ms, outcome);
        }
    }

    /// Send a successful lookup. Rotation happens before anything reads the
    /// order, so the response, the XDP cache payload and the answer count all
    /// see one sequence.
    async fn send_ok<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        lookup: AuthLookup,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let records = answer_records(lookup);
        let answers = records.as_slice();
        let (tail_start, offset) = self.rotation.turn(answers);
        let answer_count = answers.len();

        // AA marks data the server owns; RA only when the answer
        // came from a recursive backend (forward/native).
        let metadata = response_metadata(request, ResponseCode::NoError, ctx.authoritative);

        let resp_bytes = if self.xdp_enabled {
            serialize_for_xdp(request, |probe| {
                let b = MessageResponseBuilder::from_message_request(request);
                let rotated_answers = rotated(answers, tail_start, offset);
                b.build(metadata, rotated_answers, &[], &[], &[])
                    .destructive_emit(probe)
                    .is_ok()
            })
        } else {
            None
        };

        let min_ttl = if self.xdp_enabled {
            min_ttl_from_records(answers)
        } else {
            None
        };

        let send_builder = MessageResponseBuilder::from_message_request(request);
        let rotated_answers = rotated(answers, tail_start, offset);
        let response = send_builder.build(metadata, rotated_answers, &[], &[], &[]);

        match response_handle.send_response(response).await {
            Ok(info) => {
                tracing::info!(
                    request_id = ctx.request_id,
                    query = %ctx.query,
                    qtype = ?ctx.qtype,
                    authority = ctx.authority_name(),
                    answers = answer_count,
                    duration_ms = ctx.start.elapsed().as_millis() as u64,
                    response_code = ?ResponseCode::NoError,
                    "query resolved"
                );
                (
                    info,
                    RequestOutcome::success(
                        ctx.authority_owned(),
                        answer_count,
                        resp_bytes,
                        min_ttl,
                    ),
                )
            }
            Err(e) => {
                tracing::error!(
                    request_id = ctx.request_id,
                    query = %ctx.query,
                    qtype = ?ctx.qtype,
                    authority = ctx.authority_name(),
                    error = %e,
                    "failed to send response"
                );
                (
                    send_error(
                        request,
                        response_handle,
                        ResponseCode::ServFail,
                        false,
                        None,
                    )
                    .await,
                    RequestOutcome::authority_error(ResponseCode::ServFail, ctx.authority_owned()),
                )
            }
        }
    }

    /// Send the answer an authority could not produce. Only a negative one is
    /// worth caching, and only a SERVFAIL is worth a warning.
    async fn send_lookup_error<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        error: &LookupError,
        soa: Option<&Record>,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let response_code = response_code_for_lookup_error(error);
        let negative_cacheable = matches!(
            response_code,
            ResponseCode::NoError | ResponseCode::NXDomain
        );
        let resp_bytes = if self.xdp_enabled && negative_cacheable {
            xdp_error_payload(request, response_code, ctx.authoritative, soa)
        } else {
            None
        };

        if response_code == ResponseCode::ServFail {
            tracing::warn!(
                request_id = ctx.request_id,
                query = %ctx.query,
                qtype = ?ctx.qtype,
                authority = ctx.authority_name(),
                error = %error,
                response_code = ?response_code,
                "authority returned error"
            );
        } else {
            tracing::debug!(
                request_id = ctx.request_id,
                query = %ctx.query,
                qtype = ?ctx.qtype,
                authority = ctx.authority_name(),
                response_code = ?response_code,
                "authority returned negative response"
            );
        }

        let mut outcome = RequestOutcome::authority_error(response_code, ctx.authority_owned());
        outcome.response_bytes = resp_bytes;
        (
            send_error(
                request,
                response_handle,
                response_code,
                ctx.authoritative,
                soa,
            )
            .await,
            outcome,
        )
    }

    /// Send the `NXDOMAIN` for a query that no authority in the chain claimed.
    /// There is no answering authority to name and nothing recursive about the
    /// refusal, so both the log and the response leave those out.
    async fn send_unhandled<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let resp_bytes = if self.xdp_enabled {
            xdp_error_payload(request, ResponseCode::NXDomain, false, None)
        } else {
            None
        };

        tracing::info!(
            request_id = ctx.request_id,
            query = %ctx.query,
            qtype = ?ctx.qtype,
            response_code = ?ResponseCode::NXDomain,
            "no authority handled query"
        );
        (
            send_error(
                request,
                response_handle,
                ResponseCode::NXDomain,
                false,
                None,
            )
            .await,
            RequestOutcome::nxdomain(resp_bytes),
        )
    }
}

#[async_trait]
impl RequestHandler for DoggyDnsHandler {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        mut response_handle: R,
    ) -> ResponseInfo {
        let start = Instant::now();
        let request_id = request.metadata.id;

        let span = tracing::info_span!(
            "dns.request",
            otel.kind = "server",
            request_id = %request_id,
            "dns.question.name" = tracing::field::Empty,
            "dns.question.type" = tracing::field::Empty,
            "network.protocol.name" = tracing::field::Empty,
            "client.address" = tracing::field::Empty,
            "client.port" = tracing::field::Empty,
            "dns.response.code" = tracing::field::Empty,
            "dns.authority" = tracing::field::Empty,
            "dns.answers" = tracing::field::Empty,
            "dns.duration_ms" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let span_for_body = span.clone();

        async move {
            let middleware_count = self.middlewares.len();

            // Run before_request on all middlewares
            for (index, middleware) in self.middlewares.iter().enumerate() {
                if let MiddlewareAction::ShortCircuit = middleware.before_request(request) {
                    let outcome = RequestOutcome::error(ResponseCode::Refused);
                    self.finish(request, start, &span_for_body, &outcome, index + 1);
                    tracing::warn!(
                        request_id = request_id,
                        duration_ms = start.elapsed().as_millis() as u64,
                        response_code = ?ResponseCode::Refused,
                        "request short-circuited by middleware"
                    );
                    return send_error(
                        request,
                        &mut response_handle,
                        ResponseCode::Refused,
                        false,
                        None,
                    )
                    .await;
                }
            }

            // Extract query info
            let request_info = match request.request_info() {
                Ok(info) => info,
                Err(e) => {
                    let outcome = RequestOutcome::error(ResponseCode::FormErr);
                    self.finish(request, start, &span_for_body, &outcome, middleware_count);
                    tracing::warn!(
                        request_id = request_id,
                        error = %e,
                        "failed to parse request info"
                    );
                    return send_error(
                        request,
                        &mut response_handle,
                        ResponseCode::FormErr,
                        false,
                        None,
                    )
                    .await;
                }
            };

            record_query_fields(&span_for_body, &request_info);

            // Resolve through authority chain. `query.name()` is the `LowerName`
            // the server already lowercased once at parse time, so it goes to the
            // chain by reference and the spans print it by reference too.
            let query_type = request_info.query.query_type();
            let query_name = request_info.query.name();
            let resolve_span = tracing::info_span!(
                "dns.resolve",
                "dns.question.name" = %query_name,
                "dns.question.type" = tracing::field::display(query_type),
                "dns.authority" = tracing::field::Empty,
                "dns.answers" = tracing::field::Empty,
            );
            let resolve_result = self
                .authority_chain
                .resolve(query_name, query_type, Some(&request_info))
                .instrument(resolve_span.clone())
                .await;

            let authoritative = resolve_result.authoritative;
            let soa = resolve_result.soa;
            resolve_span.record(
                "dns.authority",
                tracing::field::display(resolve_result.handler_name.as_deref().unwrap_or("none")),
            );

            // What every response path logs and reports, fixed once the
            // authority has answered.
            let ctx = QueryContext {
                request_id,
                query: query_name,
                qtype: query_type,
                authority: resolve_result.handler_name.as_ref(),
                authoritative,
                start,
            };

            let (response_info, outcome) = match resolve_result.outcome {
                LookupControlFlow::Continue(Ok(lookup)) | LookupControlFlow::Break(Ok(lookup)) => {
                    self.send_ok(request, &mut response_handle, lookup, &ctx)
                        .await
                }
                LookupControlFlow::Continue(Err(e)) | LookupControlFlow::Break(Err(e)) => {
                    self.send_lookup_error(request, &mut response_handle, &e, soa.as_deref(), &ctx)
                        .await
                }
                LookupControlFlow::Skip => {
                    self.send_unhandled(request, &mut response_handle, &ctx)
                        .await
                }
            };

            resolve_span.record("dns.answers", tracing::field::display(outcome.answers));
            self.finish(request, start, &span_for_body, &outcome, middleware_count);

            response_info
        }
        .instrument(span)
        .await
    }
}

/// Map an authority lookup error to the DNS response code it represents.
fn response_code_for_lookup_error(error: &LookupError) -> ResponseCode {
    match error {
        LookupError::NameExists => ResponseCode::NoError,
        LookupError::ResponseCode(code) => *code,
        LookupError::NetError(e) if e.is_nx_domain() => ResponseCode::NXDomain,
        LookupError::NetError(e) if e.is_no_records_found() => ResponseCode::NoError,
        _ => ResponseCode::ServFail,
    }
}

/// Attach the query, transport and client to the request span. These are the
/// attributes every response path shares, so they are recorded once here,
/// before the authority is asked.
fn record_query_fields(span: &tracing::Span, info: &RequestInfo<'_>) {
    span.record(
        "dns.question.name",
        tracing::field::display(info.query.name()),
    );
    span.record(
        "dns.question.type",
        tracing::field::display(info.query.query_type()),
    );
    span.record(
        "network.protocol.name",
        tracing::field::display(protocol_name(info.protocol)),
    );
    span.record("client.address", tracing::field::display(info.src.ip()));
    span.record("client.port", info.src.port());
}

fn record_outcome(span: &tracing::Span, outcome: &RequestOutcome, duration_ms: u64) {
    let code = response_code_name(outcome.response_code);
    span.record("dns.response.code", tracing::field::display(code));
    span.record("dns.duration_ms", duration_ms);
    span.record(
        "dns.authority",
        tracing::field::display(outcome.authority.as_deref().unwrap_or("none")),
    );
    span.record("dns.answers", tracing::field::display(outcome.answers));

    let status = if matches!(
        outcome.response_code,
        ResponseCode::NoError | ResponseCode::NXDomain
    ) {
        "OK"
    } else {
        "ERROR"
    };
    span.record("otel.status_code", status);
}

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
fn serialize_for_xdp(
    request: &Request,
    emit_fn: impl FnOnce(&mut BinEncoder<'_>) -> bool,
) -> Option<Vec<u8>> {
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

/// The XDP cache payload for a response that carries no answer records: the
/// negative and all-skipped paths share this shape, and only the SOA in the
/// authority section tells them apart.
fn xdp_error_payload(
    request: &Request,
    response_code: ResponseCode,
    authoritative: bool,
    soa: Option<&Record>,
) -> Option<Vec<u8>> {
    serialize_for_xdp(request, |probe| {
        MessageResponseBuilder::from_message_request(request)
            .build(
                response_metadata(request, response_code, authoritative),
                std::iter::empty::<&Record>(),
                &[],
                soa,
                &[],
            )
            .destructive_emit(probe)
            .is_ok()
    })
}

/// Answer records borrowed from the lookup they belong to, or moved out of it
/// when the lookup owns a contiguous `Vec`.
///
/// The authorities we own build answers as `LookupRecords::Section`, an owned
/// `Vec`, so handing it over is a free transfer. `forward` and `native` return
/// `AuthLookup::Resolved`, whose records live inside the resolver's `Lookup`
/// behind an `Arc`; keeping the `Lookup` alive and borrowing its slice avoids
/// the per-record clone that used to allocate a new `Name` whenever it outgrew
/// `Name`'s inline buffer. The remaining record-set shapes are not contiguous,
/// so those still collect by clone. Order is preserved: `Section` iterates
/// forward, and `AuthLookup::iter` already ignored `additionals`, so the `..`
/// binding drops nothing the response carried.
enum AnswerRecords {
    Owned(Vec<Record>),
    Resolved(Lookup),
}

impl AnswerRecords {
    fn as_slice(&self) -> &[Record] {
        match self {
            Self::Owned(records) => records,
            Self::Resolved(lookup) => lookup.answers(),
        }
    }
}

fn answer_records(lookup: AuthLookup) -> AnswerRecords {
    match lookup {
        AuthLookup::Records {
            answers: LookupRecords::Section(records),
            ..
        } => AnswerRecords::Owned(records),
        AuthLookup::Resolved(lookup) => AnswerRecords::Resolved(lookup),
        lookup => AnswerRecords::Owned(lookup.iter().cloned().collect()),
    }
}

/// Extract the minimum TTL from a slice of DNS records.
fn min_ttl_from_records(records: &[hickory_proto::rr::Record]) -> Option<u32> {
    records.iter().map(|r| r.ttl).min()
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

/// Build response metadata with the AA/RA flags that match the answering
/// authority: authoritative zones set AA and clear RA, recursive backends do
/// the opposite.
fn response_metadata(
    request: &Request,
    response_code: ResponseCode,
    authoritative: bool,
) -> Metadata {
    let mut metadata = Metadata::response_from_request(&request.metadata);
    metadata.message_type = MessageType::Response;
    metadata.op_code = OpCode::Query;
    metadata.response_code = response_code;
    metadata.authoritative = authoritative;
    metadata.recursion_available = !authoritative;
    metadata
}

async fn send_error<R: ResponseHandler>(
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    authoritative: bool,
    soa: Option<&Record>,
) -> ResponseInfo {
    let builder = MessageResponseBuilder::from_message_request(request);
    let response = builder.build(
        response_metadata(request, response_code, authoritative),
        std::iter::empty::<&Record>(),
        &[],
        soa,
        &[],
    );
    match response_handle.send_response(response).await {
        Ok(info) => info,
        Err(e) => {
            tracing::error!(
                response_code = ?response_code,
                error = %e,
                "failed to send error response"
            );
            Header {
                metadata: response_metadata(request, ResponseCode::ServFail, false),
                counts: HeaderCounts::default(),
            }
            .into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{XDP_CACHE_MAX_SIZE, serialize_for_xdp};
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

    /// The cap is only worth anything if serialization actually stops at it:
    /// without `set_max_size` the whole 40-record answer fits the client's 1232
    /// bytes, and this length check is what turns red.
    #[test]
    fn the_probe_stops_emitting_at_the_cache_cap() {
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        let request = dns_request(1234, "my-svc.example.", RecordType::A, Some(edns));

        let name = Name::from_str("my-svc.example.").expect("valid name");
        let records: Vec<Record> = (0..40)
            .map(|i| Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(10, 0, 0, i)))))
            .collect();
        let metadata = super::response_metadata(&request, ResponseCode::NoError, true);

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
