//! Nacos subscription bookkeeping: the bounded ledger, parsed-instance memo
//! and the idle-subscription sweeper.

use crate::authority::CatalogAnswer;
use crate::bounded::{CallFailure, bounded_call};
use crate::instances::{CachedInstance, usable_instances};
use doggy_dns_basic::PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS;
use nacos_sdk::api::naming::ServiceInstance;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use super::{NACOS_LOOKUP_TIMEOUT, NacosServiceWatcher};

/// How long a subscribed name may stay unqueried before the periodic sweep
/// unsubscribes it and drops its ledger entry. A later query re-confirms the
/// name against the server and subscribes it again.
pub const NACOS_SUBSCRIPTION_IDLE_TTL: Duration = Duration::from_secs(900);

/// How often the background sweeper looks for idle subscriptions.
pub const NACOS_SUBSCRIPTION_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Keep the idle timestamp within one sweep interval without taking a write
/// lock on every query for a hot service.
const SUBSCRIPTION_TOUCH_INTERVAL_SECS: i64 = 60;

/// Upper bound on idle unsubscribes running at once, so one sweep cannot
/// serialise a whole ledger behind per-name timeouts.
const SWEEP_UNSUBSCRIBE_CONCURRENCY: usize = 8;

/// Maximum names retired by one sweep tick. Retiring a whole large ledger at
/// once would hold every slot in `retiring` until its unsubscribe runs, so new
/// queries would be refused for hours; a bounded batch frees slots steadily.
const SWEEP_UNSUBSCRIBE_BATCH: usize = 64;

/// Read-only candidate scan headroom over the retire batch: a concurrent touch
/// can reject a candidate under the write lock, so a slightly larger scan still
/// fills the batch without cloning a large idle ledger under the read lock.
const SWEEP_CANDIDATE_MULTIPLE: usize = 2;

struct ParsedSnapshot {
    source: Arc<Vec<ServiceInstance>>,
    usable: Arc<[CachedInstance]>,
}

/// Named subscriptions and in-flight subscription attempts.
///
/// The SDK offers no way to ask whether a name is subscribed and keeps every
/// listener it is handed, so this ledger is what makes the first answer for a
/// name the only one that subscribes it. It holds no instance data. One lock
/// guards every table and the derived parsed-instance memo together, so
/// confirmation, retirement and memo lifetime move as one atomic state change.
/// `subscribed` carries the confirmation flag; `in_flight` maps an attempt to
/// whether a cache/server answer already confirmed it while the subscribe was
/// still running, so that intent survives a successful subscribe and is simply
/// dropped with the guard when the attempt fails.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SubscriptionEntry {
    /// Last query or subscription timestamp (Unix seconds), for the sweep.
    pub(crate) last_used: i64,
    /// Whether a registry answer or cache hit has confirmed this name; only
    /// confirmed names take the ClientCache path.
    pub(crate) confirmed: bool,
}

struct LedgerState {
    /// Subscribed names with their idle timestamp and confirmation flag. One
    /// map keeps confirmation tied to the subscription's lifetime.
    subscribed: HashMap<String, SubscriptionEntry>,
    /// Names whose subscribe task is running, mapped to whether an answer
    /// confirmed the name before registration finished.
    in_flight: HashMap<String, bool>,
    /// Names removed from `subscribed` whose SDK unsubscribe is in flight.
    /// New arms skip them so a resubscribe cannot race the unsubscribe.
    retiring: HashSet<String>,
    /// Derived parsed-instance memo, owned by the ledger so its lifetime
    /// matches subscriptions and failed attempts.
    parsed: HashMap<String, ParsedSnapshot>,
    warned_full: bool,
    limit: usize,
}

impl Default for LedgerState {
    fn default() -> Self {
        Self {
            subscribed: HashMap::new(),
            in_flight: HashMap::new(),
            retiring: HashSet::new(),
            parsed: HashMap::new(),
            warned_full: false,
            limit: PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS,
        }
    }
}

