//! Response construction and emission: authority result → sections → wire
//! message, plus the XDP payload built from the same sections.

use super::rotation::rotated;
use super::security::rrl_category;
use super::xdp_payload::{serialize_for_xdp, xdp_error_payload};
use super::{DoggyDnsHandler, QueryContext, ResponseClass, Sections};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::{RequestOutcome, RrlAction, RrlCategory};
use hickory_proto::op::{Edns, Header, HeaderCounts, Message, MessageType, Metadata, ResponseCode};
use hickory_proto::rr::{RData, Record};
use hickory_server::net::xfer::Protocol;
use hickory_server::net::{DnsError, NetError};
use hickory_server::resolver::lookup::Lookup;
use hickory_server::server::{Request, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{AuthLookup, LookupError, MessageResponseBuilder};
use tokio::time::Instant;

impl DoggyDnsHandler {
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
            AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                soa,
            } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code,
                    answers: &answers,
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
        // The category is computed once and kept on the outcome even when no
        // verdict is returned: the XDP cache stamps it so a later `set_rrl` can
        // charge kernel hits written before it was enabled.
        let category = rrl_category(sections);
        let limited = self.check_udp(request, ctx.client_traffic, sections, category);
        if let Some(limited) = limited.filter(|limited| !limited.log_only) {
            return match limited.action {
                RrlAction::Truncate => {
                    self.emit_truncated(request, response_handle, sections, ctx, limited)
                        .await
                }
                RrlAction::Drop => self.emit_dropped(request, sections, ctx, limited),
            };
        }

        let (tail_start, offset) = self.rotation.turn(sections.answers);
        let answer_count = sections.answers.len();
        // A negative is the only variant that carries an SOA.
        let negative = sections.soa.is_some();
        let edns = response_edns(request);
        let metadata = response_metadata(request, sections.response_code, sections.class);

        let resp_bytes = if self.xdp_enabled
            && matches!(
                sections.response_code,
                ResponseCode::NoError | ResponseCode::NXDomain
            ) {
            serialize_for_xdp(request, |probe, edns| {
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
            })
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
                    log_negative(ctx, self.views.name(ctx.view), sections.response_code);
                } else {
                    tracing::info!(
                        request_id = ctx.request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        authority = ctx.authority_name(),
                        view = self.views.name(ctx.view),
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
                    outcome
                } else {
                    RequestOutcome::success(
                        ctx.authority_owned(),
                        answer_count,
                        resp_bytes,
                        min_ttl,
                    )
                };
                // A `log_only` verdict is the only one that reaches here: an
                // enforcing verdict returned above. Keep it for metrics so the
                // operator can tune the rates before switching to enforcement.
                outcome.rrl = limited;
                outcome.xdp_rrl_category = Some(category);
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
                self.send_failed(request, response_handle, ctx).await
            }
        }
    }

    pub(super) async fn send_failed<R: ResponseHandler>(
        &self,
        request: &Request,
        handle: &mut R,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let code = ResponseCode::ServFail;
        let class = self.error_class();
        // The original datagram may already have left. Report failure locally
        // without sending a second response outside its RRL reservation.
        let info = if ctx.client_traffic && request.protocol() == Protocol::Udp {
            Header {
                metadata: response_metadata(request, code, class),
                counts: HeaderCounts::default(),
            }
            .into()
        } else {
            send_error(request, handle, code, class, None).await
        };
        (
            info,
            RequestOutcome::authority_error(code, ctx.authority_owned()),
        )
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
            answers: &[],
            authorities: &[],
            additionals: &[],
            soa: soa.as_ref(),
        };
        let category = rrl_category(&sections);
        let limited = self.check_udp(request, ctx.client_traffic, &sections, category);
        if let Some(limited) = limited.filter(|limited| !limited.log_only) {
            return match limited.action {
                RrlAction::Truncate => {
                    self.emit_truncated(request, response_handle, &sections, ctx, limited)
                        .await
                }
                RrlAction::Drop => self.emit_dropped(request, &sections, ctx, limited),
            };
        }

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
            log_negative(ctx, self.views.name(ctx.view), response_code);
        }

        let mut outcome = RequestOutcome::authority_error(response_code, ctx.authority_owned());
        outcome.negative = negative_cacheable;
        outcome.response_bytes = resp_bytes;
        // A `log_only` verdict is the only one that reaches here: an enforcing
        // verdict returned above. Keep it for metrics.
        outcome.rrl = limited;
        outcome.xdp_rrl_category = Some(category);
        (
            send_error(request, response_handle, response_code, class, soa.as_ref()).await,
            outcome,
        )
    }

    /// Send `REFUSED` for a query no authority in the chain claimed. There is no
    /// answering authority to name and nothing authoritative to cache, so the log
    /// and the response leave both out.
    pub(super) async fn send_unhandled<R: ResponseHandler>(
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
        // A REFUSED reply is never cached; the outcome still carries the view
        // from the single stamp in `dispatch`.
        self.bare_error(
            request,
            response_handle,
            ResponseCode::Refused,
            self.error_class(),
            ctx.client_traffic,
        )
        .await
    }

    fn check_udp(
        &self,
        request: &Request,
        client: bool,
        sections: &Sections<'_>,
        category: RrlCategory,
    ) -> Option<doggy_dns_plugin::RrlLimited> {
        if !client || request.protocol() != Protocol::Udp {
            return None;
        }
        self.rrl.limit_sized(request.src().ip(), category, || {
            candidate_size(request, sections)
        })
    }

    async fn bare_error<R: ResponseHandler>(
        &self,
        request: &Request,
        handle: &mut R,
        response_code: ResponseCode,
        class: ResponseClass,
        client: bool,
    ) -> (ResponseInfo, RequestOutcome) {
        let mut outcome = RequestOutcome::error(response_code);
        if client && request.protocol() == Protocol::Udp {
            outcome.rrl = self
                .rrl
                .limit_sized(request.src().ip(), RrlCategory::Error, || {
                    u16::try_from(empty_response_size(request)).unwrap_or(u16::MAX)
                });
        }
        let info = if outcome.rrl.is_some_and(|limit| !limit.log_only) {
            Header {
                metadata: response_metadata(request, response_code, class),
                counts: HeaderCounts::default(),
            }
            .into()
        } else {
            send_error(request, handle, response_code, class, None).await
        };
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

fn candidate_size(request: &Request, sections: &Sections<'_>) -> u16 {
    if sections.authorities.is_empty() && sections.soa.is_none() && sections.additionals.is_empty()
    {
        let base = empty_response_size(request);
        if sections.answers.is_empty() {
            return u16::try_from(base).unwrap_or(u16::MAX);
        }
        // Hickory seeds compression with the entire question including QTYPE
        // and QCLASS. A shorter first owner cannot match that byte string.
        if let [rr] = sections.answers {
            let owner = rr.name.len() + usize::from(!rr.name.is_root());
            if request.queries.as_bytes().len() > owner {
                let data = match rr.data {
                    RData::A(_) => Some(4),
                    RData::AAAA(_) => Some(16),
                    _ => None,
                };
                if let Some(data) = data {
                    return u16::try_from(base + owner + 10 + data).unwrap_or(u16::MAX);
                }
            }
        }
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
        let edns = response_edns(request);
        let result = response_builder(request, edns.as_ref())
            .build(
                response_metadata(request, sections.response_code, sections.class),
                sections.answers.iter(),
                sections.authorities,
                sections.soa,
                sections.additionals,
            )
            .destructive_emit(&mut encoder);
        let size = if result.is_err() {
            u16::MAX
        } else {
            u16::try_from(bytes.len()).unwrap_or(u16::MAX)
        };
        if bytes.capacity() <= 4096 {
            slot.set(bytes);
        }
        size
    })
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

pub(super) async fn send_error<R: ResponseHandler>(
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
