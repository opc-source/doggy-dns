use hickory_proto::op::ResponseCode;
use hickory_server::server::Request;
use std::sync::Arc;

/// Result of middleware processing.
pub enum MiddlewareAction {
    /// Continue to the next middleware / authority chain.
    Continue,
    /// Short-circuit: skip remaining middleware and the authority chain.
    /// The handler answers the request with `Refused`; a middleware cannot
    /// send its own response through this hook.
    ShortCircuit,
}

/// The response shape a Response Rate Limiting bucket charges.
///
/// The categories are the amplification-relevant classes of an authoritative
/// answer. A recursive answer, an overlay answer and an early error are not
/// charged at all, so no variant exists for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RrlCategory {
    /// `NOERROR` with at least one answer record.
    Positive,
    /// `NOERROR` with no answer records (a NODATA verdict).
    Nodata,
    /// `NXDOMAIN`.
    NxDomain,
    /// A delegation referral (`AA=0`, `RA=0`, NS in the authority section).
    Referral,
}

impl RrlCategory {
    /// The lowercase spelling metrics and logs carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Nodata => "nodata",
            Self::NxDomain => "nxdomain",
            Self::Referral => "referral",
        }
    }
}

/// What the limiter does with one over-limit response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RrlAction {
    /// Send nothing.
    Drop,
    /// Send a truncated (`TC=1`) response with empty sections.
    Truncate,
}

impl RrlAction {
    /// The lowercase spelling metrics and logs carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::Truncate => "truncate",
        }
    }
}

/// One over-limit verdict from the limiter.
///
/// `action` is the action that would be taken; `log_only` says whether it was
/// actually applied. Metrics count every verdict, so a `log_only` deployment
/// still shows the traffic it would have suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RrlLimited {
    pub category: RrlCategory,
    pub action: RrlAction,
    pub log_only: bool,
}

/// Final outcome of a request, available to `after_request`.
///
/// This carries the response code, the authority that produced the answer and
/// the number of answer records. It is intentionally lightweight: metric
/// middleware must not inspect or serialize the DNS response itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestOutcome {
    /// Response code sent to the client.
    pub response_code: ResponseCode,
    /// Authority that handled the query, e.g. `native[0]` or
    /// `forward[0][8.8.8.8:53]`.
    ///
    /// Shared with the authority chain so recording it costs a refcount bump,
    /// not an allocation per query.
    pub authority: Option<Arc<str>>,
    /// Number of answer records in the response.
    pub answers: usize,
    /// Raw DNS response wire format. `None` when XDP cache is disabled.
    pub response_bytes: Option<Vec<u8>>,
    /// Minimum TTL across the answer, authority and additional RRs. `None` when
    /// XDP cache is disabled, the response is negative, or every section is
    /// empty. Authority and additionals count because a referral has no answer
    /// records but still expires.
    pub min_answer_ttl: Option<u32>,
    /// True when the authority returned a negative verdict (NXDOMAIN or
    /// NODATA). A NODATA is structurally a `NoError` with no answers, so the
    /// XDP cache needs this bit to flag the entry as negative.
    pub negative: bool,
    /// Set when the response was over a Response Rate Limiting bucket. `None`
    /// when RRL did not charge it (disabled, exempt, TCP, recursive, early
    /// error, or under the limit).
    pub rrl: Option<RrlLimited>,
    /// The bucket an XDP cache hit charges if the kernel RRL is enabled later.
    /// Stamped even when userspace RRL is off, so a runtime `set_rrl` covers
    /// entries written before it was switched on. `None` for shapes the
    /// limiter never charges.
    pub xdp_rrl_category: Option<RrlCategory>,
    /// The view the client selected, part of the XDP cache key (`0` for
    /// `default`). Two clients in different views must never share an entry, so
    /// the handler stamps this once on every outcome the authority chain
    /// produced. `0` for a response that never reached the chain (ACL refusal,
    /// `BADVERS`, `NOTIMP`, `FORMERR`, a middleware short-circuit, a parse
    /// error), and for an in-process path that named no view. An RRL-suppressed
    /// or RRL-truncated response does carry the selected view, though neither is
    /// ever cached: they have no response payload.
    pub xdp_view_id: u32,
}

impl RequestOutcome {
    /// Error outcome: no authority, no answers, no XDP data.
    pub fn error(response_code: ResponseCode) -> Self {
        Self {
            response_code,
            authority: None,
            answers: 0,
            response_bytes: None,
            min_answer_ttl: None,
            negative: false,
            rrl: None,
            xdp_rrl_category: None,
            xdp_view_id: 0,
        }
    }

    /// Error outcome attributed to a specific authority (e.g. ServFail from upstream).
    pub fn authority_error(response_code: ResponseCode, authority: Arc<str>) -> Self {
        Self {
            response_code,
            authority: Some(authority),
            answers: 0,
            response_bytes: None,
            min_answer_ttl: None,
            negative: false,
            rrl: None,
            xdp_rrl_category: None,
            xdp_view_id: 0,
        }
    }

    /// Successful resolution outcome.
    pub fn success(
        authority: Arc<str>,
        answers: usize,
        response_bytes: Option<Vec<u8>>,
        min_answer_ttl: Option<u32>,
    ) -> Self {
        Self {
            response_code: ResponseCode::NoError,
            authority: Some(authority),
            answers,
            response_bytes,
            min_answer_ttl,
            negative: false,
            rrl: None,
            xdp_rrl_category: None,
            xdp_view_id: 0,
        }
    }
}

/// Cross-cutting middleware plugin (logging, metrics, etc.).
/// Wraps request processing with before/after hooks.
pub trait Middleware: Send + Sync {
    /// Called before the authority chain processes the request.
    /// Return `ShortCircuit` to skip the authority chain.
    fn before_request(&self, request: &Request) -> MiddlewareAction;

    /// Called after the authority chain has processed the request.
    ///
    /// `outcome` carries the final response code, the authority that produced
    /// the answer, and the number of answer records.
    ///
    /// Only middlewares whose `before_request` ran receive this call, so a
    /// short-circuit never unbalances a counter incremented in `before_request`.
    fn after_request(&self, request: &Request, duration_ms: u64, outcome: &RequestOutcome);
}
