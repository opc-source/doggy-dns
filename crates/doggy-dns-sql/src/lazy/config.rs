//! Lazy-zone tuning.

use doggy_dns_basic::AnyPolicy;
use std::time::Duration;

/// Tuning knobs for one lazy zone, mapped from `[[plugins]]`.
#[derive(Clone)]
pub struct LazyZoneConfig {
    pub cache_size: usize,
    pub max_cache_bytes: usize,
    pub max_inflight_lookups: usize,
    pub query_timeout: Duration,
    pub max_stale: Duration,
    pub min_cache_ttl: Duration,
    /// Upper bound on a cached negative answer's lifetime. The source applies
    /// the same cap to the wire TTL; this one keeps the cache entry in step
    /// even when a source hands back a longer negative TTL.
    pub negative_ttl_cap: Option<u32>,
    /// Shared with the source for lazy zones and handed to the snapshot
    /// handler, so both modes answer `QTYPE=ANY` the same way.
    pub any: AnyPolicy,
}

impl Default for LazyZoneConfig {
    fn default() -> Self {
        Self {
            cache_size: 65_536,
            max_cache_bytes: 256 * 1024 * 1024,
            max_inflight_lookups: 256,
            query_timeout: Duration::from_secs(3),
            max_stale: Duration::from_secs(3_600),
            min_cache_ttl: Duration::ZERO,
            negative_ttl_cap: None,
            any: AnyPolicy::Minimal,
        }
    }
}

impl LazyZoneConfig {
    /// Divide the plugin-level totals across zones (at least one unit each).
    pub fn split(&self, zones: usize) -> Self {
        let zones = zones.max(1);
        Self {
            cache_size: (self.cache_size / zones).max(1),
            max_cache_bytes: (self.max_cache_bytes / zones).max(1),
            max_inflight_lookups: (self.max_inflight_lookups / zones).max(1),
            ..self.clone()
        }
    }
}