impl LedgerState {
    /// Whether the derived memo may be populated for this name.
    fn is_tracked(&self, service: &str) -> bool {
        self.subscribed.contains_key(service) || self.in_flight.contains_key(service)
    }

    /// Whether a cache or server answer confirmed this name while it is
    /// subscribed or still registering.
    fn is_confirmed(&self, service: &str) -> bool {
        self.subscribed
            .get(service)
            .is_some_and(|entry| entry.confirmed)
            || self.in_flight.get(service).copied().unwrap_or(false)
    }

    /// Whether a new attempt for this name is already accounted for.
    fn blocks_arm(&self, service: &str) -> bool {
        self.subscribed.contains_key(service)
            || self.in_flight.contains_key(service)
            || self.retiring.contains(service)
    }

    /// Subscribed, subscribing and retiring names all hold a ledger slot.
    fn occupied(&self) -> usize {
        self.subscribed.len() + self.in_flight.len() + self.retiring.len()
    }
}

pub(crate) struct SubscriptionLedger {
    state: Arc<RwLock<LedgerState>>,
}

impl Default for SubscriptionLedger {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(LedgerState::default())),
        }
    }
}

impl SubscriptionLedger {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            state: Arc::new(RwLock::new(LedgerState {
                limit,
                ..LedgerState::default()
            })),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, LedgerState> {
        read_state(&self.state)
    }

    fn write(&self) -> RwLockWriteGuard<'_, LedgerState> {
        write_state(&self.state)
    }

    #[cfg(test)]
    fn lock(&self) -> RwLockWriteGuard<'_, LedgerState> {
        self.write()
    }
}

fn read_state(state: &RwLock<LedgerState>) -> RwLockReadGuard<'_, LedgerState> {
    state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_state(state: &RwLock<LedgerState>) -> RwLockWriteGuard<'_, LedgerState> {
    state
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clears a name's retiring mark when its unsubscribe task ends for any reason.
pub(crate) struct RetiringGuard {
    state: Arc<RwLock<LedgerState>>,
    service: String,
}

impl Drop for RetiringGuard {
    fn drop(&mut self) {
        write_state(&self.state).retiring.remove(&self.service);
    }
}

/// Removes a name from the in-flight set when its task ends for any reason,
/// including a panic or an aborted task, so a failed attempt can be retried.
struct InFlightGuard {
    state: Arc<RwLock<LedgerState>>,
    service: String,
}

impl InFlightGuard {
    fn new(state: Arc<RwLock<LedgerState>>, service: String) -> Self {
        Self { state, service }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut state = write_state(&self.state);
        state.in_flight.remove(&self.service);
        if !state.subscribed.contains_key(&self.service) {
            state.parsed.remove(&self.service);
        }
    }
}

impl SubscriptionLedger {
    pub(crate) fn contains(&self, service: &str) -> bool {
        self.read().subscribed.contains_key(service)
    }

    /// Reserve a subscription slot before a client-cache read may subscribe the
    /// SDK, and report whether the read may proceed. A name already subscribing
    /// stays readable; a retiring name or a full ledger refuses a new name.
    pub(crate) fn arm_cache_probe(&self, service: &str, arm: impl FnOnce()) -> bool {
        {
            let state = self.read();
            if state.retiring.contains(service) {
                return false;
            }
            if state.subscribed.contains_key(service) {
                return true;
            }
        }
        arm();
        let state = self.read();
        state.subscribed.contains_key(service) || state.in_flight.contains_key(service)
    }

    pub(crate) fn count(&self) -> usize {
        self.read().subscribed.len()
    }

    /// Idle eviction runs only after the ledger exceeds a quarter of its cap,
    /// so a lightly loaded process never churns subscriptions.
    pub(crate) fn over_sweep_threshold(&self) -> bool {
        let state = self.read();
        state.occupied() > state.limit / 4
    }

    pub(crate) fn is_in_flight(&self, service: &str) -> bool {
        self.read().in_flight.contains_key(service)
    }

