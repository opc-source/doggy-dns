//! Response Rate Limiting: per-prefix token buckets for UDP replies.
//!
//! The policy (rates, prefixes, slip, exemptions) is validated in
//! [`doggy_dns_basic::rrl`]; this module owns the live state. A key is the
//! masked client address with separate budgets per category, so every client in one
//! `/24` or `/56` shares the same bucket and a spoofed-source flood is bounded
//! per block rather than per address.
//!
//! The userspace limiter and the kernel XDP limiter keep separate tables: an
//! XDP cache hit is charged by the kernel before userspace sees the query.
//! The two budgets add up rather than share, which is documented in
//! `docs/configuration.md`.

use super::policy::{PolicyCell, PolicyWriter};
use dashmap::DashMap;
use doggy_dns_basic::acl::{mask_ip, normalize_ip};
use doggy_dns_basic::rrl::{CompiledRrl, RrlConfig};
use doggy_dns_plugin::{RrlAction, RrlCategory, RrlLimited};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::time::Instant;

/// Kernel policy sync. Userspace applies the new policy even on sync failure.
pub trait RrlKernelSink: Send + Sync {
    fn apply(&self, policy: &CompiledRrl) -> Result<(), String>;
}

#[derive(Default)]
struct Prefix {
    categories: [Option<Bucket>; 5],
    total: Option<Bucket>,
    bytes: Option<Bucket>,
}

impl Bucket {
    fn refill(slot: &mut Option<Self>, rate: u32, window: u32, now: Instant) -> &mut Self {
        let capacity = f64::from(rate) * f64::from(window);
        let bucket = slot.get_or_insert(Self {
            tokens: capacity,
            last: now,
            over_limit: 0,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * f64::from(rate)).min(capacity);
        bucket.last = now;
        bucket
    }
}

/// One token bucket and its slip counter.
struct Bucket {
    /// Fractional tokens left, in responses.
    tokens: f64,
    /// When the bucket was last refilled.
    last: Instant,
    /// Over-limit responses since the bucket last allowed one or slipped, for
    /// `slip`, including simulated slips in log-only mode.
    over_limit: u64,
}

/// Snapshot of the policy in force plus the counters, built by [`Rrl::status`]
/// for `get_runtime_status` and the `set_rrl` reply. `/readyz` never carries it.
#[derive(Debug, Clone)]
pub struct RrlStatus {
    pub config: RrlConfig,
    /// Every over-limit verdict, `log_only` included.
    pub over_limit: u64,
    /// Client UDP candidates seen while the policy was enabled, exemptions included.
    pub candidates: u64,
    pub exempt: u64,
    /// Enforcing drops.
    pub dropped: u64,
    /// Enforcing `TC=1` responses.
    pub truncated: u64,
    /// `log_only` verdicts.
    pub logged: u64,
}

// Updating a single cache line serializes workers even on unrelated prefixes.
const STRIPES: usize = 32;
#[repr(align(128))]
struct Counter(AtomicU64);

thread_local! {
    static STRIPE: usize = {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed) % STRIPES
    };
}

/// The process-wide RRL state shared by every request path.
pub struct Rrl {
    policy: PolicyCell<CompiledRrl>,
    kernel: OnceLock<Arc<dyn RrlKernelSink>>,
    // Keep budgets together so even a one-row table cannot evict its own total.
    buckets: DashMap<IpAddr, Prefix>,
    // Only misses take this lock. The FIFO gives both the exact size and an
    // eviction victim without walking the DashMap shards. It stays one global
    // lock: sharding would change the oldest-admitted eviction order pinned by
    // the admission contract, and the policy writer relies on this lock to
    // serialize clears/trims with admission.
    admission: Mutex<VecDeque<IpAddr>>,
    candidates: [Counter; STRIPES],
    exempt: AtomicU64,
    over_limit: AtomicU64,
    dropped: AtomicU64,
    truncated: AtomicU64,
    logged: AtomicU64,
}

/// Exclusive writer view used by a coordinated reload commit.
pub struct RrlWriter<'a> {
    rrl: &'a Rrl,
    policy: PolicyWriter<'a, CompiledRrl>,
}

