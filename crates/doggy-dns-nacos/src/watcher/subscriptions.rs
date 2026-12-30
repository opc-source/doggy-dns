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
        // Scan under the shared read lock so a large ledger does not block
        // query lookups; the exclusive lock only removes candidates that are
        // still idle, rechecking timestamps a concurrent query may have moved.
        let candidates: Vec<String> = {
            let state = self.read();
            state
                .subscribed
                .iter()
                .filter(|(_, entry)| idle(entry.last_used))
                .map(|(name, _)| name.clone())
                .collect()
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
mod tests {
    use super::*;

    fn subscribe(ledger: &SubscriptionLedger, service: &str, last_used: i64, confirmed: bool) {
        ledger.lock().subscribed.insert(
            service.to_string(),
            SubscriptionEntry {
                last_used,
                confirmed,
            },
        );
    }

    #[tokio::test]
    async fn subscription_ledger_is_bounded() {
        assert_eq!(
            SubscriptionLedger::default().lock().limit,
            PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS
        );
        let ledger = SubscriptionLedger::with_limit(8);
        let mut armed = 0usize;
        for index in 0..16 {
            let name = format!("svc-{index}");
            if ledger.arm(&name, || async { Ok::<(), &'static str>(()) }) {
                armed += 1;
            }
        }
        assert_eq!(armed, 8);
        assert!(!ledger.arm("overflow", || async { Ok::<(), &'static str>(()) }));
        assert_eq!(ledger.lock().occupied(), 8);
    }

    #[test]
    fn idle_eviction_can_be_bounded_per_sweep() {
        let ledger = SubscriptionLedger::with_limit(8);
        for index in 0..5 {
            subscribe(&ledger, &format!("svc-{index}"), 10, false);
        }
        let first = ledger.take_idle(100, 50, 2);
        assert_eq!(first.len(), 2);
        assert_eq!(ledger.lock().occupied(), 5);
        let second = ledger.take_idle(100, 50, 10);
        assert_eq!(second.len(), 3);
        assert_eq!(
            ledger.lock().occupied(),
            5,
            "retiring names keep their slots"
        );
    }

    #[test]
    fn idle_subscriptions_are_removed_and_retired() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "old", 10, false);
        subscribe(&ledger, "fresh", 100, false);
        subscribe(&ledger, "edge", 50, false);

        let expired = ledger.take_idle(100, 50, usize::MAX);
        assert!(expired.contains(&"old".to_string()));
        assert!(expired.contains(&"edge".to_string()));
        assert!(!expired.contains(&"fresh".to_string()));
        assert!(!ledger.contains("old"));
        assert!(ledger.contains("fresh"));
        assert!(ledger.is_retiring("old"));
        assert!(ledger.is_retiring("edge"));

        // A retiring name cannot be re-armed until its unsubscribe finishes.
        assert!(!ledger.arm("old", || async { Ok::<(), &'static str>(()) }));
        drop(ledger.retiring_guard("old".to_string()));
        drop(ledger.retiring_guard("edge".to_string()));
        assert!(!ledger.is_retiring("old"));
    }

    #[tokio::test]
    async fn retiring_subscriptions_still_occupy_the_limit() {
        let ledger = SubscriptionLedger::with_limit(2);
        subscribe(&ledger, "old", 10, true);
        let expired = ledger.take_idle(100, 50, usize::MAX);
        assert_eq!(expired, vec!["old".to_string()]);
        assert!(ledger.is_retiring("old"));

        assert!(ledger.arm("first", || async { Ok::<(), &'static str>(()) }));
        assert!(
            !ledger.arm("second", || async { Ok::<(), &'static str>(()) }),
            "a retiring name still holds its slot until unsubscribe completes"
        );
        assert_eq!(ledger.lock().occupied(), 2);

        drop(ledger.retiring_guard("old".to_string()));
        assert!(ledger.arm("second", || async { Ok::<(), &'static str>(()) }));
    }

    #[test]
    fn retiring_guard_clears_retiring_on_drop() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "old", 10, false);
        subscribe(&ledger, "edge", 10, false);
        let expired = ledger.take_idle(100, 50, usize::MAX);
        assert!(expired.contains(&"old".to_string()));
        let guard = ledger.retiring_guard("old".to_string());
        drop(guard);
        assert!(!ledger.is_retiring("old"));
        assert!(ledger.is_retiring("edge"));
    }

    #[test]
    fn sweep_runs_only_above_a_quarter_of_the_cap() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "svc-0", 10, false);
        subscribe(&ledger, "svc-1", 10, false);
        assert!(!ledger.over_sweep_threshold());
        subscribe(&ledger, "svc-2", 10, false);
        assert!(ledger.over_sweep_threshold());
    }

    #[test]
    fn sweep_threshold_counts_in_flight_slots() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "svc-0", 10, false);
        subscribe(&ledger, "svc-1", 10, false);
        assert!(!ledger.over_sweep_threshold());
        ledger.lock().in_flight.insert("svc-2".to_string(), false);
        assert!(
            ledger.over_sweep_threshold(),
            "in-flight attempts occupy ledger slots"
        );
    }

    #[test]
    fn unconfirmed_subscriptions_need_a_confirmed_answer() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "probe", 10, false);
        assert!(!ledger.is_confirmed("probe"));
        ledger.confirm("probe");
        assert!(ledger.is_confirmed("probe"));
        assert_eq!(
            ledger.take_idle(10_000, 900, usize::MAX),
            vec!["probe".to_string()]
        );
        assert!(!ledger.is_confirmed("probe"));
    }

    #[test]
    fn an_in_flight_confirmation_is_kept_until_the_attempt_ends() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.lock().in_flight.insert("probe".to_string(), false);
        ledger.confirm("probe");
        let state = ledger.lock();
        assert!(state.in_flight.get("probe").is_some_and(|pending| *pending));
        assert!(!state.subscribed.contains_key("probe"));
    }

    #[test]
    fn cache_probe_stays_open_while_a_subscription_is_in_flight() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.lock().in_flight.insert("order".to_string(), false);
        let allowed = ledger.arm_cache_probe("order", || {
            assert!(
                !ledger.arm("order", || async { Ok::<(), &'static str>(()) }),
                "an in-flight name must not spawn a duplicate attempt"
            );
        });
        assert!(allowed);
        assert!(ledger.is_in_flight("order"));
    }

    #[test]
    fn cache_probe_refuses_a_new_name_when_the_ledger_is_full() {
        let ledger = SubscriptionLedger::with_limit(1);
        subscribe(&ledger, "old", 0, true);
        let allowed = ledger.arm_cache_probe("new", || {
            assert!(!ledger.arm("new", || async { Ok::<(), &'static str>(()) }));
        });
        assert!(!allowed);
        assert!(!ledger.is_in_flight("new"));
    }

    #[test]
    fn cache_probe_refuses_a_retiring_name_without_arming() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "old", 10, true);
        assert_eq!(
            ledger.take_idle(100, 50, usize::MAX),
            vec!["old".to_string()]
        );
        let armed = std::cell::Cell::new(false);
        let allowed = ledger.arm_cache_probe("old", || armed.set(true));
        assert!(!allowed);
        assert!(
            !armed.get(),
            "a retiring name must not arm a new subscription before its unsubscribe finishes"
        );
    }

    #[tokio::test]
    async fn in_flight_confirmation_survives_subscribe_success() {
        let ledger = Arc::new(SubscriptionLedger::with_limit(8));
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        assert!(ledger.arm("probe", || async move {
            let _ = wait.await;
            Ok::<(), &'static str>(())
        }));
        ledger.confirm("probe");
        let _ = release.send(());
        for _ in 0..20 {
            if ledger.contains("probe") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(ledger.is_confirmed("probe"));
    }

    #[test]
    fn touching_a_subscription_postpones_eviction() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "active", 10, false);
        let _ = ledger.touch_and_is_confirmed("active", 90);
        assert!(ledger.take_idle(120, 60, usize::MAX).is_empty());
        assert!(ledger.contains("active"));
        assert_eq!(
            ledger.take_idle(150, 60, usize::MAX),
            vec!["active".to_string()]
        );
    }

    #[test]
    fn touch_writes_at_most_once_per_sweep_interval() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "active", 10, false);
        let _ = ledger.touch_and_is_confirmed("active", 20);
        assert_eq!(
            ledger
                .lock()
                .subscribed
                .get("active")
                .map(|entry| entry.last_used),
            Some(10)
        );
        let _ = ledger.touch_and_is_confirmed("active", 70);
        assert_eq!(
            ledger
                .lock()
                .subscribed
                .get("active")
                .map(|entry| entry.last_used),
            Some(70)
        );
        let _ = ledger.touch_and_is_confirmed("active", 75);
        assert_eq!(
            ledger
                .lock()
                .subscribed
                .get("active")
                .map(|entry| entry.last_used),
            Some(70)
        );
    }

    #[test]
    fn touch_and_confirmed_answers_from_one_state_read() {
        let ledger = SubscriptionLedger::with_limit(8);
        assert!(!ledger.touch_and_is_confirmed("missing", 100));
        subscribe(&ledger, "probe", 10, false);
        assert!(!ledger.touch_and_is_confirmed("probe", 100));
        assert_eq!(
            ledger
                .lock()
                .subscribed
                .get("probe")
                .map(|entry| entry.last_used),
            Some(100)
        );
        ledger.confirm("probe");
        assert!(ledger.touch_and_is_confirmed("probe", 130));
        assert_eq!(
            ledger
                .lock()
                .subscribed
                .get("probe")
                .map(|entry| entry.last_used),
            Some(100),
            "the touch granularity is unchanged"
        );
    }

    fn service_instance(ip: &str) -> ServiceInstance {
        ServiceInstance {
            instance_id: None,
            ip: ip.to_string(),
            port: 8080,
            weight: 1.0,
            healthy: true,
            enabled: true,
            ephemeral: true,
            cluster_name: None,
            service_name: None,
            metadata: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn parsed_snapshot_is_reused_only_for_the_same_sdk_allocation() {
        let ledger = SubscriptionLedger::with_limit(8);
        let first = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(ledger.parsed_answer("svc", &first).is_some());
        assert!(
            !ledger.lock().parsed.contains_key("svc"),
            "unledgered names must not populate the memo"
        );
        subscribe(&ledger, "svc", 10, true);
        let CatalogAnswer::Instances(one) = ledger
            .parsed_answer("svc", &first)
            .expect("usable instance")
        else {
            panic!("expected instances");
        };
        let CatalogAnswer::Instances(two) = ledger
            .parsed_answer("svc", &first)
            .expect("cached snapshot")
        else {
            panic!("expected instances");
        };
        assert!(
            Arc::ptr_eq(&one, &two),
            "same SDK snapshot reuses parsed entries"
        );

        let second = Arc::new(vec![service_instance("10.0.0.2")]);
        let CatalogAnswer::Instances(three) =
            ledger.parsed_answer("svc", &second).expect("new snapshot")
        else {
            panic!("expected instances");
        };
        assert_eq!(three[0].ip.to_string(), "10.0.0.2");
        assert!(
            !Arc::ptr_eq(&one, &three),
            "a push replaces the SDK snapshot and forces a reparse"
        );

        {
            let mut state = ledger.lock();
            state.subscribed.remove("svc");
            state.parsed.remove("svc");
        }
        assert!(ledger.parsed_answer("svc", &first).is_some());
        assert!(
            !ledger.lock().parsed.contains_key("svc"),
            "unledgered reads must not repopulate the memo"
        );
    }

    #[test]
    fn parsed_answer_does_not_memoize_a_retired_name() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "probe", 10, true);
        assert_eq!(
            ledger.take_idle(10_000, 900, usize::MAX),
            vec!["probe".to_string()]
        );
        let instances = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(ledger.parsed_answer("probe", &instances).is_some());
        assert!(
            !ledger.lock().parsed.contains_key("probe"),
            "a name retired and unledgered by the sweep must not rebuild the memo"
        );
    }

    #[tokio::test]
    async fn failed_subscribe_drops_the_parsed_snapshot() {
        let ledger = Arc::new(SubscriptionLedger::with_limit(8));
        let instances = Arc::new(vec![service_instance("10.0.0.1")]);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        assert!(ledger.arm("probe", || async move {
            let _ = wait.await;
            Err::<(), &'static str>("boom")
        }));
        assert!(ledger.parsed_answer("probe", &instances).is_some());
        assert!(
            ledger.lock().parsed.contains_key("probe"),
            "an in-flight attempt may use the memo"
        );
        let _ = release.send(());
        for _ in 0..20 {
            if !ledger.is_in_flight("probe") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!ledger.contains("probe"));
        assert!(
            !ledger.lock().parsed.contains_key("probe"),
            "a failed or cancelled attempt must drop its derived memo"
        );
    }

    #[test]
    fn sweeping_a_subscription_drops_its_parsed_snapshot() {
        let ledger = SubscriptionLedger::with_limit(8);
        subscribe(&ledger, "probe", 10, true);
        let instances = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(ledger.parsed_answer("probe", &instances).is_some());
        assert!(ledger.lock().parsed.contains_key("probe"));
        assert_eq!(
            ledger.take_idle(10_000, 900, usize::MAX),
            vec!["probe".to_string()]
        );
        assert!(!ledger.lock().parsed.contains_key("probe"));
    }

    #[test]
    fn arming_an_existing_pending_attempt_keeps_its_confirmation() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.lock().in_flight.insert("probe".to_string(), true);
        assert!(!ledger.arm("probe", || async { Ok::<(), &'static str>(()) }));
        assert!(
            ledger
                .lock()
                .in_flight
                .get("probe")
                .is_some_and(|pending| *pending),
            "a duplicate arm must not clear a pending confirmation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_arms_never_exceed_the_limit_or_duplicate_attempts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ledger = Arc::new(SubscriptionLedger::with_limit(4));
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let armed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for index in 0..16 {
            let ledger = Arc::clone(&ledger);
            let barrier = Arc::clone(&barrier);
            let armed = Arc::clone(&armed);
            handles.push(tokio::spawn(async move {
                let name = format!("svc-{}", index % 8);
                barrier.wait().await;
                if ledger.arm(&name, || async {
                    std::future::pending::<Result<(), &'static str>>().await
                }) {
                    armed.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.await.expect("arm task");
        }

        let state = ledger.lock();
        assert_eq!(
            armed.load(Ordering::SeqCst),
            4,
            "one attempt per name fits the limit exactly"
        );
        assert_eq!(state.in_flight.len(), 4);
        assert!(state.subscribed.is_empty());
        assert_eq!(state.occupied(), 4);
    }
}