    #[cfg(test)]
    pub(crate) fn is_retiring(&self, service: &str) -> bool {
        self.read().retiring.contains(service)
    }

    #[cfg(test)]
    pub(crate) fn is_confirmed(&self, service: &str) -> bool {
        self.read()
            .subscribed
            .get(service)
            .is_some_and(|entry| entry.confirmed)
    }

    /// Parse the current SDK snapshot, consulting the derived memo only for
    /// ledgered or in-flight names.
    pub(crate) fn parsed_answer(
        &self,
        service: &str,
        instances: &Arc<Vec<ServiceInstance>>,
    ) -> Option<CatalogAnswer> {
        let tracked = {
            let state = self.read();
            // `parsed` entries are removed with their ledger slot, so a memo
            // entry implies a tracked name; avoid hashing `service` again here.
            if let Some(entry) = state.parsed.get(service)
                && Arc::ptr_eq(&entry.source, instances)
            {
                return (!entry.usable.is_empty())
                    .then(|| CatalogAnswer::Instances(Arc::clone(&entry.usable)));
            }
            state.is_tracked(service)
        };
        let usable = usable_instances(instances);
        let answer = (!usable.is_empty()).then(|| CatalogAnswer::Instances(Arc::clone(&usable)));
        if tracked {
            let mut state = self.write();
            // Re-check under the lock so a sweep that retired the name while
            // parsing cannot leave a memo behind for an unledgered name.
            if state.is_tracked(service) {
                state.parsed.insert(
                    service.to_string(),
                    ParsedSnapshot {
                        source: Arc::clone(instances),
                        usable,
                    },
                );
            }
        }
        if answer.is_none() {
            tracing::debug!("nacos has no usable instance of '{}'", service);
        }
        answer
    }

    /// Read-only cache peek for `explain`: never mutates the ledger, unlike
    /// [`Self::parsed_answer`] which may populate the memo.
    pub(crate) fn peek_parsed_answer(&self, service: &str) -> Option<CatalogAnswer> {
        let state = self.read();
        if !state.is_confirmed(service) {
            return None;
        }
        state.parsed.get(service).map(|entry| {
            if entry.usable.is_empty() {
                CatalogAnswer::Unknown
            } else {
                CatalogAnswer::Instances(Arc::clone(&entry.usable))
            }
        })
    }

    /// Mark a subscription as backed by a confirmed answer. A pre-armed cache
    /// probe stays unconfirmed until this is called.
    pub(crate) fn confirm(&self, service: &str) {
        {
            let state = self.read();
            let settled = match state.subscribed.get(service) {
                Some(entry) => entry.confirmed,
                None => !state.in_flight.contains_key(service),
            };
            if settled {
                return;
            }
        }
        let mut state = self.write();
        if let Some(entry) = state.subscribed.get_mut(service) {
            entry.confirmed = true;
        } else if let Some(pending) = state.in_flight.get_mut(service) {
            *pending = true;
        }
    }

    /// Touch a subscribed name and report whether its answer is confirmed,
    /// reading both from one lock acquisition.
    ///
    /// The idle sweep only needs sweep-interval granularity, so a hot name
    /// writes its timestamp at most once per interval.
    pub(crate) fn touch_and_is_confirmed(&self, service: &str, now: i64) -> bool {
        {
            let state = self.read();
            let Some(entry) = state.subscribed.get(service) else {
                return false;
            };
            let touch_due = now.saturating_sub(entry.last_used) >= SUBSCRIPTION_TOUCH_INTERVAL_SECS
                && now > entry.last_used;
            if !touch_due {
                return entry.confirmed;
            }
        }
        let mut state = self.write();
        let Some(entry) = state.subscribed.get_mut(service) else {
            return false;
        };
        if now.saturating_sub(entry.last_used) >= SUBSCRIPTION_TOUCH_INTERVAL_SECS
            && now > entry.last_used
        {
            entry.last_used = now;
        }
        entry.confirmed
    }

