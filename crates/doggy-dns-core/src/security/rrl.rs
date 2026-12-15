//! Response Rate Limiting: per-prefix token buckets for authoritative answers.
//!
//! The policy (rates, prefixes, slip, exemptions) is validated in
//! [`doggy_dns_basic::rrl`]; this module owns the live state. A key is the
//! masked client address plus the response category, so every client in one
//! `/24` or `/56` shares the same bucket and a spoofed-source flood is bounded
//! per block rather than per address.
//!
//! The userspace limiter and the kernel XDP limiter keep separate tables: an
//! XDP cache hit is charged by the kernel before userspace sees the query.
//! The two budgets add up rather than share, which is documented in
//! `docs/configuration.md`.

use arc_swap::ArcSwap;
use dashmap::DashMap;
use doggy_dns_basic::acl::{mask_ip, normalize_ip};
use doggy_dns_basic::rrl::{CompiledRrl, RrlConfig};
use doggy_dns_plugin::{RrlAction, RrlCategory, RrlLimited};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::time::Instant;

/// Kernel-RRL sync sink. A failure is logged and the kernel keeps its previous
/// policy; the userspace limiter has already switched, so it stays the one
/// authority for traffic that reaches it.
pub trait RrlKernelSink: Send + Sync {
    fn apply(&self, policy: &CompiledRrl) -> Result<(), String>;
}

/// One token bucket and its slip counter.
struct Bucket {
    /// Fractional tokens left, in responses.
    tokens: f64,
    /// When the bucket was last refilled.
    last: Instant,
    /// Over-limit responses since the bucket last allowed one or slipped, for
    /// `slip`; a `log_only` verdict increments it without resetting.
    over_limit: u64,
}

/// Snapshot of the policy in force plus the counters, built by [`Rrl::status`]
/// for `get_runtime_status` and the `set_rrl` reply. `/readyz` never carries it.
#[derive(Debug, Clone)]
pub struct RrlStatus {
    pub config: RrlConfig,
    /// Every over-limit verdict, `log_only` included.
    pub over_limit: u64,
    /// Enforcing drops.
    pub dropped: u64,
    /// Enforcing `TC=1` responses.
    pub truncated: u64,
    /// `log_only` verdicts.
    pub logged: u64,
}

/// The process-wide RRL state shared by every request path.
pub struct Rrl {
    startup: Arc<CompiledRrl>,
    enabled: AtomicBool,
    effective: ArcSwap<CompiledRrl>,
    /// Serializes writers so two `set`/`reset` calls cannot interleave their
    /// policy and kernel-map installs.
    writer: Mutex<()>,
    kernel: OnceLock<Arc<dyn RrlKernelSink>>,
    buckets: DashMap<(IpAddr, RrlCategory), Bucket>,
    over_limit: AtomicU64,
    dropped: AtomicU64,
    truncated: AtomicU64,
    logged: AtomicU64,
}

fn log_policy(event: &'static str, config: &RrlConfig, reset: bool) {
    tracing::info!(
        enabled = config.enabled,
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
        reset,
        "{event}"
    );
    tracing::debug!(
        exempt = ?config.exempt_clients,
        reset,
        "{event}: exempt clients"
    );
}

