//! Nacos subscription bookkeeping: the bounded ledger, parsed-instance memo
//! and the idle-subscription sweeper.

use crate::authority::CatalogAnswer;
use crate::bounded::{CallFailure, bounded_call};
use crate::instances::{CachedInstance, usable_instances};
use dashmap::mapref::entry::Entry;
use dashmap::{DashMap, DashSet};
use doggy_dns_basic::PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS;
use nacos_sdk::api::naming::ServiceInstance;
use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Default)]
struct ParsedCache {
    entries: DashMap<String, ParsedSnapshot>,
}

struct ParsedSnapshot {
    source: Arc<Vec<ServiceInstance>>,
    usable: Arc<[CachedInstance]>,
}

impl ParsedCache {
    fn answer(
        &self,
        service: &str,
        instances: &Arc<Vec<ServiceInstance>>,
        memoize: bool,
    ) -> Option<CatalogAnswer> {
        if memoize
            && let Some(entry) = self.entries.get(service)
            && Arc::ptr_eq(&entry.source, instances)
        {
            return (!entry.usable.is_empty())
                .then(|| CatalogAnswer::Instances(Arc::clone(&entry.usable)));
        }
        let usable = usable_instances(instances);
        let answer = (!usable.is_empty()).then(|| CatalogAnswer::Instances(Arc::clone(&usable)));
        if memoize {
            self.entries.insert(
                service.to_string(),
                ParsedSnapshot {
                    source: Arc::clone(instances),
                    usable,
                },
            );
        }
        if answer.is_none() {
            tracing::debug!("nacos has no usable instance of '{}'", service);
        }
        answer
    }

    fn remove(&self, service: &str) {
        self.entries.remove(service);
    }
}

/// Named subscriptions and in-flight subscription attempts.
///
/// The SDK offers no way to ask whether a name is subscribed and keeps every
/// listener it is handed, so this ledger is what makes the first answer for a
/// name the only one that subscribes it. It holds no instance data.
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

pub(crate) struct SubscriptionLedger {
    /// Subscribed names with their idle timestamp and confirmation flag. One
    /// map keeps confirmation tied to the subscription's lifetime.
    subscribed: Arc<DashMap<String, SubscriptionEntry>>,
    in_flight: Arc<DashMap<String, bool>>,
    /// Names removed from `subscribed` whose SDK unsubscribe is in flight.
    /// New arms skip them so a resubscribe cannot race the unsubscribe.
    retiring: Arc<DashSet<String>>,
    /// Derived parsed-instance memo, owned by the ledger so its lifetime
    /// matches subscriptions and failed attempts.
    parsed: Arc<ParsedCache>,
    warned_full: AtomicBool,
    limit: usize,
}

impl Default for SubscriptionLedger {
    fn default() -> Self {
        Self {
            subscribed: Arc::default(),
            in_flight: Arc::default(),
            retiring: Arc::default(),
            parsed: Arc::new(ParsedCache::default()),
            warned_full: AtomicBool::new(false),
            limit: PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS,
        }
    }
}

impl SubscriptionLedger {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }
}

/// Clears a name's retiring mark when its unsubscribe task ends for any reason.
pub(crate) struct RetiringGuard {
    retiring: Arc<DashSet<String>>,
    service: String,
}

impl Drop for RetiringGuard {
    fn drop(&mut self) {
        self.retiring.remove(&self.service);
    }
}

/// Removes a name from the in-flight set when its task ends for any reason,
/// including a panic or an aborted task, so a failed attempt can be retried.
struct InFlightGuard {
    in_flight: Arc<DashMap<String, bool>>,
    subscribed: Arc<DashMap<String, SubscriptionEntry>>,
    parsed: Arc<ParsedCache>,
    service: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight.remove(&self.service);
        if !self.subscribed.contains_key(&self.service) {
            self.parsed.remove(&self.service);
        }
    }
}

impl SubscriptionLedger {
    pub(crate) fn contains(&self, service: &str) -> bool {
        self.subscribed.contains_key(service)
    }

    /// Reserve a subscription slot before a client-cache read may subscribe the
    /// SDK, and report whether the read may proceed. A name already subscribing
    /// stays readable; a full ledger refuses a new name.
    pub(crate) fn arm_cache_probe(&self, service: &str, arm: impl FnOnce()) -> bool {
        if self.contains(service) {
            return true;
        }
        arm();
        self.contains(service) || self.is_in_flight(service)
    }

