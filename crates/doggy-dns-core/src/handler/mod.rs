//! Request pipeline: middleware chain → authority chain → response, plus the
//! rotation, XDP-payload and refresh pieces it composes.

mod refresh;
mod rotation;
mod xdp_payload;

pub use refresh::{Resolution, SharedHandler, resolve_in_process};
pub use rotation::AnswerRotation;

use crate::security::Acl;
use async_trait::async_trait;
use doggy_dns_basic::acl::{AclConfig, AclDecision};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::naming::{protocol_name, response_code_name};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_proto::op::{
    Edns, Header, HeaderCounts, Message, MessageType, Metadata, OpCode, ResponseCode,
};
use hickory_proto::rr::{DNSClass, LowerName, RData, Record, RecordType};
use hickory_server::net::{DnsError, NetError};
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, RequestHandler, RequestInfo, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, MessageResponseBuilder,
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
    /// Only the error path still uses it; successful responses derive AA/RA
    /// from their `AuthorityResponse` variant.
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

/// AA/RA class of one emitted response.
#[derive(Clone, Copy)]
pub(crate) enum ResponseClass {
    Authoritative,
    Recursive,
    /// AA=0, RA=0: a referral, or an error that never reached a handler.
    NoFlags,
    Referral,
}

/// The sections and flags one response emits. `soa` goes into the authority
/// section through the builder's dedicated slot.
struct Sections<'a> {
    class: ResponseClass,
    response_code: ResponseCode,
    answers: &'a [Record],
    authorities: &'a [Record],
    additionals: &'a [Record],
    soa: Option<&'a Record>,
}

pub struct DoggyDnsHandler {
    middlewares: Vec<Arc<dyn Middleware>>,
    authority_chain: Arc<AuthorityChain>,
    xdp_enabled: bool,
    acl: Arc<Acl>,
    rotation: AnswerRotation,
    recursion_available: bool,
}

impl DoggyDnsHandler {
    /// A handler on the built-in disabled policy: every client is allowed, so
    /// the callers that predate the ACL keep the behaviour they had.
    pub fn new(
        middlewares: Vec<Arc<dyn Middleware>>,
        authority_chain: Arc<AuthorityChain>,
        xdp_enabled: bool,
        rotation: AnswerRotation,
    ) -> Self {
        let acl = Acl::new(AclConfig::default()).expect("the built-in default ACL compiles");
        Self::with_acl(middlewares, authority_chain, xdp_enabled, acl, rotation)
    }

    /// A handler enforcing the process-wide `acl` at the top of every request.
    pub fn with_acl(
        middlewares: Vec<Arc<dyn Middleware>>,
        authority_chain: Arc<AuthorityChain>,
        xdp_enabled: bool,
        acl: Arc<Acl>,
        rotation: AnswerRotation,
    ) -> Self {
        let recursion_available = authority_chain.recursion_available();
        Self {
            middlewares,
            authority_chain,
            xdp_enabled,
            acl,
            rotation,
            recursion_available,
        }
    }

