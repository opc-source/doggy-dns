//! Response construction and emission: authority result → sections → wire
//! message, plus the XDP payload built from the same sections.

use super::rotation::rotated;
use super::security::rrl_category;
use super::xdp_payload::{
    XdpProbe, max_message_size, probe_for_xdp_with_shape, serialize_for_xdp_with_shape,
    xdp_error_payload, xdp_error_probe,
};
use super::{DoggyDnsHandler, QueryContext, Records, ResponseClass, Sections};
use doggy_dns_basic::CompiledRrl;
use doggy_dns_plugin::response::{AuthorityResponse, resolve_weighted};
use doggy_dns_plugin::{RequestOutcome, RrlAction, RrlCategory, RrlLimited};
use doggy_dns_plugin::{XdpAdmission, XdpCacheShape, xdp_cache_admission};
use hickory_proto::op::{Edns, Header, HeaderCounts, Message, MessageType, Metadata, ResponseCode};
use hickory_proto::rr::{RData, Record};
use hickory_server::net::xfer::Protocol;
use hickory_server::net::{DnsError, NetError};
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{AuthLookup, LookupError, MessageResponseBuilder};
use std::sync::Arc;
use tokio::time::Instant;

/// Everything both response paths decide before RRL: cache admission, the
/// policy snapshot and whether the byte budget needs an early size probe.
struct GatePlan {
    category: RrlCategory,
    xdp_admission: Option<XdpAdmission>,
    xdp_shape: Option<XdpCacheShape>,
    rrl_policy: Option<Arc<CompiledRrl>>,
    cheap_size: Option<u16>,
    probe_early: bool,
}

/// The shared probe → RRL gate result, or the enforcing verdict's reply.
struct GatedResponse {
    edns: Option<Edns>,
    plan: GatePlan,
    early_probe: Option<XdpProbe>,
    limited: Option<RrlLimited>,
}

impl DoggyDnsHandler {
    fn gate_plan(
        &self,
        request: &Request,
        sections: &Sections<'_>,
        xdp_cacheable: bool,
        xdp_bypass: bool,
    ) -> GatePlan {
        let xdp_admission = if xdp_bypass {
            Some(XdpAdmission::Rejected)
        } else {
            xdp_cacheable.then(|| {
                xdp_cache_admission(request).map_or(XdpAdmission::Rejected, XdpAdmission::Admitted)
            })
        };
        let xdp_shape = xdp_admission
            .and_then(XdpAdmission::admitted)
            .map(|admission| admission.shape);
        // One snapshot covers the size probe and the charge; a concurrent
        // `set_rrl` applies to later replies rather than midway through this one.
        let rrl_policy = self.rrl.policy_snapshot();
        let (cheap_size, probe_early) =
            self.reply_probe(request, sections, xdp_shape, rrl_policy.as_deref());
        GatePlan {
            category: rrl_category(sections),
            xdp_admission,
            xdp_shape,
            rrl_policy,
            cheap_size,
            probe_early,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn gate<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
        plan: &GatePlan,
        early_size: Option<u16>,
        edns: Option<&Edns>,
    ) -> Result<Option<RrlLimited>, (ResponseInfo, RequestOutcome)> {
        let size_hint = plan.cheap_size.or(early_size);
        self.rrl_gate(
            request,
            response_handle,
            sections,
            ctx,
            plan.category,
            size_hint,
            edns,
            plan.rrl_policy.as_deref(),
        )
        .await
    }

    /// Run the shared early-probe and RRL gate sequence for one response, over
    /// either the normal or the lookup-error probe. Returns the enforcing
    /// verdict's reply unchanged, or the gate state the caller finishes with.
    #[allow(clippy::too_many_arguments)]
    async fn gate_response<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
        xdp_cacheable: bool,
        bypass_xdp: bool,
        probe: impl FnOnce(XdpCacheShape, Option<&Edns>) -> Option<XdpProbe>,
    ) -> Result<GatedResponse, (ResponseInfo, RequestOutcome)> {
        let edns = response_edns(request);
        let plan = self.gate_plan(request, sections, xdp_cacheable, bypass_xdp);
        let early_probe = if plan.probe_early {
            plan.xdp_shape.and_then(|shape| probe(shape, edns.as_ref()))
        } else {
            None
        };
        let early_size = early_probe.as_ref().map(|probe| probe.size);
        match self
            .gate(
                request,
                response_handle,
                sections,
                ctx,
                &plan,
                early_size,
                edns.as_ref(),
            )
            .await
        {
            Ok(limited) => Ok(GatedResponse {
                edns,
                plan,
                early_probe,
                limited,
            }),
            Err(response) => Err(response),
        }
    }

