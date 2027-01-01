//! Request pipeline: view → ACL → early refusals → middleware chain →
//! authority chain → RRL → response.
//!
//! The pieces around that spine live in their own submodules: `security` for
//! ACL admission and RRL, `response` for wire/XDP shaping, `rotation` for answer
//! order, `refresh` for the in-process resolution path.

mod explain;
mod refresh;
mod response;
mod response_size;
mod rotation;
mod security;
mod xdp_payload;

pub use explain::{
    ExplainAcl, ExplainCache, ExplainNacos, ExplainOutcome, ExplainQuery, ExplainResolution,
    ExplainResult, ExplainRoute, ExplainRouteDetail, ExplainSql,
};
pub use refresh::{Resolution, resolve_in_process};
pub use rotation::AnswerRotation;

use crate::security::{Acl, Rrl};
use async_trait::async_trait;
use doggy_dns_basic::acl::AclConfig;
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::naming::{protocol_name, response_code_name};
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_proto::op::{Edns, OpCode, ResponseCode};
use hickory_proto::rr::{DNSClass, LowerName, Record, RecordSet, RecordType, RrsetRecords};
use hickory_server::server::{Request, RequestHandler, RequestInfo, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions, LookupRecords};
use std::sync::Arc;
use tokio::time::Instant;
use tracing::Instrument;

// `doggy-dns-basic` and `doggy-dns-plugin` each define the reserved view id
// because neither depends on the other; this crate depends on both, so the
// invariant is a compile error instead of a comment.
const _: () =
    assert!(doggy_dns_basic::DEFAULT_VIEW_ID == doggy_dns_plugin::authority::DEFAULT_VIEW_ID);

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
    /// False only on the in-process admin path (`flush_cache` refresh and
    /// `explain_query(resolve = true)`), which must not be charged by RRL: it
    /// is the server's own resolution, not client traffic.
    client_traffic: bool,
    /// The view name resolved once at dispatch and reused by the resolve span
    /// and logs. The numeric id is stamped onto the outcome in `dispatch` for
    /// the XDP cache writer.
    view_name: &'a str,
    start: Instant,
}

impl QueryContext<'_> {
    /// The name the logs print; "none" when no handler claimed the query.
    fn authority_name(&self) -> &str {
        self.authority.map_or("none", |name| &**name)
    }
}

/// AA/RA class of one emitted response.
#[derive(Clone, Copy)]
pub(crate) enum ResponseClass {
    Authoritative,
    Recursive,
    /// AA=0, RA=0: an error that never reached a handler.
    NoFlags,
    Referral,
}

/// One response section, either a borrowed record slice or a borrowed lookup
/// section iterated in place so no per-query reference vector is allocated.
#[derive(Clone, Copy)]
pub(super) enum Records<'a> {
    Borrowed(&'a [Record]),
    /// A slice prefix followed by one selected record, used by weighted
    /// answers so selection borrows instead of rebuilding the record list.
    PrefixPlusOne(&'a [Record], &'a Record),
    Lookup {
        records: &'a LookupRecords,
        len: usize,
    },
}

impl<'a> Records<'a> {
    pub(super) fn empty() -> Self {
        Self::Borrowed(&[])
    }

    pub(super) fn borrowed(records: &'a [Record]) -> Self {
        Self::Borrowed(records)
    }

    pub(super) fn prefix_plus_one(prefix: &'a [Record], selected: &'a Record) -> Self {
        Self::PrefixPlusOne(prefix, selected)
    }

    pub(super) fn lookup(records: &'a LookupRecords, len: usize) -> Self {
        Self::Lookup { records, len }
    }

    pub(super) fn len(self) -> usize {
        match self {
            Self::Borrowed(records) => records.len(),
            Self::PrefixPlusOne(prefix, _) => prefix.len() + 1,
            Self::Lookup { len, .. } => len,
        }
    }

    pub(super) fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub(super) fn iter(self) -> RecordsIter<'a> {
        match self {
            Self::Borrowed(records) => RecordsIter::Borrowed(records.iter()),
            Self::PrefixPlusOne(prefix, selected) => RecordsIter::PrefixPlusOne {
                prefix: prefix.iter(),
                selected: Some(selected),
            },
            Self::Lookup { records, .. } => RecordsIter::Lookup(LookupIter::new(records)),
        }
    }
}

