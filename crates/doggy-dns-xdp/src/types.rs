//! BPF map layouts, shared with the eBPF program through `doggy-dns-xdp-abi`.
//!
//! The definitions live in `xdp/doggy-dns-xdp-abi`, which the kernel-side
//! program compiles too, so the two sides cannot drift apart.

pub use doggy_dns_xdp_abi::{
    CacheKey, CacheValue, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, REFRESH_MODE_OFF, REFRESH_MODE_STALE,
    RRL_CATEGORY_NODATA, RRL_CATEGORY_NONE, RRL_CATEGORY_NXDOMAIN, RRL_CATEGORY_POSITIVE,
    RRL_CATEGORY_REFERRAL, RrlBucket, RrlKey, RrlRuntimeConfig, XdpRuntimeConfig, XdpStats,
    rrl_category_flag_bits, rrl_category_from_cache_flags,
};