    /// Send one plugin-level response: positive, negative, referral, overlay or an
    /// external (native/forward) lookup.
    pub(super) async fn send_response<R: ResponseHandler>(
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
                    answers: Records::borrowed(&answers),
                    authorities: Records::empty(),
                    additionals: Records::borrowed(&additionals),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
            AuthorityResponse::Negative {
                response_code, soa, ..
            } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code,
                    answers: Records::empty(),
                    authorities: Records::empty(),
                    additionals: Records::empty(),
                    soa: Some(&soa),
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
            AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                soa,
            } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code,
                    answers: Records::borrowed(&answers),
                    authorities: Records::empty(),
                    additionals: Records::empty(),
                    soa: Some(&soa),
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
            AuthorityResponse::Referral {
                authorities,
                additionals,
            } => {
                let sections = Sections {
                    class: ResponseClass::Referral,
                    response_code: ResponseCode::NoError,
                    answers: Records::empty(),
                    authorities: Records::borrowed(&authorities),
                    additionals: Records::borrowed(&additionals),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
            AuthorityResponse::Overlay {
                answers,
                additionals,
            } => {
                let sections = Sections {
                    class: ResponseClass::Recursive,
                    response_code: ResponseCode::NoError,
                    answers: Records::borrowed(&answers),
                    authorities: Records::empty(),
                    additionals: Records::borrowed(&additionals),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
            AuthorityResponse::Weighted {
                answers,
                additionals,
                start,
                weights,
                overlay,
            } => {
                let answers = resolve_weighted(&answers, start, &weights);
                let sections = Sections {
                    class: if overlay {
                        ResponseClass::Recursive
                    } else {
                        ResponseClass::Authoritative
                    },
                    response_code: ResponseCode::NoError,
                    answers: Records::borrowed(&answers),
                    authorities: Records::empty(),
                    additionals: Records::borrowed(&additionals),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, true)
                    .await
            }
            AuthorityResponse::External(lookup) => {
                // A resolver message keeps its own response code and sections;
                // native/forward turn an empty or negative lookup into Err
                // instead of an External. Truncation is decided for the client
                // when the response is encoded, not inherited from upstream.
                let view = ExternalView::from(&lookup);
                let response_code = view.response_code();
                let (answers, authorities, additionals) = view.parts();
                let sections = Sections {
                    class: ResponseClass::Recursive,
                    response_code,
                    answers,
                    authorities,
                    additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, false)
                    .await
            }
        }
    }

    /// Whether an RRL byte budget needs the encoded size before the response
    /// is built, and whether the XDP probe is the cheapest way to get it.
    fn reply_probe(
        &self,
        request: &Request,
        sections: &Sections<'_>,
        xdp_shape: Option<XdpCacheShape>,
        rrl_policy: Option<&CompiledRrl>,
    ) -> (Option<u16>, bool) {
        let bytes_budget =
            rrl_policy.is_some_and(|compiled| compiled.config().bytes_per_second > 0);
        let cheap_size = bytes_budget
            .then(|| cheap_candidate_size(request, sections))
            .flatten();
        let probe_early = bytes_budget && cheap_size.is_none() && xdp_shape.is_some();
        (cheap_size, probe_early)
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
        bypass_xdp: bool,
    ) -> (ResponseInfo, RequestOutcome) {
        // The category is computed once and kept on the outcome even when no
        // verdict is returned: the XDP cache stamps it so a later `set_rrl` can
        // charge kernel hits written before it was enabled.
        let metadata = response_metadata(request, sections.response_code, sections.class);
        let xdp_cacheable = self.xdp_enabled
            && !bypass_xdp
            && matches!(
                sections.response_code,
                ResponseCode::NoError | ResponseCode::NXDomain
            );
        let (tail_start, offset) = self.rotation.turn(sections.answers);
        let gated = match self
            .gate_response(
                request,
                response_handle,
                sections,
                ctx,
                xdp_cacheable,
                bypass_xdp,
                |shape, edns| {
                    probe_for_xdp_with_shape(request, shape, edns, true, |probe, edns| {
                        emit_built_response(
                            request, metadata, sections, tail_start, offset, probe, edns,
                        )
                    })
                },
            )
            .await
        {
            Ok(gated) => gated,
            Err(response) => return response,
        };
        let GatedResponse {
            edns,
            plan,
            early_probe,
            limited,
        } = gated;
        let xdp_probe = |shape, tail_start, offset| {
            serialize_for_xdp_with_shape(request, shape, edns.as_ref(), |probe, edns| {
                emit_built_response(request, metadata, sections, tail_start, offset, probe, edns)
            })
        };

        let answer_count = sections.answers.len();
        let negative = sections.soa.is_some()
            || sections.response_code == ResponseCode::NXDomain
            || (sections.response_code == ResponseCode::NoError
                && sections.answers.is_empty()
                && !sections.is_referral());

        let resp_bytes = if plan.probe_early {
            early_probe.and_then(|probe| probe.payload)
        } else {
            plan.xdp_shape
                .and_then(|shape| xdp_probe(shape, tail_start, offset))
        };

        let min_ttl = if plan.xdp_shape.is_some() && !negative {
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
                    log_negative(ctx, ctx.view_name, sections.response_code);
                } else {
                    tracing::info!(
                        request_id = ctx.request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        authority = ctx.authority_name(),
                        view = ctx.view_name,
                        answers = answer_count,
                        duration_ms = ctx.start.elapsed().as_millis() as u64,
                        response_code = ?sections.response_code,
                        "query resolved"
                    );
                }

                let mut outcome = if negative {
                    let mut outcome = RequestOutcome::authority_error(
                        sections.response_code,
                        ctx.authority_owned(),
                    );
                    outcome.answers = answer_count;
                    outcome.negative = true;
                    outcome.response_bytes = resp_bytes;
                    outcome.xdp_admission = plan.xdp_admission;
                    outcome
                } else {
                    let mut outcome = RequestOutcome::success(
                        ctx.authority_owned(),
                        answer_count,
                        resp_bytes,
                        min_ttl,
                    );
                    outcome.response_code = sections.response_code;
                    outcome.xdp_admission = plan.xdp_admission;
                    outcome
                };
                // A `log_only` verdict is the only one that reaches here: an
                // enforcing verdict returned above. Keep it for metrics so the
                // operator can tune the rates before switching to enforcement.
                outcome.rrl = limited;
                outcome.xdp_rrl_category = Some(plan.category);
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
                self.send_failed(request, response_handle, ctx, limited)
                    .await
            }
        }
    }