impl Rrl {
    /// Build the runtime from the startup config. A bad prefix, window, table
    /// size or exempt CIDR fails here with the config field named.
    pub fn new(config: RrlConfig) -> Result<Arc<Self>, String> {
        let compiled = Arc::new(config.compile()?);
        if config.enabled {
            log_policy("rrl policy loaded at startup", &config, false);
        } else {
            tracing::debug!("rrl policy loaded at startup: disabled");
        }
        Ok(Arc::new(Self {
            enabled: AtomicBool::new(config.enabled),
            startup: Arc::clone(&compiled),
            effective: ArcSwap::from(compiled),
            writer: Mutex::new(()),
            kernel: OnceLock::new(),
            buckets: DashMap::new(),
            over_limit: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
            logged: AtomicU64::new(0),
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
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        let compiled = self.effective.load();
        let config = compiled.config();
        // The fast-path flag is stored with release ordering after the policy,
        // so a reader can see the old flag over a disabled replacement;
        // re-check the policy itself.
        if !config.enabled {
            return None;
        }
        if compiled.exempt().iter().any(|cidr| cidr.contains(ip)) {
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
            self.make_room(config.max_table_size);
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

        bucket.over_limit = bucket.over_limit.saturating_add(1);
        // Match the kernel limiter: log_only returns before the slip check and
        // never resets the run; otherwise the Nth over-limit response (at or
        // past `slip`) splits the run and resets the counter, and the rest drop.
        let action = if config.log_only {
            RrlAction::Drop
        } else if config.slip > 0 && bucket.over_limit >= u64::from(config.slip) {
            bucket.over_limit = 0;
            RrlAction::Truncate
        } else {
            RrlAction::Drop
        };
        drop(bucket);

        self.over_limit.fetch_add(1, Ordering::Relaxed);
        if config.log_only {
            self.logged.fetch_add(1, Ordering::Relaxed);
        } else {
            match action {
                RrlAction::Drop => self.dropped.fetch_add(1, Ordering::Relaxed),
                RrlAction::Truncate => self.truncated.fetch_add(1, Ordering::Relaxed),
            };
        }
        Some(RrlLimited {
            category,
            action,
            log_only: config.log_only,
        })
    }

    /// Publish a replacement policy. The current one stays in force, counters
    /// and all, when `config` does not compile.
    pub fn set(&self, config: RrlConfig) -> Result<(), String> {
        let compiled = Arc::new(config.compile()?);
        self.install(Arc::clone(&compiled));
        log_policy("rrl policy replaced at runtime", compiled.config(), false);
        Ok(())
    }

    /// Restore the startup policy.
    pub fn reset(&self) {
        self.install(Arc::clone(&self.startup));
        log_policy(
            "rrl policy reset to the startup policy",
            self.startup.config(),
            true,
        );
    }

    /// Attach the kernel sync sink. Called once at startup; later `set`/`reset`
    /// calls push through it inside the writer lock.
    pub fn attach_kernel(&self, sink: Arc<dyn RrlKernelSink>) {
        if self.kernel.set(sink).is_err() {
            tracing::warn!("rrl kernel sink already attached; keeping the first one");
        }
    }

    /// The policy in force and the cumulative counters.
    pub fn status(&self) -> RrlStatus {
        let compiled = self.effective.load();
        RrlStatus {
            config: compiled.config().clone(),
            over_limit: self.over_limit.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            truncated: self.truncated.load(Ordering::Relaxed),
            logged: self.logged.load(Ordering::Relaxed),
        }
    }

    fn install(&self, compiled: Arc<CompiledRrl>) {
        let _writer = self.writer.lock().expect("rrl writer lock is not poisoned");
        let enabled = compiled.config().enabled;
        self.effective.store(Arc::clone(&compiled));
        // Release pairs with the acquire load in `limit`, matching the ACL
        // install order: the policy is visible before the flag that arms it.
        self.enabled.store(enabled, Ordering::Release);
        // In the same writer lock so an older policy cannot be the last one
        // written to the kernel maps.
        if let Some(sink) = self.kernel.get()
            && let Err(error) = sink.apply(&compiled)
        {
            tracing::warn!(
                %error,
                "failed to sync RRL to the XDP kernel maps; once the disable write succeeded \
                 the kernel side stays disabled (if even that write failed it keeps its \
                 previous config); logged here, not retried"
            );
        }
    }

    /// Drop one arbitrary bucket when the table is at its cap. The choice does
    /// not need to be fair: a key that survives simply keeps its state, and a
    /// key that is evicted starts a fresh bucket, which is exactly what a flood
    /// of new spoofed prefixes would do anyway.
    fn make_room(&self, max_table_size: usize) {
        if self.buckets.len() < max_table_size {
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
