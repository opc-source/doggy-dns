//! Lazy-zone tuning.

use doggy_dns_basic::{AnyPolicy, SqlTuning};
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

impl LazyZoneConfig {
    /// Resolve one zone's knobs from the plugin-level effective tuning.
    pub fn from_tuning(tuning: &SqlTuning, any: AnyPolicy) -> Self {
        Self {
            cache_size: tuning.cache_size as usize,
            max_cache_bytes: tuning.max_cache_bytes as usize,
            max_inflight_lookups: tuning.max_inflight_lookups,
            query_timeout: Duration::from_secs(tuning.query_timeout_secs),
            max_stale: Duration::from_secs(tuning.max_stale_secs),
            min_cache_ttl: Duration::from_secs(tuning.min_cache_ttl_secs),
            negative_ttl_cap: tuning.negative_cache_ttl_secs,
            any,
        }
    }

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

impl Default for LazyZoneConfig {
    fn default() -> Self {
        Self::from_tuning(&SqlTuning::default(), AnyPolicy::Minimal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_follows_sql_tuning_defaults() {
        let tuning = SqlTuning::default();
        let config = LazyZoneConfig::default();
        assert_eq!(config.cache_size, tuning.cache_size as usize);
        assert_eq!(config.max_cache_bytes, tuning.max_cache_bytes as usize);
        assert_eq!(config.max_inflight_lookups, tuning.max_inflight_lookups);
        assert_eq!(
            config.query_timeout,
            Duration::from_secs(tuning.query_timeout_secs)
        );
        assert_eq!(config.max_stale, Duration::from_secs(tuning.max_stale_secs));
        assert_eq!(
            config.min_cache_ttl,
            Duration::from_secs(tuning.min_cache_ttl_secs)
        );
        assert_eq!(config.negative_ttl_cap, tuning.negative_cache_ttl_secs);
        assert_eq!(config.any, AnyPolicy::Minimal);
    }
}
