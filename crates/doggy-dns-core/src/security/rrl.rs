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

use arc_swap::ArcSwap;
use dashmap::DashMap;
use doggy_dns_basic::acl::{mask_ip, normalize_ip};
use doggy_dns_basic::rrl::{CompiledRrl, RrlConfig};
use doggy_dns_plugin::{RrlAction, RrlCategory, RrlLimited};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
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

struct RrlPolicyState {
    baseline: Arc<CompiledRrl>,
    override_policy: Option<Arc<CompiledRrl>>,
}

/// The process-wide RRL state shared by every request path.
pub struct Rrl {
    enabled: AtomicBool,
    effective: ArcSwap<CompiledRrl>,
    /// Serializes writers and keeps the configured baseline beside any
    /// runtime override.
    writer: Mutex<RrlPolicyState>,
    kernel: OnceLock<Arc<dyn RrlKernelSink>>,
    // Keep budgets together so even a one-row table cannot evict its own total.
    buckets: DashMap<IpAddr, Prefix>,
    // Only misses take this lock. The FIFO gives both the exact size and an
    // eviction victim without walking the DashMap shards.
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
    state: MutexGuard<'a, RrlPolicyState>,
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
        let compiled = Arc::new(config.compile()?);
        if config.enabled {
            log_policy("rrl policy loaded at startup", &config, false);
        } else {
            tracing::debug!("rrl policy loaded at startup: disabled");
        }
        Ok(Arc::new(Self {
            enabled: AtomicBool::new(config.enabled),
            effective: ArcSwap::from(Arc::clone(&compiled)),
            writer: Mutex::new(RrlPolicyState {
                baseline: compiled,
                override_policy: None,
            }),
            kernel: OnceLock::new(),
            buckets: DashMap::new(),
            admission: Mutex::new(VecDeque::new()),
            candidates: std::array::from_fn(|_| Counter(AtomicU64::new(0))),
            exempt: AtomicU64::new(0),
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

    /// Whether an enabled policy has a configured byte budget, so the caller
    /// should know the response size before charging.
    pub(crate) fn bytes_budget_active(&self) -> bool {
        if !self.enabled.load(Ordering::Acquire) {
            return false;
        }
        let compiled = self.effective.load();
        let config = compiled.config();
        config.enabled && config.bytes_per_second > 0
    }

    /// Charge one response, reserving the maximum DNS size if size is unknown.
    ///
    /// Returns `None` when the response is under the limit, the client is exempt,
    /// or RRL is off. Aggregate limits also cover zero-rate categories. A
    /// returned verdict may still be `log_only`, in which case the caller sends
    /// the normal response and only records the verdict.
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
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        self.charge_enabled(ip, category, size)
    }

    fn charge_enabled(
        &self,
        ip: IpAddr,
        category: RrlCategory,
        size: impl FnOnce() -> u16,
    ) -> Option<RrlLimited> {
        let compiled = self.effective.load();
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
        if compiled.exempt().iter().any(|cidr| cidr.contains(ip)) {
            self.exempt.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let rate = rate_for(config, category);
        if rate == 0 && config.all_per_second == 0 && config.bytes_per_second == 0 {
            return None;
        }

        let ip = normalize_ip(ip);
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
            let mut queue = self.admission.lock().expect("RRL admission lock");
            if let Some(row) = self.buckets.get_mut(&key) {
                row
            } else {
                self.trim(
                    &mut queue,
                    self.effective.load().config().max_table_size - 1,
                );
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
            state: self.writer.lock().expect("rrl writer lock is not poisoned"),
        }
    }

    /// Publish a replacement runtime override. The current one stays in force,
    /// counters and all, when `config` does not compile.
    pub fn set(&self, config: RrlConfig) -> Result<(), String> {
        let compiled = Arc::new(config.compile()?);
        let mut writer = self.writer();
        if writer
            .state
            .override_policy
            .as_ref()
            .is_some_and(|current| current.config() == &config)
        {
            return Ok(());
        }
        writer.state.override_policy = Some(Arc::clone(&compiled));
        self.install_locked(Arc::clone(&compiled), true);
        drop(writer);
        log_policy("rrl policy replaced at runtime", compiled.config(), false);
        Ok(())
    }

    /// Restore the latest configured baseline.
    pub fn reset(&self) {
        let mut writer = self.writer();
        if writer.state.override_policy.is_none() {
            return;
        }
        let compiled = Arc::clone(&writer.state.baseline);
        writer.state.override_policy = None;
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
        let compiled = self.effective.load();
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
            let mut queue = self.admission.lock().expect("RRL admission lock");
            let old = self.effective.load();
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
            // A re-enabled budget starts full, without resetting the debt of
            // any continuously active budget. Keep this off the packet path.
            if total || bytes || categories.contains(&true) {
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
            self.effective.store(Arc::clone(&compiled));
            self.trim(&mut queue, compiled.config().max_table_size);
        }
        // Release pairs with the acquire load in `limit`, matching the ACL
        // install order: the policy is visible before the flag that arms it.
        self.enabled.store(enabled, Ordering::Release);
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
        self.state.baseline = Arc::clone(&compiled);
        let active = self.state.override_policy.clone().unwrap_or(compiled);
        let current = self.rrl.effective.load_full();
        if !Arc::ptr_eq(&current, &active) {
            self.rrl.install_locked(Arc::clone(&active), false);
        }
        active.as_ref().clone()
    }

    pub fn active_compiled(&self) -> CompiledRrl {
        self.state
            .override_policy
            .as_ref()
            .unwrap_or(&self.state.baseline)
            .as_ref()
            .clone()
    }
}
