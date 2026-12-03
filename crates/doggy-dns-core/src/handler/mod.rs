//! Request pipeline: middleware chain → authority chain → response, plus the
//! rotation, XDP-payload and refresh pieces it composes.

mod refresh;
mod rotation;
mod xdp_payload;

pub use refresh::{Resolution, SharedHandler, resolve_in_process};
pub use rotation::AnswerRotation;

use async_trait::async_trait;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::naming::{protocol_name, response_code_name};
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_proto::op::{Edns, Header, HeaderCounts, MessageType, Metadata, OpCode, ResponseCode};
use hickory_proto::rr::{DNSClass, LowerName, Record, RecordType};
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, RequestHandler, RequestInfo, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupRecords, MessageResponseBuilder,
};
use rotation::rotated;
use std::sync::Arc;
use tokio::time::Instant;
use tracing::Instrument;
use xdp_payload::{serialize_for_xdp, xdp_error_payload};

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
        let edns = response_edns(request);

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

        let send_builder = response_builder(request, edns.as_ref());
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

    /// Send `REFUSED` for a query no authority in the chain claimed. There is no
    /// answering authority to name and nothing authoritative to cache, so the log
    /// and the response leave both out.
    async fn send_unhandled<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        tracing::info!(
            request_id = ctx.request_id,
            query = %ctx.query,
            qtype = ?ctx.qtype,
            response_code = ?ResponseCode::Refused,
            "no authority handled query"
        );
        (
            send_error(request, response_handle, ResponseCode::Refused, false, None).await,
            RequestOutcome::error(ResponseCode::Refused),
        )
    }

    /// Report an error outcome and send the bare error response. Callers own
    /// the log line, since its context differs; `started` is the number of
    /// middlewares whose `before_request` ran.
    async fn finish_with_error<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        response_code: ResponseCode,
        started: usize,
        start: Instant,
        span: &tracing::Span,
    ) -> ResponseInfo {
        self.finish(
            request,
            start,
            span,
            &RequestOutcome::error(response_code),
            started,
        );
        send_error(request, response_handle, response_code, false, None).await
    }
}

/// The refusal for a request the handler cannot serve before middleware and
/// the authority chain: BADVERS for an EDNS version above 0 (checked first,
/// like hickory's Catalog), NOTIMP for a non-QUERY opcode.
fn early_refusal(request: &Request) -> Option<(ResponseCode, &'static str)> {
    if request.edns.as_ref().is_some_and(|edns| edns.version() > 0) {
        return Some((ResponseCode::BADVERS, "unsupported EDNS version"));
    }
    if request.metadata.op_code != OpCode::Query {
        return Some((ResponseCode::NotImp, "unsupported opcode"));
    }
    None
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
            // Anything the handler cannot serve is refused before middleware
            // and the authority chain; the reason is logged with the request.
            if let Some((response_code, reason)) = early_refusal(request) {
                tracing::warn!(
                    request_id,
                    reason,
                    op_code = %request.metadata.op_code,
                    edns_version = ?request.edns.as_ref().map(Edns::version),
                    client = %request.src(),
                    protocol = ?request.protocol(),
                    "request refused before resolution"
                );
                return self
                    .finish_with_error(
                        request,
                        &mut response_handle,
                        response_code,
                        0,
                        start,
                        &span_for_body,
                    )
                    .await;
            }

            let middleware_count = self.middlewares.len();

            // Run before_request on all middlewares
            for (index, middleware) in self.middlewares.iter().enumerate() {
                if let MiddlewareAction::ShortCircuit = middleware.before_request(request) {
                    tracing::warn!(
                        request_id = request_id,
                        duration_ms = start.elapsed().as_millis() as u64,
                        response_code = ?ResponseCode::Refused,
                        "request short-circuited by middleware"
                    );
                    return self
                        .finish_with_error(
                            request,
                            &mut response_handle,
                            ResponseCode::Refused,
                            index + 1,
                            start,
                            &span_for_body,
                        )
                        .await;
                }
            }

            // Extract query info
            let request_info = match request.request_info() {
                Ok(info) => info,
                Err(e) => {
                    tracing::warn!(
                        request_id = request_id,
                        error = %e,
                        "failed to parse request info"
                    );
                    return self
                        .finish_with_error(
                            request,
                            &mut response_handle,
                            ResponseCode::FormErr,
                            middleware_count,
                            start,
                            &span_for_body,
                        )
                        .await;
                }
            };

            record_query_fields(&span_for_body, &request_info);

            // Only Internet-class data exists here. CHAOS/HESIOD and the
            // meta-classes are refused before the authority chain, which
            // otherwise answers them with IN records.
            let query_class = request_info.query.query_class();
            if query_class != DNSClass::IN {
                tracing::warn!(
                    request_id,
                    query = %request_info.query.name(),
                    qtype = %request_info.query.query_type(),
                    qclass = ?query_class,
                    client = %request_info.src,
                    protocol = ?request_info.protocol,
                    "unsupported query class"
                );
                return self
                    .finish_with_error(
                        request,
                        &mut response_handle,
                        ResponseCode::Refused,
                        middleware_count,
                        start,
                        &span_for_body,
                    )
                    .await;
            }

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

/// The OPT record a response echoes. Present only when the request carried
/// one: always version 0, with the requestor's payload size and DO bit
/// (RFC 6891, RFC 3225). Request options are not echoed.
fn response_edns(request: &Request) -> Option<Edns> {
    let request_edns = request.edns.as_ref()?;
    let mut edns = Edns::new();
    edns.set_version(0);
    edns.set_max_payload(request_edns.max_payload());
    edns.set_dnssec_ok(request_edns.flags().dnssec_ok);
    Some(edns)
}

/// A response builder carrying the echoed OPT record, if the request had one.
fn response_builder<'a>(
    request: &'a Request,
    edns: Option<&'a Edns>,
) -> MessageResponseBuilder<'a> {
    let mut builder = MessageResponseBuilder::from_message_request(request);
    if let Some(edns) = edns {
        builder.edns(edns);
    }
    builder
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
    let edns = response_edns(request);
    let builder = response_builder(request, edns.as_ref());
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