    pub(super) async fn send_failed<R: ResponseHandler>(
        &self,
        request: &Request,
        handle: &mut R,
        ctx: &QueryContext<'_>,
        limited: Option<RrlLimited>,
    ) -> (ResponseInfo, RequestOutcome) {
        let code = ResponseCode::ServFail;
        let class = self.error_class();
        // The original datagram may already have left. Never retry client UDP.
        let info = if ctx.client_traffic && request.protocol() == Protocol::Udp {
            local_info(request, code, class)
        } else {
            send_error(request, handle, code, class, None)
                .await
                .unwrap_or_else(|| local_info(request, code, class))
        };
        let mut outcome = RequestOutcome::authority_error(code, ctx.authority_owned());
        outcome.rrl = limited;
        (info, outcome)
    }

    /// Send the answer an authority could not produce. Only a negative one is
    /// worth caching, and only a SERVFAIL is worth a warning.
    pub(super) async fn send_lookup_error<R: ResponseHandler>(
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

        let sections = Sections {
            class,
            response_code,
            answers: Records::empty(),
            authorities: Records::empty(),
            additionals: Records::empty(),
            soa: soa.as_ref(),
        };
        let xdp_cacheable = self.xdp_enabled && negative_cacheable;
        let gated = match self
            .gate_response(
                request,
                response_handle,
                &sections,
                ctx,
                xdp_cacheable,
                false,
                |shape, edns| {
                    xdp_error_probe(request, shape, edns, response_code, class, soa.as_ref())
                },
            )
            .await
        {
            Ok(gated) => gated,
            Err(response) => return response,
        };
        let GatedResponse {
            edns,
            plan,
            early_probe,
            limited,
        } = gated;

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
        }
        let Some(info) =
            send_error(request, response_handle, response_code, class, soa.as_ref()).await
        else {
            let mut outcome =
                RequestOutcome::authority_error(ResponseCode::ServFail, ctx.authority_owned());
            outcome.rrl = limited;
            return (local_info(request, ResponseCode::ServFail, class), outcome);
        };
        if negative_cacheable {
            log_negative(ctx, ctx.view_name, response_code);
        }
        let resp_bytes = if plan.probe_early {
            early_probe.and_then(|probe| probe.payload)
        } else {
            plan.xdp_shape.and_then(|shape| {
                xdp_error_payload(
                    request,
                    shape,
                    edns.as_ref(),
                    response_code,
                    class,
                    soa.as_ref(),
                )
            })
        };