fn log_policy(event: &'static str, config: &RrlConfig, reset: bool) {
    tracing::info!(
        enabled = config.enabled,
        positive_per_second = config.positive_per_second,
        nodata_per_second = config.nodata_per_second,
        nxdomain_per_second = config.nxdomain_per_second,
        referral_per_second = config.referral_per_second,
        errors_per_second = config.errors_per_second,
        all_per_second = config.all_per_second,
        bytes_per_second = config.bytes_per_second,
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
        let compiled = config.compile()?;
        Ok(Self::from_compiled(config, compiled))
    }

    /// Build the runtime from a policy compiled during configuration
    /// validation, avoiding a second compile at startup.
    pub fn from_compiled(config: RrlConfig, compiled: CompiledRrl) -> Arc<Self> {
        if config.enabled {
            log_policy("rrl policy loaded at startup", &config, false);
        } else {
            tracing::debug!("rrl policy loaded at startup: disabled");
        }
        Arc::new(Self {
            policy: PolicyCell::new(Arc::new(compiled), config.enabled),
            kernel: OnceLock::new(),
            buckets: DashMap::new(),
            admission: Mutex::new(VecDeque::new()),
            candidates: std::array::from_fn(|_| Counter(AtomicU64::new(0))),
            exempt: AtomicU64::new(0),
            over_limit: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
            logged: AtomicU64::new(0),
        })
    }

    /// A limiter that never charges a response, used by the constructors that
    /// predate RRL.
    pub fn disabled() -> Arc<Self> {
        Self::new(RrlConfig::default()).expect("the built-in default RRL compiles")
    }

    /// One immutable policy snapshot for a response, loaded once and reused
    /// for the size probe and the charge.
    pub(crate) fn policy_snapshot(&self) -> Option<Arc<doggy_dns_basic::CompiledRrl>> {
        if !self.policy.enabled() {
            return None;
        }
        let compiled = self.policy.load_full();
        compiled.config().enabled.then_some(compiled)
    }

    /// Test/bench convenience wrapper that reserves the maximum DNS size.
    /// Production paths charge with a known response size.
    #[doc(hidden)]
    pub fn limit(&self, ip: IpAddr, category: RrlCategory) -> Option<RrlLimited> {
        self.limit_sized(ip, category, || u16::MAX)
    }

    #[inline]
    pub(crate) fn limit_sized(
        &self,
        ip: IpAddr,
        category: RrlCategory,
        size: impl FnOnce() -> u16,
    ) -> Option<RrlLimited> {
        let compiled = self.policy_snapshot()?;
        self.limit_sized_with(&compiled, ip, category, size)
    }

    /// Charge one response against an already-loaded policy snapshot.
    ///
    /// Returns `None` when the response is under the limit, the client is
    /// exempt, or RRL is off. Aggregate limits also cover zero-rate categories.
    /// A returned verdict may still be `log_only`, in which case the caller
    /// sends the normal response and only records the verdict.
    #[inline]
    pub(crate) fn limit_sized_with(
        &self,
        compiled: &doggy_dns_basic::CompiledRrl,
        ip: IpAddr,
        category: RrlCategory,
        size: impl FnOnce() -> u16,
    ) -> Option<RrlLimited> {
        self.charge_enabled(compiled, ip, category, size)
    }

    fn charge_enabled(
        &self,
        compiled: &doggy_dns_basic::CompiledRrl,
        ip: IpAddr,
        category: RrlCategory,
        size: impl FnOnce() -> u16,
    ) -> Option<RrlLimited> {
        let config = compiled.config();
        // The fast-path flag is stored with release ordering after the policy,
        // so a reader can see the old flag over a disabled replacement;
        // re-check the policy itself.
        if !config.enabled {
            return None;
        }
        self.candidates[STRIPE.with(|i| *i)]
            .0
            .fetch_add(1, Ordering::Relaxed);
        let ip = normalize_ip(ip);
        if compiled.is_exempt(ip) {
            self.exempt.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let rate = rate_for(config, category);
        if rate == 0 && config.all_per_second == 0 && config.bytes_per_second == 0 {
            return None;
        }

        let prefix = match ip {
            IpAddr::V4(_) => config.ipv4_prefix_len,
            IpAddr::V6(_) => config.ipv6_prefix_len,
        };
        let key = mask_ip(ip, prefix);
        let bytes = if config.bytes_per_second > 0 {
            size()
        } else {
            0
        };
        let mut row = if let Some(row) = self.buckets.get_mut(&key) {
            row
        } else {
            // Serialize misses with policy replacement. Use the live cap even
            // when this request started under an older policy.
            let mut queue = self
                .admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(row) = self.buckets.get_mut(&key) {
                row
            } else {
                self.trim(&mut queue, self.policy.load().config().max_table_size - 1);
                queue.push_back(key);
                self.buckets.entry(key).or_default()
            }
        };
        let now = Instant::now();
        let prefix = &mut *row;
        let window = config.window_secs;
        let count = (config.all_per_second != 0)
            .then(|| Bucket::refill(&mut prefix.total, config.all_per_second, window, now));
        let bandwidth = (config.bytes_per_second != 0)
            .then(|| Bucket::refill(&mut prefix.bytes, config.bytes_per_second, window, now));
        let action = if count.as_ref().is_some_and(|b| b.tokens < 1.0)
            || bandwidth
                .as_ref()
                .is_some_and(|b| b.tokens < f64::from(bytes))
        {
            Some(RrlAction::Drop)
        } else if rate == 0 {
            None
        } else {
            let bucket =
                Bucket::refill(&mut prefix.categories[category as usize], rate, window, now);
            if bucket.tokens >= 1.0 {
                bucket.tokens -= 1.0;
                bucket.over_limit = 0;
                None
            } else {
                bucket.over_limit = bucket.over_limit.saturating_add(1);
                if category != RrlCategory::Error
                    && config.slip > 0
                    && bucket.over_limit >= u64::from(config.slip)
                {
                    bucket.over_limit = 0;
                    Some(RrlAction::Truncate)
                } else {
                    Some(RrlAction::Drop)
                }
            }
        };
        // Reserve the full candidate size for a slip. Suppressed packets
        // consume no outbound budget.
        if action != Some(RrlAction::Drop) {
            if let Some(count) = count {
                count.tokens = (count.tokens - 1.0).max(0.0);
            }
            if let Some(bandwidth) = bandwidth {
                bandwidth.tokens = (bandwidth.tokens - f64::from(bytes)).max(0.0);
            }
        }
        drop(row);
        let action = action?;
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
            // Preserve the existing log-only metric label even for a simulated slip.
            action: if config.log_only {
                RrlAction::Drop
            } else {
                action
            },
            log_only: config.log_only,
        })
    }

    /// Acquire the single policy writer.
    pub fn writer(&self) -> RrlWriter<'_> {
        RrlWriter {
            rrl: self,
            policy: self.policy.writer(),
        }
    }

    /// Non-blocking [`Self::writer`] used by async callers that cannot block
    /// the management runtime waiting for a competing policy writer.
    pub fn try_writer(&self) -> Option<RrlWriter<'_>> {
        Some(RrlWriter {
            rrl: self,
            policy: self.policy.try_writer()?,
        })
    }

    /// Publish a replacement runtime override. The current one stays in force,
    /// counters and all, when `config` does not compile.
    pub fn set(&self, config: RrlConfig) -> Result<(), String> {
        let compiled = Arc::new(config.compile()?);
        let mut writer = self.writer();
        if writer
            .policy
            .state
            .override_policy
            .as_ref()
            .is_some_and(|current| current.config() == &config)
        {
            return Ok(());
        }
        writer.policy.set_override(Some(Arc::clone(&compiled)));
        self.install_locked(Arc::clone(&compiled), true);
        drop(writer);
        log_policy("rrl policy replaced at runtime", compiled.config(), false);
        Ok(())
    }

    /// Restore the latest configured baseline.
    pub fn reset(&self) {
        let mut writer = self.writer();
        if writer.policy.state.override_policy.is_none() {
            return;
        }
        let compiled = Arc::clone(&writer.policy.state.baseline);
        writer.policy.set_override(None);
        self.install_locked(Arc::clone(&compiled), true);
        drop(writer);
        log_policy(
            "rrl policy reset to the configured baseline",
            compiled.config(),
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
        let compiled = self.policy.load();
        RrlStatus {
            config: compiled.config().clone(),
            candidates: self
                .candidates
                .iter()
                .map(|c| c.0.load(Ordering::Relaxed))
                .sum(),
            exempt: self.exempt.load(Ordering::Relaxed),
            over_limit: self.over_limit.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            truncated: self.truncated.load(Ordering::Relaxed),
            logged: self.logged.load(Ordering::Relaxed),
        }
    }

    fn install_locked(&self, compiled: Arc<CompiledRrl>, sync_kernel: bool) {
        let enabled = compiled.config().enabled;
        {
            let mut queue = self
                .admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let old = self.policy.load();
            let starts = |a, b| a == 0 && b != 0;
            let total = starts(
                old.config().all_per_second,
                compiled.config().all_per_second,
            );
            let bytes = starts(
                old.config().bytes_per_second,
                compiled.config().bytes_per_second,
            );
            let categories = [
                RrlCategory::Positive,
                RrlCategory::Nodata,
                RrlCategory::NxDomain,
                RrlCategory::Referral,
                RrlCategory::Error,
            ]
            .map(|c| starts(rate_for(old.config(), c), rate_for(compiled.config(), c)));
            // A re-enable or window change starts every budget fresh, matching
            // the kernel's row reset. Keep this off the packet path.
            let reset_all = old.config().enabled != compiled.config().enabled
                || old.config().window_secs != compiled.config().window_secs;
            if reset_all {
                self.buckets.clear();
                queue.clear();
            } else if total || bytes || categories.contains(&true) {
                // A re-enabled budget starts full, without resetting the debt of
                // any continuously active budget. Keep this off the packet path.
                for mut row in self.buckets.iter_mut() {
                    if total {
                        row.total = None;
                    }
                    if bytes {
                        row.bytes = None;
                    }
                    for (bucket, reset) in row.categories.iter_mut().zip(categories) {
                        if reset {
                            *bucket = None;
                        }
                    }
                }
            }
            self.policy.store_effective(&compiled);
            self.trim(&mut queue, compiled.config().max_table_size);
        }
        // Release pairs with the acquire load in `limit`, matching the ACL
        // install order: the policy is visible before the flag that arms it.
        self.policy.set_enabled(enabled);
        // In the same writer lock so an older policy cannot be the last one
        // written to the kernel maps.
        if sync_kernel
            && let Some(sink) = self.kernel.get()
            && let Err(error) = sink.apply(&compiled)
        {
            tracing::warn!(
                %error,
                "failed to sync RRL to XDP. Traffic falls back to userspace unless the initial bypass write failed, in which case the previous policy remains active"
            );
        }
    }

    fn trim(&self, queue: &mut VecDeque<IpAddr>, cap: usize) {
        while queue.len() > cap {
            let victim = queue.pop_front().expect("non-empty admission queue");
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
        RrlCategory::Error => config.errors_per_second,
    }
}

impl RrlWriter<'_> {
    /// Install a new configured baseline without touching kernel maps; the
    /// caller coordinates the bypass and map rebuild. Running budgets keep
    /// their balances unless a boundary changed, matching `set`.
    pub fn replace_baseline(&mut self, config: RrlConfig) -> Result<CompiledRrl, String> {
        Ok(self.replace_baseline_compiled(config.compile()?))
    }

    /// Install a baseline whose policy was already compiled, so callers that
    /// validated it before opening the kernel bypass cannot fail afterwards.
    pub fn replace_baseline_compiled(&mut self, compiled: CompiledRrl) -> CompiledRrl {
        let compiled = Arc::new(compiled);
        let active = self.policy.install_baseline(compiled);
        let current = self.rrl.policy.load_full();
        if !Arc::ptr_eq(&current, &active) {
            self.rrl.install_locked(Arc::clone(&active), false);
        }
        active.as_ref().clone()
    }

    pub fn active_compiled(&self) -> CompiledRrl {
        self.policy.active().as_ref().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doggy_dns_basic::rrl::RrlConfig;
    use std::net::Ipv4Addr;

    #[test]
    fn a_poisoned_admission_lock_does_not_break_limiting_or_install() {
        let rrl = Rrl::new(RrlConfig {
            enabled: true,
            ..RrlConfig::default()
        })
        .expect("default rrl");
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = rrl.admission.lock().expect("fresh admission lock");
            panic!("poison the admission lock");
        }));
        assert!(poisoned.is_err());
        assert!(rrl.admission.is_poisoned());

        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        assert!(rrl.limit(ip, RrlCategory::Positive).is_none());
        rrl.set(RrlConfig {
            enabled: true,
            positive_per_second: 1,
            ..RrlConfig::default()
        })
        .expect("policy replacement must survive a poisoned admission lock");
        assert_eq!(rrl.status().config.positive_per_second, 1);
    }
}