    pub(crate) fn count(&self) -> usize {
        self.subscribed.len()
    }

    /// Idle eviction runs only after the ledger exceeds a quarter of its cap,
    /// so a lightly loaded process never churns subscriptions.
    pub(crate) fn over_sweep_threshold(&self) -> bool {
        self.subscribed.len() > self.limit / 4
    }

    pub(crate) fn is_in_flight(&self, service: &str) -> bool {
        self.in_flight.contains_key(service)
    }

    pub(crate) fn is_retiring(&self, service: &str) -> bool {
        self.retiring.contains(service)
    }

    pub(crate) fn is_confirmed(&self, service: &str) -> bool {
        self.subscribed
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
        let memoize = self.contains(service) || self.is_in_flight(service);
        self.parsed.answer(service, instances, memoize)
    }

    /// Mark a subscription as backed by a confirmed answer. A pre-armed cache
    /// probe stays unconfirmed until this is called.
    pub(crate) fn confirm(&self, service: &str) {
        if let Some(mut entry) = self.subscribed.get_mut(service) {
            entry.confirmed = true;
        } else if let Some(mut pending) = self.in_flight.get_mut(service) {
            *pending = true;
        }
    }

    /// Refresh a subscribed name's last-used time.
    ///
    /// The idle sweep only needs sweep-interval granularity, so a hot name
    /// checks with a read lock and upgrades to a write only once per interval.
    pub(crate) fn touch(&self, service: &str, now: i64) {
        let Some(last_used) = self.subscribed.get(service) else {
            return;
        };
        let stale = now.saturating_sub(last_used.last_used) >= SUBSCRIPTION_TOUCH_INTERVAL_SECS;
        drop(last_used);
        if !stale {
            return;
        }
        if let Some(mut entry) = self.subscribed.get_mut(service)
            && now > entry.last_used
        {
            entry.last_used = now;
        }
    }

    /// Remove names idle for at least `idle_ttl_secs`, marking them retiring
    /// until the SDK unsubscribe finishes.
    pub(crate) fn take_idle(&self, now: i64, idle_ttl_secs: i64) -> Vec<String> {
        let idle = |last_used: i64| now.saturating_sub(last_used) >= idle_ttl_secs;
        let candidates: Vec<String> = self
            .subscribed
            .iter()
            .filter(|entry| idle(entry.value().last_used))
            .map(|entry| entry.key().clone())
            .collect();
        let mut expired = Vec::with_capacity(candidates.len());
        for name in candidates {
            // Mark retiring before removing so a concurrent first query cannot
            // arm a new subscription and race the unsubscribe.
            if !self.retiring.insert(name.clone()) {
                continue;
            }
            if self
                .subscribed
                .remove_if(&name, |_, entry| idle(entry.last_used))
                .is_some()
            {
                self.parsed.remove(&name);
                expired.push(name);
            } else {
                self.retiring.remove(&name);
            }
        }
        if !expired.is_empty() {
            self.warned_full.store(false, Ordering::Release);
        }
        expired
    }

    /// Clear a name's retiring mark when the guard drops, so an aborted or
    /// cancelled sweep cannot leave it permanently unsubscribable.
    pub(crate) fn retiring_guard(&self, service: String) -> RetiringGuard {
        RetiringGuard {
            retiring: Arc::clone(&self.retiring),
            service,
        }
    }