impl<'a> IntoIterator for Records<'a> {
    type Item = &'a Record;
    type IntoIter = RecordsIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(super) enum RecordsIter<'a> {
    Borrowed(std::slice::Iter<'a, Record>),
    PrefixPlusOne {
        prefix: std::slice::Iter<'a, Record>,
        selected: Option<&'a Record>,
    },
    Lookup(LookupIter<'a>),
}

impl<'a> Iterator for RecordsIter<'a> {
    type Item = &'a Record;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Borrowed(records) => records.next(),
            Self::PrefixPlusOne { prefix, selected } => prefix.next().or_else(|| selected.take()),
            Self::Lookup(records) => records.next(),
        }
    }
}

/// Iterates a borrowed lookup without hickory's `LookupRecords::iter()`, which
/// allocates a `Vec` on every call for `ManyRecords`. The set order matches
/// hickory's: its iterator pops the stored sets from the end.
pub(super) enum LookupIter<'a> {
    Empty,
    Slice(std::slice::Iter<'a, Record>),
    Sets {
        options: LookupOptions,
        sets: &'a [Arc<RecordSet>],
        next_from_end: usize,
        current: Option<RrsetRecords<'a>>,
    },
}

impl<'a> LookupIter<'a> {
    fn new(records: &'a LookupRecords) -> Self {
        match records {
            LookupRecords::Empty => Self::Empty,
            LookupRecords::Section(records) => Self::Slice(records.iter()),
            LookupRecords::Records {
                lookup_options,
                records,
            } => Self::Sets {
                options: *lookup_options,
                sets: std::slice::from_ref(records),
                next_from_end: 0,
                current: None,
            },
            LookupRecords::ManyRecords(lookup_options, sets) => Self::Sets {
                options: *lookup_options,
                sets: sets.as_slice(),
                next_from_end: 0,
                current: None,
            },
        }
    }
}

impl<'a> Iterator for LookupIter<'a> {
    type Item = &'a Record;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Slice(records) => records.next(),
            Self::Sets {
                options,
                sets,
                next_from_end,
                current,
            } => loop {
                if let Some(record) = current.as_mut().and_then(Iterator::next) {
                    return Some(record);
                }
                if *next_from_end >= sets.len() {
                    return None;
                }
                let index = sets.len() - 1 - *next_from_end;
                *next_from_end += 1;
                *current = Some(options.rrset_with_rrigs(&sets[index]));
            },
        }
    }
}

/// The sections and flags one response emits. `soa` goes into the authority
/// section through the builder's dedicated slot.
struct Sections<'a> {
    class: ResponseClass,
    response_code: ResponseCode,
    answers: Records<'a>,
    authorities: Records<'a>,
    additionals: Records<'a>,
    soa: Option<&'a Record>,
}

impl Sections<'_> {
    /// A referral marks the response class directly or is an empty-answer
    /// upstream message carrying NS records without an SOA (the External
    /// response shape).
    pub(super) fn is_referral(&self) -> bool {
        if matches!(self.class, ResponseClass::Referral) {
            return true;
        }
        if !self.answers.is_empty() {
            return false;
        }
        doggy_dns_plugin::response::authorities_form_referral(self.authorities.iter())
    }
}

pub struct DoggyDnsHandler {
    middlewares: Vec<Arc<dyn Middleware>>,
    authority_chain: Arc<AuthorityChain>,
    xdp_enabled: bool,
    acl: Arc<Acl>,
    rrl: Arc<Rrl>,
    rotation: AnswerRotation,
    recursion_available: bool,
    /// The client-region policy. An empty catalog selects `default` for every
    /// source, so a server without `[[views]]` keeps serving one dataset.
    views: Arc<ViewCatalog>,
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
            rrl: Rrl::disabled(),
            rotation,
            recursion_available,
            views: Arc::new(ViewCatalog::empty()),
        }
    }

    /// Install the process-wide view policy. The default constructors keep an
    /// empty catalog, so only a caller that read `[[views]]` opts in.
    pub fn with_views(mut self, views: Arc<ViewCatalog>) -> Self {
        self.views = views;
        self
    }

    /// The id of the view named `name`, or `None` when no such view exists.
    /// The admin resolution path (refresh and explain) resolves a name to an
    /// id once here, so an unknown name is visible to the caller instead of
    /// silently serving `default`.
    pub fn view_id(&self, name: &str) -> Option<u32> {
        self.views.id(name)
    }

    /// Install the process-wide RRL policy. The default constructors keep RRL
    /// disabled, so only a caller that read `[rrl]` opts in.
    pub fn with_rrl(mut self, rrl: Arc<Rrl>) -> Self {
        self.rrl = rrl;
        self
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
        if started == 0 && span.is_disabled() {
            return;
        }
        let duration_ms = start.elapsed().as_millis() as u64;
        record_outcome(span, outcome, duration_ms);
        for middleware in &self.middlewares[..started] {
            middleware.after_request(request, duration_ms, outcome);
        }
    }
}