        let mut outcome = RequestOutcome::authority_error(response_code, ctx.authority_owned());
        outcome.negative = negative_cacheable;
        outcome.response_bytes = resp_bytes;
        outcome.xdp_admission = plan.xdp_admission;
        outcome.rrl = limited;
        outcome.xdp_rrl_category = Some(plan.category);
        (info, outcome)
    }

    /// Charge one client UDP reply against RRL and return an enforcing
    /// verdict's truncated or dropped response; a carried `Some` verdict is
    /// the `log_only` case that still sends normally.
    #[allow(clippy::too_many_arguments)]
    async fn rrl_gate<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
        category: RrlCategory,
        size_hint: Option<u16>,
        edns: Option<&Edns>,
        rrl_policy: Option<&CompiledRrl>,
    ) -> Result<Option<RrlLimited>, (ResponseInfo, RequestOutcome)> {
        let limited = self.check_udp_sized(
            request,
            ctx.client_traffic,
            sections,
            category,
            size_hint,
            edns,
            rrl_policy,
        );
        match limited.filter(|limited| !limited.log_only) {
            Some(limited) => Err(match limited.action {
                RrlAction::Truncate => {
                    self.emit_truncated(request, response_handle, sections, ctx, limited)
                        .await
                }
                RrlAction::Drop => self.emit_dropped(request, sections, ctx, limited),
            }),
            None => Ok(limited),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_udp_sized(
        &self,
        request: &Request,
        client: bool,
        sections: &Sections<'_>,
        category: RrlCategory,
        size_hint: Option<u16>,
        edns: Option<&Edns>,
        rrl_policy: Option<&CompiledRrl>,
    ) -> Option<RrlLimited> {
        if !client || request.protocol() != Protocol::Udp {
            return None;
        }
        let policy = rrl_policy?;
        self.rrl
            .limit_sized_with(policy, request.src().ip(), category, || {
                size_hint.unwrap_or_else(|| candidate_size(request, sections, edns))
            })
    }

    pub(super) async fn bare_error<R: ResponseHandler>(
        &self,
        request: &Request,
        handle: &mut R,
        response_code: ResponseCode,
        class: ResponseClass,
        client: bool,
    ) -> (ResponseInfo, RequestOutcome) {
        let limited = if client && request.protocol() == Protocol::Udp {
            self.rrl
                .limit_sized(request.src().ip(), RrlCategory::Error, || {
                    bare_error_size(request)
                })
        } else {
            None
        };
        let info = if limited.is_some_and(|limit| !limit.log_only) {
            local_info(request, response_code, class)
        } else {
            send_error(request, handle, response_code, class, None)
                .await
                .unwrap_or_else(|| local_info(request, ResponseCode::ServFail, class))
        };
        let mut outcome = RequestOutcome::error(info.response_code);
        outcome.rrl = limited;
        (info, outcome)
    }

    /// Report an error outcome and send the bare error response, with the
    /// response class chosen by the caller: an ACL refusal answers with neither
    /// AA nor RA, while every other early error keeps the recursive pair.
    // Clippy counts `self`, so this shape is above the default threshold; the
    // extra boolean-like argument is the class, which callers must choose.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_with_class_error<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        response_code: ResponseCode,
        class: ResponseClass,
        client: bool,
        started: usize,
        start: Instant,
        span: &tracing::Span,
    ) -> ResponseInfo {
        let (info, outcome) = self
            .bare_error(request, response_handle, response_code, class, client)
            .await;
        self.finish(request, start, span, &outcome, started);
        info
    }
}

// Hickory echoes the original question bytes. Our OPT carries no options.
fn empty_response_size(request: &Request) -> usize {
    12 + request.queries.as_bytes().len() + if request.edns.is_some() { 11 } else { 0 }
}

