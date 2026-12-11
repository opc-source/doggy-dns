//! Which requests the XDP cache may serve, shared by the userspace payload
//! writer and the cache-key builder.
//!
//! Only a plain request or one carrying a single clean OPT RR is admitted. A
//! clean OPT is version 0 with no options and no flags, so its echoed reply is
//! the same 11 bytes for every client; the kernel patches the requestor's
//! payload size from the live query. TSIG, extra additionals, EDNS options
//! (ECS, COOKIE, PADDING, ...), DO=1 and every non-zero EDNS version stay on
//! the userspace path: those replies are client- or version-specific, and DO=1
//! answers may carry DNSSEC records a plain upstream lookup did not fetch.

use hickory_server::server::Request;

/// The additional-section shape a cacheable request has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdpCacheShape {
    /// No additional section: the cached reply carries no OPT.
    Plain,
    /// One clean OPT RR: version 0, no options, DO=0.
    Edns,
}

/// Classify a request for the XDP cache, or return `None` when its reply must
/// not be shared through a question-keyed entry.
pub fn xdp_cache_shape(request: &Request) -> Option<XdpCacheShape> {
    if request.signature.is_some() || !request.additionals.is_empty() {
        return None;
    }
    let Some(edns) = request.edns.as_ref() else {
        return Some(XdpCacheShape::Plain);
    };
    if edns.version() != 0
        || edns.rcode_high() != 0
        || !edns.options().options.is_empty()
        || edns.flags().dnssec_ok
        || edns.flags().z != 0
    {
        return None;
    }
    Some(XdpCacheShape::Edns)
}