    /// Remove names idle for at least `idle_ttl_secs`, marking them retiring
    /// until the SDK unsubscribe finishes. At most `max_batch` names retire per
    /// call so a large idle ledger cannot monopolize every slot at once.
    pub(crate) fn take_idle(&self, now: i64, idle_ttl_secs: i64, max_batch: usize) -> Vec<String> {
        let idle = |last_used: i64| now.saturating_sub(last_used) >= idle_ttl_secs;
        let candidate_limit = max_batch.saturating_mul(SWEEP_CANDIDATE_MULTIPLE);
        // Scan under the shared read lock so a large ledger does not block
        // query lookups, but clone at most a constant multiple of the retire
        // batch; the exclusive lock only removes candidates that are still
        // idle, rechecking timestamps a concurrent query may have moved.
        let candidates: Vec<String> = {
            let state = self.read();
            let mut candidates = Vec::with_capacity(state.subscribed.len().min(candidate_limit));
            for (name, entry) in &state.subscribed {
                if candidates.len() >= candidate_limit {
                    break;
                }
                if idle(entry.last_used) {
                    candidates.push(name.clone());
                }
            }
            candidates
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut state = self.write();
        let mut expired = Vec::with_capacity(candidates.len().min(max_batch));
        for name in candidates {
            if expired.len() >= max_batch {
                break;
            }
            let Some(entry) = state.subscribed.get(&name) else {
                continue;
            };
            if !idle(entry.last_used) {
                continue;
            }
            // Mark retiring and remove together under the lock, so a
            // concurrent first query cannot arm a resubscribe and race the
            // unsubscribe.
            if !state.retiring.insert(name.clone()) {
                continue;
            }
            state.subscribed.remove(&name);
            state.parsed.remove(&name);
            expired.push(name);
        }
        if !expired.is_empty() {
            state.warned_full = false;
        }
        expired
    }

    /// Clear a name's retiring mark when the guard drops, so an aborted or
    /// cancelled sweep cannot leave it permanently unsubscribable.
    pub(crate) fn retiring_guard(&self, service: String) -> RetiringGuard {
        RetiringGuard {
            state: Arc::clone(&self.state),
            service,
        }
    }

    /// Start `call` on the current Tokio runtime and record `service` in the
    /// ledger only after it succeeds.
    ///
    /// The DNS query path calls this without awaiting the SDK: `subscribe`
    /// reaches the registry, so waiting for it would put the SDK's timeout on
    /// the query path. A name already subscribed, already in flight or
    /// retiring is ignored, which keeps one query's background work from
    /// multiplying under load. The returned flag says whether a new attempt
    /// was spawned.
    pub(crate) fn arm<F, E>(&self, service: &str, call: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: Display + Send + 'static,
    {
        {
            let state = self.read();
            if state.blocks_arm(service) || (state.warned_full && state.occupied() >= state.limit) {
                return false;
            }
        }
        // Check and reserve under one lock: the read guard above only skips
        // the write lock for names already in the ledger or a full ledger that
        // has already warned.
        let full = {
            let mut state = self.write();
            if state.blocks_arm(service) {
                return false;
            }
            if state.occupied() >= state.limit {
                state.parsed.remove(service);
                let should_warn = !state.warned_full;
                state.warned_full = true;
                Some((should_warn, state.limit))
            } else {
                state.in_flight.insert(service.to_string(), false);
                None
            }
        };
        if let Some((should_warn, limit)) = full {
            if should_warn {
                tracing::warn!(
                    limit,
                    "nacos subscription ledger is full; new services resolve from server confirmations without being subscribed"
                );
            }
            return false;
        }

        let name = service.to_string();
        let state = Arc::clone(&self.state);
        let guard = InFlightGuard::new(Arc::clone(&state), name.clone());
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "could not arm the nacos subscription for service '{}': no Tokio runtime is active",
                name
            );
            return false;
        };
        let call = call();
        handle.spawn(async move {
            let _guard = guard;
            match call.await {
                Ok(()) => {
                    {
                        let mut state = write_state(&state);
                        // A confirmation that raced the subscribe stays tied to
                        // the ledger entry, not to the attempt guard.
                        let confirmed = state.in_flight.get(&name).copied().unwrap_or(false);
                        state.subscribed.insert(
                            name.clone(),
                            SubscriptionEntry {
                                last_used: doggy_dns_basic::time::unix_now_secs(),
                                confirmed,
                            },
                        );
                    }
                    tracing::info!("asked the nacos client to subscribe service '{}'", name);
                }
                // Defensive. The SDK's `subscribe` registers the listener and
                // its own retry task, then swallows the request error and returns
                // `Ok(())`. Its initial request now fails fast while disconnected, but
                // the retry task remains armed. If a version does hand a failure back,
                // the name stays out of the ledger and the next query asks again.
                Err(e) => {
                    tracing::warn!(
                        "nacos subscribe of service '{}' failed: {}; the next query asks again",
                        name,
                        e
                    );
                }
            }
        });
        true
    }
}