    /// Start `call` on the current Tokio runtime and record `service` in the
    /// ledger only after it succeeds.
    ///
    /// The DNS query path calls this without awaiting the SDK: `subscribe`
    /// reaches the registry, so waiting for it would put the SDK's timeout on
    /// the query path. A name already subscribed or already in flight is
    /// ignored, which keeps one query's background work from multiplying
    /// under load. The returned flag says whether a new attempt was spawned.
    pub(crate) fn arm<F, E>(&self, service: &str, call: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: Display + Send + 'static,
    {
        // Check with the borrowed `&str` first: in steady state the name is
        // already subscribed, and this avoids allocating a `String` per query.
        if self.subscribed.contains_key(service)
            || self.in_flight.contains_key(service)
            || self.retiring.contains(service)
        {
            return false;
        }
        match self.in_flight.entry(service.to_string()) {
            Entry::Occupied(_) => return false,
            Entry::Vacant(slot) => {
                slot.insert(false);
            }
        }
        // Re-check after reserving so concurrent first queries cannot push the
        // combined set past the limit; a reservation that loses the race is
        // withdrawn before any subscription work is spawned.
        if self.subscribed.len() + self.in_flight.len() + self.retiring.len() > self.limit {
            self.in_flight.remove(service);
            self.parsed.remove(service);
            if !self.warned_full.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    limit = self.limit,
                    "nacos subscription ledger is full; new services resolve from server confirmations without being subscribed"
                );
            }
            return false;
        }
        let name = service.to_string();
        let guard = InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            subscribed: Arc::clone(&self.subscribed),
            parsed: Arc::clone(&self.parsed),
            service: name.clone(),
        };
        // A previous registration may have finished between the two set operations.
        if self.subscribed.contains_key(service) {
            return false;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "could not arm the nacos subscription for service '{}': no Tokio runtime is active",
                name
            );
            return false;
        };
        let subscribed = Arc::clone(&self.subscribed);
        let in_flight = Arc::clone(&self.in_flight);
        let call = call();
        handle.spawn(async move {
            let _guard = guard;
            match call.await {
                Ok(()) => {
                    subscribed.insert(
                        name.clone(),
                        SubscriptionEntry {
                            last_used: doggy_dns_basic::time::unix_now_secs(),
                            confirmed: false,
                        },
                    );
                    if in_flight.get(&name).is_some_and(|pending| *pending)
                        && let Some(mut entry) = subscribed.get_mut(&name)
                    {
                        entry.confirmed = true;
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
        let expired = self.subscriptions.take_idle(now, threshold);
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

    #[tokio::test]
    async fn subscription_ledger_is_bounded() {
        assert_eq!(
            SubscriptionLedger::default().limit,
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
        assert_eq!(ledger.count() + ledger.in_flight.len(), 8);
    }

    #[test]
    fn idle_subscriptions_are_removed_and_retired() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.subscribed.insert(
            "old".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        ledger.subscribed.insert(
            "fresh".to_string(),
            SubscriptionEntry {
                last_used: 100,
                confirmed: false,
            },
        );
        ledger.subscribed.insert(
            "edge".to_string(),
            SubscriptionEntry {
                last_used: 50,
                confirmed: false,
            },
        );

        let expired = ledger.take_idle(100, 50);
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
        ledger.subscribed.insert(
            "old".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: true,
            },
        );
        let expired = ledger.take_idle(100, 50);
        assert_eq!(expired, vec!["old".to_string()]);
        assert!(ledger.is_retiring("old"));

        assert!(ledger.arm("first", || async { Ok::<(), &'static str>(()) }));
        assert!(
            !ledger.arm("second", || async { Ok::<(), &'static str>(()) }),
            "a retiring name still holds its slot until unsubscribe completes"
        );
        assert_eq!(
            ledger.count() + ledger.in_flight.len() + ledger.retiring.len(),
            2
        );

        drop(ledger.retiring_guard("old".to_string()));
        assert!(ledger.arm("second", || async { Ok::<(), &'static str>(()) }));
    }

    #[test]
    fn retiring_guard_clears_retiring_on_drop() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.subscribed.insert(
            "old".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        ledger.subscribed.insert(
            "edge".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        let expired = ledger.take_idle(100, 50);
        assert!(expired.contains(&"old".to_string()));
        let guard = ledger.retiring_guard("old".to_string());
        drop(guard);
        assert!(!ledger.is_retiring("old"));
        assert!(ledger.is_retiring("edge"));
    }

    #[test]
    fn sweep_runs_only_above_a_quarter_of_the_cap() {
        let ledger = SubscriptionLedger::with_limit(8);
        for index in 0..2 {
            ledger.subscribed.insert(
                format!("svc-{index}"),
                SubscriptionEntry {
                    last_used: 10,
                    confirmed: false,
                },
            );
        }
        assert!(!ledger.over_sweep_threshold());
        ledger.subscribed.insert(
            "svc-2".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        assert!(ledger.over_sweep_threshold());
    }

    #[test]
    fn unconfirmed_subscriptions_need_a_confirmed_answer() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.subscribed.insert(
            "probe".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        assert!(!ledger.is_confirmed("probe"));
        ledger.confirm("probe");
        assert!(ledger.is_confirmed("probe"));
        assert_eq!(ledger.take_idle(10_000, 900), vec!["probe".to_string()]);
        assert!(!ledger.is_confirmed("probe"));
    }

    #[test]
    fn an_in_flight_confirmation_is_kept_until_the_attempt_ends() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.in_flight.insert("probe".to_string(), false);
        ledger.confirm("probe");
        assert!(
            ledger
                .in_flight
                .get("probe")
                .is_some_and(|pending| *pending)
        );
        assert!(ledger.subscribed.get("probe").is_none());
    }

    #[test]
    fn cache_probe_stays_open_while_a_subscription_is_in_flight() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.in_flight.insert("order".to_string(), false);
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
        ledger.subscribed.insert(
            "old".to_string(),
            SubscriptionEntry {
                last_used: 0,
                confirmed: true,
            },
        );
        let allowed = ledger.arm_cache_probe("new", || {
            assert!(!ledger.arm("new", || async { Ok::<(), &'static str>(()) }));
        });
        assert!(!allowed);
        assert!(!ledger.is_in_flight("new"));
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
        ledger.subscribed.insert(
            "active".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        ledger.touch("active", 90);
        assert!(ledger.take_idle(120, 60).is_empty());
        assert!(ledger.contains("active"));
        assert_eq!(ledger.take_idle(150, 60), vec!["active".to_string()]);
    }

    #[test]
    fn touch_writes_at_most_once_per_sweep_interval() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.subscribed.insert(
            "active".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: false,
            },
        );
        ledger.touch("active", 20);
        assert_eq!(
            ledger.subscribed.get("active").expect("present").last_used,
            10
        );
        ledger.touch("active", 70);
        assert_eq!(
            ledger.subscribed.get("active").expect("present").last_used,
            70
        );
        ledger.touch("active", 75);
        assert_eq!(
            ledger.subscribed.get("active").expect("present").last_used,
            70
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
        let cache = ParsedCache::default();
        let first = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(cache.answer("svc", &first, false).is_some());
        assert!(
            cache.entries.get("svc").is_none(),
            "unledgered names must not populate the memo"
        );
        let CatalogAnswer::Instances(one) =
            cache.answer("svc", &first, true).expect("usable instance")
        else {
            panic!("expected instances");
        };
        let CatalogAnswer::Instances(two) =
            cache.answer("svc", &first, true).expect("cached snapshot")
        else {
            panic!("expected instances");
        };
        assert!(
            Arc::ptr_eq(&one, &two),
            "same SDK snapshot reuses parsed entries"
        );

        let second = Arc::new(vec![service_instance("10.0.0.2")]);
        let CatalogAnswer::Instances(three) =
            cache.answer("svc", &second, true).expect("new snapshot")
        else {
            panic!("expected instances");
        };
        assert_eq!(three[0].ip.to_string(), "10.0.0.2");
        assert!(
            !Arc::ptr_eq(&one, &three),
            "a push replaces the SDK snapshot and forces a reparse"
        );

        cache.remove("svc");
        assert!(cache.answer("svc", &first, false).is_some());
        assert!(
            cache.entries.get("svc").is_none(),
            "unledgered reads must not repopulate the memo"
        );
    }

    #[tokio::test]
    async fn failed_subscribe_drops_the_parsed_snapshot() {
        let ledger = Arc::new(SubscriptionLedger::with_limit(8));
        let instances = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(ledger.parsed.answer("probe", &instances, true).is_some());
        assert!(ledger.arm("probe", || async { Err::<(), &'static str>("boom") }));
        for _ in 0..20 {
            if !ledger.is_in_flight("probe") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!ledger.contains("probe"));
        assert!(
            ledger.parsed.entries.get("probe").is_none(),
            "a failed or cancelled attempt must drop its derived memo"
        );
    }

    #[test]
    fn sweeping_a_subscription_drops_its_parsed_snapshot() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.subscribed.insert(
            "probe".to_string(),
            SubscriptionEntry {
                last_used: 10,
                confirmed: true,
            },
        );
        let instances = Arc::new(vec![service_instance("10.0.0.1")]);
        assert!(ledger.parsed_answer("probe", &instances).is_some());
        assert!(ledger.parsed.entries.get("probe").is_some());
        assert_eq!(ledger.take_idle(10_000, 900), vec!["probe".to_string()]);
        assert!(ledger.parsed.entries.get("probe").is_none());
    }

    #[test]
    fn arming_an_existing_pending_attempt_keeps_its_confirmation() {
        let ledger = SubscriptionLedger::with_limit(8);
        ledger.in_flight.insert("probe".to_string(), true);
        assert!(!ledger.arm("probe", || async { Ok::<(), &'static str>(()) }));
        assert!(
            ledger
                .in_flight
                .get("probe")
                .is_some_and(|pending| *pending),
            "a duplicate arm must not clear a pending confirmation"
        );
    }
}
