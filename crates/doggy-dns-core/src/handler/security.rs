//! Admission and response gates: the listener ACL and Response Rate Limiting.
//!
//! These are the two places where the handler refuses or reshapes a response
//! for policy reasons rather than resolution reasons. Keeping them together
//! leaves [`super::DoggyDnsHandler`] to the pipeline itself: admission, the
//! middleware chain and the authority call.

use super::response::{response_builder, response_edns, response_metadata, send_error};
use super::{
    DoggyDnsHandler, QueryContext, ResponseClass, ResponseInfo, Sections, record_client_fields,
    record_query_fields,
};
use doggy_dns_basic::acl::AclDecision;
use doggy_dns_plugin::{RequestOutcome, RrlCategory, RrlLimited};
use hickory_proto::op::{Header, HeaderCounts, ResponseCode};
use hickory_proto::rr::Record;
use hickory_server::server::{Request, ResponseHandler};
use tokio::time::Instant;

impl DoggyDnsHandler {
    /// Apply the listener ACL, returning the response to send when the client
    /// is refused or dropped and `None` when it may continue.
    ///
    /// `refuse` answers `REFUSED` with `AA=0`/`RA=0`; `drop` produces the same
    /// header the server uses for any suppressed reply, so nothing reaches the
    /// client. Both run before the opcode and EDNS checks.
    pub(super) async fn apply_acl<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        span: &tracing::Span,
        start: Instant,
    ) -> Option<ResponseInfo> {
        match self.acl.check(request.src().ip()) {
            AclDecision::Allow => None,
            AclDecision::Refuse => {
                self.log_acl_denial(request, "refuse", span);
                Some(
                    self.finish_with_class_error(
                        request,
                        response_handle,
                        ResponseCode::Refused,
                        ResponseClass::NoFlags,
                        0,
                        start,
                        span,
                    )
                    .await,
                )
            }
            AclDecision::Drop => {
                self.log_acl_denial(request, "drop", span);
                self.finish(
                    request,
                    start,
                    span,
                    &RequestOutcome::error(ResponseCode::Refused),
                    0,
                );
                let metadata =
                    response_metadata(request, ResponseCode::Refused, ResponseClass::NoFlags);
                Some(ResponseInfo::from(Header {
                    metadata,
                    counts: HeaderCounts::default(),
                }))
            }
        }
    }

    /// The per-denial line. Denials are expected traffic, so this stays at
    /// DEBUG: the cumulative counters in [`crate::security::Acl::status`] carry
    /// the volume. The same facts go onto the request span, which is the only
    /// trace a denied request produces: it returns before the resolve span
    /// exists.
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

    /// Send the `TC=1` response a `slip` policy elects. The original RCODE and
    /// AA/RA flags are kept and the OPT record is echoed, so a legitimate
    /// client retries over TCP while the spoofed victim gets no payload.
    pub(super) async fn emit_truncated<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
        limited: RrlLimited,
    ) -> (ResponseInfo, RequestOutcome) {
        let mut metadata = response_metadata(request, sections.response_code, sections.class);
        metadata.truncation = true;
        let edns = response_edns(request);
        let response = response_builder(request, edns.as_ref()).build(
            metadata,
            std::iter::empty::<&Record>(),
            &[],
            None,
            &[],
        );
        tracing::debug!(
            request_id = ctx.request_id,
            query = %ctx.query,
            qtype = ?ctx.qtype,
            category = limited.category.as_str(),
            "response truncated by rrl"
        );
        match response_handle.send_response(response).await {
            Ok(info) => (info, limited_outcome(sections, ctx, limited)),
            Err(e) => {
                tracing::error!(
                    request_id = ctx.request_id,
                    query = %ctx.query,
                    qtype = ?ctx.qtype,
                    error = %e,
                    "failed to send truncated response"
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

    /// Suppress one over-limit response. Nothing reaches the client; the
    /// returned header only reports the would-be response to the server's own
    /// accounting, the same shape an ACL `drop` uses.
    pub(super) fn emit_dropped(
        &self,
        request: &Request,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
        limited: RrlLimited,
    ) -> (ResponseInfo, RequestOutcome) {
        tracing::debug!(
            request_id = ctx.request_id,
            query = %ctx.query,
            qtype = ?ctx.qtype,
            category = limited.category.as_str(),
            "response dropped by rrl"
        );
        let metadata = response_metadata(request, sections.response_code, sections.class);
        (
            Header {
                metadata,
                counts: HeaderCounts::default(),
            }
            .into(),
            limited_outcome(sections, ctx, limited),
        )
    }
}

/// The RRL bucket a response charges, or `None` when RRL does not cover it.
///
/// Only an authoritative positive/negative and a referral are charged. A
/// recursive answer (native/forward, or an overlay positive), a `NoFlags` early
/// error and a response that never reached a handler are left alone.
pub(super) fn rrl_category(sections: &Sections<'_>) -> Option<RrlCategory> {
    match sections.class {
        ResponseClass::Authoritative => {
            if sections.soa.is_some() {
                match sections.response_code {
                    ResponseCode::NXDomain => Some(RrlCategory::NxDomain),
                    ResponseCode::NoError => Some(RrlCategory::Nodata),
                    _ => None,
                }
            } else if sections.answers.is_empty() {
                None
            } else {
                Some(RrlCategory::Positive)
            }
        }
        ResponseClass::Referral => Some(RrlCategory::Referral),
        ResponseClass::Recursive | ResponseClass::NoFlags => None,
    }
}

/// The outcome for a response RRL truncated or dropped. No bytes are produced,
/// so the XDP cache middleware cannot cache it.
fn limited_outcome(
    sections: &Sections<'_>,
    ctx: &QueryContext<'_>,
    limited: RrlLimited,
) -> RequestOutcome {
    // An authoritative response with an NXDOMAIN code, or a NoError with no
    // answers, is a negative even when a custom backend delivered it without
    // the zone SOA that `emit` normally keys on.
    let negative = matches!(sections.class, ResponseClass::Authoritative)
        && (sections.response_code == ResponseCode::NXDomain
            || (sections.response_code == ResponseCode::NoError && sections.answers.is_empty()));
    let mut outcome = if negative {
        let mut outcome =
            RequestOutcome::authority_error(sections.response_code, ctx.authority_owned());
        outcome.negative = true;
        outcome
    } else {
        RequestOutcome::success(ctx.authority_owned(), 0, None, None)
    };
    outcome.rrl = Some(limited);
    outcome.xdp_view_id = ctx.view;
    outcome
}