    /// AA/RA class for an error that never reached a handler: only a server
    /// with a configured resolver advertises RA. An authoritative-only server
    /// answers AA=0/RA=0.
    fn error_class(&self) -> ResponseClass {
        if self.recursion_available {
            ResponseClass::Recursive
        } else {
            ResponseClass::NoFlags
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

    /// Send one plugin-level response: positive, negative, referral, overlay or an
    /// external (native/forward) lookup.
    async fn send_response<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        response: AuthorityResponse,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        match response {
            AuthorityResponse::Answer {
                answers,
                additionals,
            } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code: ResponseCode::NoError,
                    answers: &answers,
                    authorities: &[],
                    additionals: &additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::Negative {
                response_code, soa, ..
            } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code,
                    answers: &[],
                    authorities: &[],
                    additionals: &[],
                    soa: Some(&soa),
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::Referral {
                authorities,
                additionals,
            } => {
                let sections = Sections {
                    class: ResponseClass::Referral,
                    response_code: ResponseCode::NoError,
                    answers: &[],
                    authorities: &authorities,
                    additionals: &additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::Overlay {
                answers,
                additionals,
            } => {
                let sections = Sections {
                    class: ResponseClass::Recursive,
                    response_code: ResponseCode::NoError,
                    answers: &answers,
                    authorities: &[],
                    additionals: &additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::External(lookup) => {
                // native/forward map an empty or negative lookup to Err
                // (NameExists / NoRecordsFound), so an Ok External here is a
                // positive answer.
                let view = ExternalView::from(&lookup);
                let (answers, authorities, additionals) = view.parts();
                let sections = Sections {
                    class: ResponseClass::Recursive,
                    response_code: ResponseCode::NoError,
                    answers,
                    authorities,
                    additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
        }
    }

    /// Emit one response from borrowed sections. The response message and the
    /// XDP payload are built from the same slices, so a cache hit and a miss
    /// cannot disagree.
    async fn emit<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let (tail_start, offset) = self.rotation.turn(sections.answers);
        let answer_count = sections.answers.len();
        // A negative is the only variant that carries an SOA.
        let negative = sections.soa.is_some();
        let edns = response_edns(request);
        let metadata = response_metadata(request, sections.response_code, sections.class);

        let resp_bytes = if self.xdp_enabled {
            if negative {
                // Only NXDOMAIN/NODATA are cacheable negatives; a negative
                // variant carrying any other code must stay out of the cache.
                if matches!(
                    sections.response_code,
                    ResponseCode::NoError | ResponseCode::NXDomain
                ) {
                    xdp_error_payload(
                        request,
                        sections.response_code,
                        sections.class,
                        sections.soa,
                    )
                } else {
                    None
                }
            } else {
                serialize_for_xdp(request, |probe| {
                    MessageResponseBuilder::from_message_request(request)
                        .build(
                            metadata,
                            rotated(sections.answers, tail_start, offset),
                            sections.authorities,
                            sections.soa,
                            sections.additionals,
                        )
                        .destructive_emit(probe)
                        .is_ok()
                })
            }
        } else {
            None
        };

        let min_ttl = if self.xdp_enabled && !negative {
            min_ttl_from_sections(sections)
        } else {
            None
        };

        let send_builder = response_builder(request, edns.as_ref());
        let response = send_builder.build(
            metadata,
            rotated(sections.answers, tail_start, offset),
            sections.authorities,
            sections.soa,
            sections.additionals,
        );

        match response_handle.send_response(response).await {
            Ok(info) => {
                if negative {
                    log_negative(ctx, sections.response_code);
                } else {
                    tracing::info!(
                        request_id = ctx.request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        authority = ctx.authority_name(),
                        answers = answer_count,
                        duration_ms = ctx.start.elapsed().as_millis() as u64,
                        response_code = ?sections.response_code,
                        "query resolved"
                    );
                }

                let outcome = if negative {
                    let mut outcome = RequestOutcome::authority_error(
                        sections.response_code,
                        ctx.authority_owned(),
                    );
                    outcome.negative = true;
                    outcome.response_bytes = resp_bytes;
                    outcome
                } else {
                    RequestOutcome::success(
                        ctx.authority_owned(),
                        answer_count,
                        resp_bytes,
                        min_ttl,
                    )
                };
                (info, outcome)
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
                        self.error_class(),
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
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let response_code = response_code_for_lookup_error(error);
        let negative_cacheable = matches!(
            response_code,
            ResponseCode::NoError | ResponseCode::NXDomain
        );
        let class = if ctx.authoritative {
            ResponseClass::Authoritative
        } else {
            self.error_class()
        };
        let soa = carried_soa(error);
        let resp_bytes = if self.xdp_enabled && negative_cacheable {
            xdp_error_payload(request, response_code, class, soa.as_ref())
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
            log_negative(ctx, response_code);
        }

        let mut outcome = RequestOutcome::authority_error(response_code, ctx.authority_owned());
        outcome.negative = negative_cacheable;
        outcome.response_bytes = resp_bytes;
        (
            send_error(request, response_handle, response_code, class, soa.as_ref()).await,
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
            send_error(
                request,
                response_handle,
                ResponseCode::Refused,
                self.error_class(),
                None,
            )
            .await,
            RequestOutcome::error(ResponseCode::Refused),
        )
    }

    /// Report an error outcome and send the bare error response, with the
    /// response class chosen by the caller: an ACL refusal answers with neither
    /// AA nor RA, while every other early error keeps the recursive pair.
    // Clippy counts `self`, so this shape is above the default threshold; the
    // extra boolean-like argument is the class, which callers must choose.
    #[allow(clippy::too_many_arguments)]
    async fn finish_with_class_error<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        response_code: ResponseCode,
        class: ResponseClass,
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
        send_error(request, response_handle, response_code, class, None).await
    }

    /// The per-denial line. Denials are expected traffic, so this stays at
    /// DEBUG: the cumulative counters in [`Acl::status`] carry the volume. The
    /// same facts go onto the request span, which is the only trace a denied
    /// request produces: it returns before the resolve span exists.
    fn log_acl_denial(&self, request: &Request, action: &'static str, span: &tracing::Span) {
        let request_id = request.metadata.id;
        span.record("dns.acl.action", tracing::field::display(action));
        if let Ok(info) = request.request_info() {
            record_query_fields(span, &info);
            tracing::debug!(
                request_id,
                action,
                client = %info.src,
                protocol = ?info.protocol,
                query = %info.query.name(),
                qtype = ?info.query.query_type(),
                "request denied by ACL"
            );
        } else {
            // Nothing parsed, so the span keeps the transport and client only.
            record_client_fields(span, request);
            tracing::debug!(
                request_id,
                action,
                client = %request.src(),
                protocol = ?request.protocol(),
                "request denied by ACL"
            );
        }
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

/// The refusal for a parsed query the handler cannot serve: only IN-class data
/// exists here, and zone transfers are not implemented. Both are refused after
/// middleware but before the authority chain, which would otherwise answer them
/// with IN records or a NODATA.
fn unsupported_query(request_info: &RequestInfo<'_>) -> Option<(ResponseCode, &'static str)> {
    let query = &request_info.query;
    if query.query_class() != DNSClass::IN {
        return Some((ResponseCode::Refused, "unsupported query class"));
    }
    if matches!(query.query_type(), RecordType::AXFR | RecordType::IXFR) {
        return Some((ResponseCode::Refused, "zone transfer"));
    }
    None
}

#[async_trait]
impl RequestHandler for DoggyDnsHandler {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        self.dispatch(request, response_handle, true).await
    }
}

impl DoggyDnsHandler {
    /// One request through the pipeline without the client policy.
    ///
    /// This is the internal admin path: `flush_cache`'s refresh builds a
    /// synthetic request from loopback and would otherwise be refused (or
    /// dropped) by a deny-by-default listener, and would count as a client
    /// denial. Middleware, the authority chain, emit and the XDP payload all
    /// still run, so a refresh is a real resolution — only the ACL is skipped.
    pub(crate) async fn handle_request_internal<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        self.dispatch(request, response_handle, false).await
    }

    /// The request pipeline. `enforce_acl` is false only for the in-process
    /// admin path, which is not client traffic.
    async fn dispatch<R: ResponseHandler>(
        &self,
        request: &Request,
        mut response_handle: R,
        enforce_acl: bool,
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
            "dns.acl.action" = tracing::field::Empty,
            "dns.response.code" = tracing::field::Empty,
            "dns.authority" = tracing::field::Empty,
            "dns.answers.count" = tracing::field::Empty,
            "dns.duration_ms" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let span_for_body = span.clone();

        async move {
            // The client policy is the outermost gate: a denied request is
            // answered (or dropped) before anything else looks at it, so an
            // unsupported opcode cannot get a NOTIMP that tells the denied
            // client the server is listening. The in-process admin path skips
            // it: refresh traffic does not come from a client.
            if enforce_acl {
                match self.acl.check(request.src().ip()) {
                    AclDecision::Allow => {}
                    AclDecision::Refuse => {
                        self.log_acl_denial(request, "refuse", &span_for_body);
                        return self
                            .finish_with_class_error(
                                request,
                                &mut response_handle,
                                ResponseCode::Refused,
                                ResponseClass::NoFlags,
                                0,
                                start,
                                &span_for_body,
                            )
                            .await;
                    }
                    AclDecision::Drop => {
                        self.log_acl_denial(request, "drop", &span_for_body);
                        self.finish(
                            request,
                            start,
                            &span_for_body,
                            &RequestOutcome::error(ResponseCode::Refused),
                            0,
                        );
                        let metadata = response_metadata(
                            request,
                            ResponseCode::Refused,
                            ResponseClass::NoFlags,
                        );
                        return ResponseInfo::from(Header {
                            metadata,
                            counts: HeaderCounts::default(),
                        });
                    }
                }
            }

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
                    .finish_with_class_error(
                        request,
                        &mut response_handle,
                        response_code,
                        self.error_class(),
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
                        .finish_with_class_error(
                            request,
                            &mut response_handle,
                            ResponseCode::Refused,
                            self.error_class(),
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
                        .finish_with_class_error(
                            request,
                            &mut response_handle,
                            ResponseCode::FormErr,
                            self.error_class(),
                            middleware_count,
                            start,
                            &span_for_body,
                        )
                        .await;
                }
            };

            record_query_fields(&span_for_body, &request_info);

            // Only IN-class data exists here, and zone transfers are not
            // implemented. Both are refused after middleware but before the
            // chain, so no authority can answer them with IN records or NODATA.
            if let Some((response_code, reason)) = unsupported_query(&request_info) {
                tracing::warn!(
                    request_id,
                    reason,
                    query = %request_info.query.name(),
                    qtype = %request_info.query.query_type(),
                    qclass = ?request_info.query.query_class(),
                    client = %request_info.src,
                    protocol = ?request_info.protocol,
                    "request refused after middleware"
                );
                return self
                    .finish_with_class_error(
                        request,
                        &mut response_handle,
                        response_code,
                        self.error_class(),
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
                "dns.answers.count" = tracing::field::Empty,
            );
            let resolve_result = self
                .authority_chain
                .resolve(query_name, query_type, Some(&request_info))
                .instrument(resolve_span.clone())
                .await;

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
                authoritative: resolve_result.authoritative,
                start,
            };

            let (response_info, outcome) = match resolve_result.outcome {
                LookupControlFlow::Continue(Ok(response))
                | LookupControlFlow::Break(Ok(response)) => {
                    self.send_response(request, &mut response_handle, response, &ctx)
                        .await
                }
                LookupControlFlow::Continue(Err(e)) | LookupControlFlow::Break(Err(e)) => {
                    self.send_lookup_error(request, &mut response_handle, &e, &ctx)
                        .await
                }
                LookupControlFlow::Skip => {
                    self.send_unhandled(request, &mut response_handle, &ctx)
                        .await
                }
            };

            resolve_span.record(
                "dns.answers.count",
                tracing::field::display(outcome.answers),
            );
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

/// The client identity a denial records when the query does not parse. A denial
/// of a parseable request gets the same fields, plus the question, from
/// `record_query_fields`.
fn record_client_fields(span: &tracing::Span, request: &Request) {
    let src = request.src();
    span.record("client.address", tracing::field::display(src.ip()));
    span.record("client.port", src.port());
    span.record(
        "network.protocol.name",
        tracing::field::display(protocol_name(request.protocol())),
    );
}

/// The debug line every negative response shares, whether it came back as a
/// plugin-level `Negative` or as a `LookupError`.
fn log_negative(ctx: &QueryContext<'_>, response_code: ResponseCode) {
    tracing::debug!(
        request_id = ctx.request_id,
        query = %ctx.query,
        qtype = ?ctx.qtype,
        authority = ctx.authority_name(),
        response_code = ?response_code,
        "authority returned negative response"
    );
}

fn record_outcome(span: &tracing::Span, outcome: &RequestOutcome, duration_ms: u64) {
    let code = response_code_name(outcome.response_code);
    span.record("dns.response.code", tracing::field::display(code));
    span.record("dns.duration_ms", duration_ms);
    span.record(
        "dns.authority",
        tracing::field::display(outcome.authority.as_deref().unwrap_or("none")),
    );
    span.record(
        "dns.answers.count",
        tracing::field::display(outcome.answers),
    );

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

/// Borrowed view of a native/forward lookup. `Resolved` and `Response` stay
/// borrowed; the record-set shapes materialize because they are not contiguous.
enum ExternalView<'a> {
    Lookup(&'a Lookup),
    Message(&'a Message),
    Owned {
        answers: Vec<Record>,
        additionals: Vec<Record>,
    },
    Empty,
}

impl<'a> ExternalView<'a> {
    fn from(lookup: &'a AuthLookup) -> Self {
        match lookup {
            AuthLookup::Resolved(lookup) => Self::Lookup(lookup),
            AuthLookup::Response(message) => Self::Message(message),
            AuthLookup::Records {
                answers,
                additionals,
            } => Self::Owned {
                answers: answers.iter().cloned().collect(),
                additionals: additionals
                    .as_ref()
                    .map(|records| records.iter().cloned().collect())
                    .unwrap_or_default(),
            },
            _ => Self::Empty,
        }
    }

    fn parts(&self) -> (&[Record], &[Record], &[Record]) {
        match self {
            Self::Lookup(lookup) => (lookup.answers(), lookup.authorities(), lookup.additionals()),
            Self::Message(message) => {
                (&message.answers, &message.authorities, &message.additionals)
            }
            Self::Owned {
                answers,
                additionals,
            } => (answers, &[], additionals),
            Self::Empty => (&[], &[], &[]),
        }
    }
}

fn min_ttl_from_sections(sections: &Sections<'_>) -> Option<u32> {
    sections
        .answers
        .iter()
        .chain(sections.authorities)
        .chain(sections.additionals)
        .map(|record| record.ttl)
        .min()
}

/// The SOA a `NoRecordsFound` negative carried, if any. The authority already
/// clamped it to its own `max_ttl`.
///
/// `NoRecords::soa` is a typed `Record<SOA>`, while the response builder takes
/// an untyped `Record<RData>`, so this rebuilds the record header around the
/// same rdata instead of borrowing it.
fn carried_soa(error: &LookupError) -> Option<Record> {
    match error {
        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))) => no_records
            .soa
            .as_ref()
            .map(|soa| Record::from_rdata(soa.name.clone(), soa.ttl, RData::SOA(soa.data.clone()))),
        _ => None,
    }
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
/// authority's class: an authoritative zone sets AA and clears RA, a recursive
/// backend does the opposite, and a referral sets neither.
fn response_metadata(
    request: &Request,
    response_code: ResponseCode,
    class: ResponseClass,
) -> Metadata {
    let mut metadata = Metadata::response_from_request(&request.metadata);
    metadata.message_type = MessageType::Response;
    metadata.response_code = response_code;
    let (authoritative, recursion_available) = match class {
        ResponseClass::Authoritative => (true, false),
        ResponseClass::Recursive => (false, true),
        ResponseClass::Referral | ResponseClass::NoFlags => (false, false),
    };
    metadata.authoritative = authoritative;
    metadata.recursion_available = recursion_available;
    metadata
}

async fn send_error<R: ResponseHandler>(
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
) -> ResponseInfo {
    let edns = response_edns(request);
    let builder = response_builder(request, edns.as_ref());
    let response = builder.build(
        response_metadata(request, response_code, class),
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
                metadata: response_metadata(request, ResponseCode::ServFail, class),
                counts: HeaderCounts::default(),
            }
            .into()
        }
    }
}