impl NacosServiceWatcher {
    /// Unsubscribe names that have not been queried for
    /// [`NACOS_SUBSCRIPTION_IDLE_TTL`]. Each name is marked retiring first so
    /// a concurrent first query cannot resubscribe before the SDK
    /// unsubscribe finishes; the next query after that confirms and
    /// subscribes the name again.
    async fn sweep_idle_subscriptions(&self) {
        if self.backoff.is_failing() {
            tracing::debug!("skipping nacos subscription sweep while the server is failing");
            return;
        }
        if !self.subscriptions.over_sweep_threshold() {
            return;
        }
        let now = doggy_dns_basic::time::unix_now_secs();
        // `touch` only writes once per sweep interval, so the ledger timestamp
        // can trail the real last query by up to that interval. Add the
        // interval as grace so a name is never unsubscribed before the full idle TTL.
        let idle_secs = i64::try_from(NACOS_SUBSCRIPTION_IDLE_TTL.as_secs()).unwrap_or(i64::MAX);
        let threshold = idle_secs.saturating_add(SUBSCRIPTION_TOUCH_INTERVAL_SECS);
        let expired = self
            .subscriptions
            .take_idle(now, threshold, SWEEP_UNSUBSCRIBE_BATCH);
        let mut pending = expired.into_iter();
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            while tasks.len() < SWEEP_UNSUBSCRIBE_CONCURRENCY {
                let Some(service) = pending.next() else {
                    break;
                };
                let guard = self.subscriptions.retiring_guard(service.clone());
                let naming_service = Arc::clone(&self.naming_service);
                let group = self.group.clone();
                let listener = Arc::clone(&self.listener);
                tasks.spawn(async move {
                    let _guard = guard;
                    let unsubscribe = naming_service.unsubscribe(
                        service.clone(),
                        Some(group),
                        Vec::new(),
                        listener,
                    );
                    match bounded_call(NACOS_LOOKUP_TIMEOUT, unsubscribe).await {
                        Ok(()) => {
                            tracing::debug!(service = %service, "unsubscribed idle nacos service");
                        }
                        Err(CallFailure::Timeout) => {
                            tracing::warn!(
                                service = %service,
                                "timed out unsubscribing idle nacos service"
                            );
                        }
                        Err(CallFailure::Sdk(error)) => {
                            tracing::warn!(
                                service = %service,
                                error = %error,
                                "failed to unsubscribe idle nacos service"
                            );
                        }
                    }
                });
            }
            if tasks.is_empty() || tasks.join_next().await.is_none() {
                break;
            }
        }
    }
}

pub(super) fn spawn_subscription_sweeper(watcher: std::sync::Weak<NacosServiceWatcher>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(NACOS_SUBSCRIPTION_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick fires immediately; skip it so startup does no work.
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(watcher) = watcher.upgrade() else {
                break;
            };
            watcher.sweep_idle_subscriptions().await;
        }
    });
}

#[cfg(test)]
mod tests;