// A bare error that exceeds the client's wire limit falls back to hickory's
// 12-byte header-only SERVFAIL, the same size the encoder reports below.
fn bare_error_size(request: &Request) -> u16 {
    let size = empty_response_size(request);
    if size > usize::from(max_message_size(request.protocol(), request.edns.as_ref())) {
        12
    } else {
        u16::try_from(size).unwrap_or(u16::MAX)
    }
}

/// The O(1) size of the common shapes; `None` means the encoder must decide
/// (a SOA, authorities, additionals or a multi-record answer).
fn cheap_candidate_size(request: &Request, sections: &Sections<'_>) -> Option<u16> {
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

fn candidate_size(request: &Request, sections: &Sections<'_>, edns: Option<&Edns>) -> u16 {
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

pub(super) fn emit_built_response(
    request: &Request,
    metadata: Metadata,
    sections: &Sections<'_>,
    tail_start: usize,
    offset: usize,
    probe: &mut hickory_proto::serialize::binary::BinEncoder<'_>,
    edns: Option<&Edns>,
) -> bool {
    response_builder(request, edns)
        .build(
            metadata,
            rotated(sections.answers, tail_start, offset),
            sections.authorities,
            sections.soa,
            sections.additionals,
        )
        .destructive_emit(probe)
        .is_ok()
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

/// The debug line every negative response shares, whether it came back as a
/// plugin-level `Negative` or as a `LookupError`.
fn log_negative(ctx: &QueryContext<'_>, view: &str, response_code: ResponseCode) {
    tracing::debug!(
        request_id = ctx.request_id,
        query = %ctx.query,
        qtype = ?ctx.qtype,
        authority = ctx.authority_name(),
        view,
        response_code = ?response_code,
        "authority returned negative response"
    );
}

/// Borrowed view of a native/forward lookup. `Resolved` and `Response` stay
/// borrowed; the record-set shapes materialize because they are not contiguous.
enum ExternalView<'a> {
    Lookup(&'a Lookup),
    Message(&'a Message),
    Records {
        answers: Vec<&'a Record>,
        additionals: Vec<&'a Record>,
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
            } => Self::Records {
                answers: answers.iter().collect(),
                additionals: additionals
                    .as_ref()
                    .map(|records| records.iter().collect())
                    .unwrap_or_default(),
            },
            _ => Self::Empty,
        }
    }

    fn response_code(&self) -> ResponseCode {
        match self {
            Self::Message(message) => message.metadata.response_code,
            _ => ResponseCode::NoError,
        }
    }

    fn parts(&self) -> (Records<'_>, Records<'_>, Records<'_>) {
        match self {
            Self::Lookup(lookup) => (
                Records::borrowed(lookup.answers()),
                Records::borrowed(lookup.authorities()),
                Records::borrowed(lookup.additionals()),
            ),
            Self::Message(message) => (
                Records::borrowed(&message.answers),
                Records::borrowed(&message.authorities),
                Records::borrowed(&message.additionals),
            ),
            Self::Records {
                answers,
                additionals,
            } => (
                Records::refs(answers),
                Records::empty(),
                Records::refs(additionals),
            ),
            Self::Empty => (Records::empty(), Records::empty(), Records::empty()),
        }
    }
}

fn min_ttl_from_sections(sections: &Sections<'_>) -> Option<u32> {
    sections
        .answers
        .iter()
        .chain(sections.authorities.iter())
        .chain(sections.additionals.iter())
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
pub(super) fn response_edns(request: &Request) -> Option<Edns> {
    let request_edns = request.edns.as_ref()?;
    let mut edns = Edns::new();
    edns.set_version(0);
    edns.set_max_payload(request_edns.max_payload());
    edns.set_dnssec_ok(request_edns.flags().dnssec_ok);
    Some(edns)
}

/// A response builder carrying the echoed OPT record, if the request had one.
pub(super) fn response_builder<'a>(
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
pub(super) fn response_metadata(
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

fn local_info(request: &Request, code: ResponseCode, class: ResponseClass) -> ResponseInfo {
    Header {
        metadata: response_metadata(request, code, class),
        counts: HeaderCounts::default(),
    }
    .into()
}

async fn send_error<R: ResponseHandler>(
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
) -> Option<ResponseInfo> {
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
        Ok(info) => Some(info),
        Err(e) => {
            tracing::error!(
                response_code = ?response_code,
                error = %e,
                "failed to send error response"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::op::{Message, MessageType, OpCode, Query};
    use hickory_proto::rr::{Name, RecordType};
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
