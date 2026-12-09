//! Response Rate Limiting: per-prefix token buckets for authoritative answers.
//!
//! The policy (rates, prefixes, slip, exemptions) is validated in
//! [`doggy_dns_basic::rrl`]; this module owns the live state. A key is the
//! masked client address plus the response category, so every client in one
//! `/24` or `/56` shares the same bucket and a spoofed-source flood is bounded
//! per block rather than per address.
//!
//! The limiter is a pure userspace gate. An XDP cache hit is answered in the
//! kernel before this module runs, which is intentional: the kernel fast path
//! is the part that scales with attack traffic, and the authoritative responses
//! that need RRL are the ones that reached userspace.

use dashmap::DashMap;
use doggy_dns_basic::acl::{mask_ip, normalize_ip};
use doggy_dns_basic::rrl::{CompiledRrl, RrlConfig};
use doggy_dns_plugin::{RrlAction, RrlCategory, RrlLimited};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::time::Instant;

/// One token bucket and its slip counter.
struct Bucket {
    /// Fractional tokens left, in responses.
    tokens: f64,
    /// When the bucket was last refilled.
    last: Instant,
    /// Over-limit responses since the bucket last allowed one, for `slip`.
    over_limit: u64,
}

/// The process-wide RRL state shared by every request path.
pub struct Rrl {
    compiled: CompiledRrl,
    buckets: DashMap<(IpAddr, RrlCategory), Bucket>,
}

impl Rrl {
    /// Build the runtime from the startup config. A bad prefix, window, table
    /// size or exempt CIDR fails here with the config field named.
    pub fn new(config: RrlConfig) -> Result<Arc<Self>, String> {
        let compiled = config.compile()?;
        if config.enabled {
            tracing::info!(
                positive_per_second = config.positive_per_second,
                nodata_per_second = config.nodata_per_second,
                nxdomain_per_second = config.nxdomain_per_second,
                referral_per_second = config.referral_per_second,
                window_secs = config.window_secs,
                slip = config.slip,
                ipv4_prefix_len = config.ipv4_prefix_len,
                ipv6_prefix_len = config.ipv6_prefix_len,
                log_only = config.log_only,
                max_table_size = config.max_table_size,
                "rrl policy loaded at startup"
            );
        } else {
            tracing::debug!("rrl policy loaded at startup: disabled");
        }
        Ok(Arc::new(Self {
            compiled,
            buckets: DashMap::new(),
        }))
    }

    /// A limiter that never charges a response, used by the constructors that
    /// predate RRL.
    pub fn disabled() -> Arc<Self> {
        Self::new(RrlConfig::default()).expect("the built-in default RRL compiles")
    }

    /// Charge one authoritative response.
    ///
    /// Returns `None` when the response is under the limit, the category is
    /// disabled (`0` per second), the client is exempt, or RRL is off. A
    /// returned verdict may still be `log_only`, in which case the caller sends
    /// the normal response and only records the verdict.
    pub fn limit(&self, ip: IpAddr, category: RrlCategory) -> Option<RrlLimited> {
        let config = self.compiled.config();
        if !config.enabled {
            return None;
        }
        if self.compiled.exempt().iter().any(|cidr| cidr.contains(ip)) {
            return None;
        }
        let rate = rate_for(config, category);
        if rate == 0 {
            return None;
        }

        let ip = normalize_ip(ip);
        let prefix = match ip {
            IpAddr::V4(_) => config.ipv4_prefix_len,
            IpAddr::V6(_) => config.ipv6_prefix_len,
        };
        let key = (mask_ip(ip, prefix), category);
        let now = Instant::now();
        let capacity = f64::from(rate) * f64::from(config.window_secs);

        // Only a new key can grow the table; an existing bucket is updated in
        // place. Evict before inserting so a flood of new prefixes stays near
        // the cap (concurrent misses can each pass the check, so the true bound
        // is the cap plus the in-flight workers, never unbounded).
        if !self.buckets.contains_key(&key) {
            self.make_room();
        }

        let mut bucket = self.buckets.entry(key).or_insert_with(|| Bucket {
            tokens: capacity,
            last: now,
            over_limit: 0,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * f64::from(rate)).min(capacity);
        bucket.last = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            // A served response ends the burst, so the next over-limit run
            // starts its slip count from one again.
            bucket.over_limit = 0;
            return None;
        }

        bucket.over_limit += 1;
        let action = if config.slip > 0 && bucket.over_limit.is_multiple_of(u64::from(config.slip))
        {
            RrlAction::Truncate
        } else {
            RrlAction::Drop
        };
        Some(RrlLimited {
            category,
            action,
            log_only: config.log_only,
        })
    }

    /// Drop one arbitrary bucket when the table is at its cap. The choice does
    /// not need to be fair: a key that survives simply keeps its state, and a
    /// key that is evicted starts a fresh bucket, which is exactly what a flood
    /// of new spoofed prefixes would do anyway.
    fn make_room(&self) {
        if self.buckets.len() < self.compiled.config().max_table_size {
            return;
        }
        // Copy the key out and let the iterator drop before removing. Holding a
        // `RefMulti` (or the iterator that owns it) while calling `remove` takes
        // a write lock on the same shard the iterator still read-locks, which
        // deadlocks.
        let victim = self.buckets.iter().next().map(|entry| *entry.key());
        if let Some(victim) = victim {
            self.buckets.remove(&victim);
        }
    }
}

fn rate_for(config: &RrlConfig, category: RrlCategory) -> u32 {
    match category {
        RrlCategory::Positive => config.positive_per_second,
        RrlCategory::Nodata => config.nodata_per_second,
        RrlCategory::NxDomain => config.nxdomain_per_second,
        RrlCategory::Referral => config.referral_per_second,
    }
}
