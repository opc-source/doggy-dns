use crate::cache::make_cache_key;
use crate::types::{CacheKey, CacheValue};
use doggy_dns_xdp_abi::{OPT_RR_LEN, OPT_TYPE};
use hickory_proto::rr::Name;

/// Whether a stored reply ends with the clean 11-byte OPT an EDNS entry
/// advertises.
///
/// The kernel patches the trailer by offset, so an entry flagged
/// `FLAG_HAS_OPT` whose bytes do not actually end in a clean OPT would corrupt
/// the replay. The userspace builder produces one; this is the cheap admission
/// guard against a future serialization change.
pub fn payload_ends_with_clean_opt(bytes: &[u8]) -> bool {
    let Some(start) = bytes.len().checked_sub(OPT_RR_LEN) else {
        return false;
    };
    let opt = &bytes[start..];
    opt[0] == 0
        && u16::from_be_bytes([opt[1], opt[2]]) == OPT_TYPE
        && u16::from_be_bytes([opt[5], opt[6]]) == 0
        && u16::from_be_bytes([opt[7], opt[8]]) == 0
        && u16::from_be_bytes([opt[9], opt[10]]) == 0
}

/// Compute cache key and value for a DNS response.
///
/// This is a pure function (no side effects) exported for testing. `negative`
/// is the authority's verdict, not something derived here: a NODATA and an
/// empty positive reply share a `NoError` response code. `view_id` is the view
/// the client selected (`0` for `default`), part of the key so two clients in
/// different views never replay each other's reply.
///
/// A negative entry lives `negative_ttl`. A positive one lives the smaller of
/// `min_answer_ttl` and `positive_ttl`, falling back to `negative_ttl` when
/// the response exposes no answer TTL. Only the entry deadline is capped; the
/// recorded RR TTLs are replayed unchanged. `None` means the reply is larger
/// than the cache slot and must not be stored.
#[allow(clippy::too_many_arguments)]
pub fn compute_cache_entry_with_key(
    key: CacheKey,
    negative: bool,
    category: u8,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    positive_ttl: u64,
    negative_ttl: u64,
    now_ns: u64,
) -> Option<(CacheKey, CacheValue)> {
    let ttl = if negative {
        negative_ttl
    } else {
        min_answer_ttl
            .map(|ttl| u64::from(ttl).min(positive_ttl))
            .unwrap_or(negative_ttl)
    };

    let expires_at = now_ns.saturating_add(ttl.saturating_mul(1_000_000_000));

    let has_opt = key.shape & doggy_dns_xdp_abi::CACHE_SHAPE_EDNS != 0;
    let value = if negative {
        CacheValue::new_negative(resp_bytes, expires_at, category, has_opt)?
    } else {
        CacheValue::new_positive(resp_bytes, expires_at, category, has_opt)?
    };
    Some((key, value))
}

#[allow(clippy::too_many_arguments)]
pub fn compute_cache_entry(
    qname: &Name,
    qtype: u16,
    qclass: u16,
    shape: u32,
    view_id: u32,
    negative: bool,
    category: u8,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    positive_ttl: u64,
    negative_ttl: u64,
    now_ns: u64,
) -> Option<(CacheKey, CacheValue)> {
    let key = make_cache_key(qname, qtype, qclass, shape, view_id);
    compute_cache_entry_with_key(
        key,
        negative,
        category,
        resp_bytes,
        min_answer_ttl,
        positive_ttl,
        negative_ttl,
        now_ns,
    )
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
