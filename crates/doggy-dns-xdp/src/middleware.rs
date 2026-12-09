use crate::cache::make_cache_key;
use crate::types::{CacheKey, CacheValue};
use hickory_proto::rr::Name;

/// Compute cache key and value for a DNS response.
///
/// This is a pure function (no side effects) exported for testing. `negative`
/// is the authority's verdict, not something derived here: a NODATA and an
/// empty positive reply share a `NoError` response code.
///
/// A negative entry lives `negative_ttl`. A positive one lives the smaller of
/// `min_answer_ttl` and `positive_ttl`, falling back to `negative_ttl` when
/// the response exposes no answer TTL. Only the entry deadline is capped; the
/// recorded RR TTLs are replayed unchanged.
#[allow(clippy::too_many_arguments)]
pub fn compute_cache_entry(
    qname: &Name,
    qtype: u16,
    qclass: u16,
    negative: bool,
    category: u8,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    positive_ttl: u64,
    negative_ttl: u64,
    now_ns: u64,
) -> (CacheKey, CacheValue) {
    let ttl = if negative {
        negative_ttl
    } else {
        min_answer_ttl
            .map(|ttl| u64::from(ttl).min(positive_ttl))
            .unwrap_or(negative_ttl)
    };

    let expires_at = now_ns.saturating_add(ttl.saturating_mul(1_000_000_000));

    let value = if negative {
        CacheValue::new_negative(resp_bytes, expires_at, category)
    } else {
        CacheValue::new_positive(resp_bytes, expires_at, category)
    };

    (make_cache_key(qname, qtype, qclass), value)
}

// ---------------------------------------------------------------------------
// Linux-only: XdpCacheMiddleware (requires DnsCacheMap which uses aya)
//
// Gated as a submodule so the pure entry builder above builds everywhere and
// the middleware itself needs no item-level cfg attributes.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod xdp_cache;
#[cfg(target_os = "linux")]
pub use xdp_cache::XdpCacheMiddleware;