/// The refusal for a request the handler cannot serve before middleware and
/// the authority chain: BADVERS for an EDNS version above 0 (checked first,
/// like hickory's Catalog), NOTIMP for a non-QUERY opcode, and REFUSED for a
/// TSIG-signed query because no key is configured to verify it.
fn early_refusal(request: &Request) -> Option<(ResponseCode, &'static str)> {
    if request.edns.as_ref().is_some_and(|edns| edns.version() > 0) {
        return Some((ResponseCode::BADVERS, "unsupported EDNS version"));
    }
    if request.metadata.op_code != OpCode::Query {
        return Some((ResponseCode::NotImp, "unsupported opcode"));
    }
    if request.signature.is_some()
        || request
            .additionals
            .iter()
            .any(|record| record.record_type() == RecordType::TSIG)
    {
        return Some((ResponseCode::Refused, "TSIG is not supported"));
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
        self.dispatch(request, response_handle, None).await
    }
}

/// Per-call context of the in-process admin path: `flush_cache` refresh and
/// explain's active resolution build a synthetic loopback request that would
/// otherwise be refused/dropped and counted by a deny-by-default listener.
/// Its presence bypasses the listener ACL and records the answering chain
/// entry; middleware, the authority chain, emit and the XDP payload all still
/// run, so an admin resolution is a real resolution.
#[derive(Clone, Copy)]
pub(crate) struct InternalCall<'a> {
    pub view_override: Option<u32>,
    pub observer: &'a refresh::ResolutionObserver,
}

impl DoggyDnsHandler {
    /// The request pipeline. `internal = None` is client traffic; `Some`
    /// bypasses the listener ACL because the in-process admin path is not a
    /// client request.
    async fn dispatch<R: ResponseHandler>(
        &self,
        request: &Request,
        mut response_handle: R,
        internal: Option<InternalCall<'_>>,
    ) -> ResponseInfo {
        let start = Instant::now();
        let request_id = request.metadata.id;
        let enforce_acl = internal.is_none();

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
            "dns.view" = tracing::field::Empty,
            "dns.response.code" = tracing::field::Empty,
            "dns.authority" = tracing::field::Empty,
            "dns.answers.count" = tracing::field::Empty,
            "dns.duration_ms" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let span_for_body = span.clone();

        async move {
            // The view is fixed once, here: the source address (or the admin
            // override) picks it before any gate looks at the request, so the
            // chain and every log line report the same view.
            let view = internal
                .and_then(|call| call.view_override)
                .unwrap_or_else(|| self.views.select(request.src().ip()));
            let view_name = self.views.name(view);
            span_for_body.record("dns.view", tracing::field::display(view_name));

            // The client policy is the outermost gate: a denied request is
            // answered (or dropped) before anything else looks at it, so an
            // unsupported opcode cannot get a NOTIMP that tells the denied
            // client the server is listening. The in-process admin path skips
            // it: admin traffic does not come from a client.
            if enforce_acl
                && let Some(info) = self
                    .apply_acl(request, &mut response_handle, &span_for_body, start)
                    .await
            {
                return info;
            }

            // Anything the handler cannot serve is refused before middleware
            // and the authority chain; the reason is logged with the request.
            if let Some((response_code, reason)) = early_refusal(request) {
                tracing::debug!(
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
                        enforce_acl,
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
                            enforce_acl,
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
                    tracing::debug!(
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
                            enforce_acl,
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
                tracing::debug!(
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
                        enforce_acl,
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
                "dns.view" = tracing::field::display(view_name),
                "dns.authority" = tracing::field::Empty,
                "dns.answers.count" = tracing::field::Empty,
            );
            let resolve_result = self
                .authority_chain
                .resolve(query_name, query_type, Some(&request_info), view)
                .instrument(resolve_span.clone())
                .await;

            if let Some(call) = internal {
                call.observer.record(resolve_result.handler_name.clone());
            }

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
                client_traffic: enforce_acl,
                view_name,
                start,
            };

            let (response_info, mut outcome) = match resolve_result.outcome {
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
                    tracing::info!(
                        request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        response_code = ?ResponseCode::Refused,
                        "no authority handled query"
                    );
                    self.bare_error(
                        request,
                        &mut response_handle,
                        ResponseCode::Refused,
                        self.error_class(),
                        ctx.client_traffic,
                    )
                    .await
                }
            };
            // Every chain outcome carries the client's view once, here, instead
            // of at each send path. Early refusals before the chain (ACL,
            // BADVERS, NOTIMP, FORMERR, short-circuit, parse error) return
            // above and keep `0`.
            outcome.xdp_view_id = view;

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
