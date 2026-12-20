use crate::authority::{CatalogAnswer, ServiceCatalog};
use crate::bounded::{CallFailure, bounded_call};
use dashmap::mapref::entry::Entry;
use dashmap::{DashMap, DashSet};
use doggy_dns_basic::PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS;
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder, ServiceInstance,
};
use nacos_sdk::api::props::ClientProps;
use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub use crate::backoff::{FailureBackoff, NACOS_FAILURE_BACKOFF, NACOS_FAILURE_THRESHOLD};
pub use crate::filter::ServiceFilter;
pub use crate::instances::{CachedInstance, cache_hit_of, usable_instances};

/// How long one call that reaches Nacos may wait before it answers SERVFAIL.
///
/// The SDK retries a dead connection in the background and leaves a request
/// pending until the connection returns, which is longer than any DNS client
/// waits. The bound turns that wait into an answer the client can act on.
///
/// It is a per-call bound, not a per-query one: a query that first reads the
/// client's cache and then asks the server gets both budgets, so its worst case
/// is [`NACOS_CACHE_READ_TIMEOUT`] plus this.
pub const NACOS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the client's own view may take to answer.
///
/// A name the cache holds answers in microseconds: it is a map read and a clone.
/// When the name is *not* held and the connection is not ready, the SDK's initial
/// subscribe now fails fast and falls back to its cache. A ready connection can
/// still accept the request and never answer, so this bound cuts off that round
/// trip. The SDK's cache-miss subscribe path registers its retry task, so the cache
/// can be filled after reconnect. This watcher arms its subscription only after
/// a cache hit or server confirmation, in a spawned task; a timed-out first read
/// can therefore remain outside the ledger.
pub const NACOS_CACHE_READ_TIMEOUT: Duration = Duration::from_millis(50);

/// How long a subscribed name may stay unqueried before the periodic sweep
/// unsubscribes it and drops its ledger entry. A later query re-confirms the
/// name against the server and subscribes it again.
pub const NACOS_SUBSCRIPTION_IDLE_TTL: Duration = Duration::from_secs(900);

/// How often the background sweeper looks for idle subscriptions.
pub const NACOS_SUBSCRIPTION_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Keep the idle timestamp within one sweep interval without taking a write
/// lock on every query for a hot service.
const SUBSCRIPTION_TOUCH_INTERVAL_SECS: i64 = 60;

/// Which source a query reads first, and what it may fall back to.
///
/// The three inputs are everything the watcher knows about the name and about
/// Nacos: whether this process registered a subscription for the name, whether
/// the registry has ever answered it, and whether the failure window is open.
/// Keeping that as a table rather than as branches spread across the call sites
/// is what lets the rules be read - and tested - as one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryEntry {
    /// The name is subscribed: read the client's cache. Pushes keep it current, so
    /// it is the freshest source there is, and it answers locally even while the
    /// registry is down. A name whose entry has not been written yet is the one
    /// case where this read reaches the server, and it keeps the full
    /// [`NACOS_LOOKUP_TIMEOUT`] for that.
    ClientCache,
    /// Not subscribed, and the registry has never answered this process: the
    /// client's cache first. An entry it holds answers a start-up outage; an empty
    /// list is not served, so the name still gets its server confirmation.
    CacheFirst,
    /// Not subscribed, and the registry does answer: ask it, and read the client's
    /// cache only after that call failed. A disk-loaded entry is not evidence
    /// about a name this process has never confirmed, and serving it ahead of a
    /// live server would hold the previous run's addresses for a TTL.
    ServerFirst,
    /// Not subscribed and the failure window is open: the client's cache is the
    /// only source, and a name it does not hold is refused without waiting on the
    /// registry.
    CacheOnly,
}

/// The table behind [`QueryEntry`]. See the variants for what each state means
/// and why it reads what it reads.
pub fn entry_of(ledgered: bool, ever_confirmed: bool, window_open: bool) -> QueryEntry {
    if ledgered {
        QueryEntry::ClientCache
    } else if window_open {
        QueryEntry::CacheOnly
    } else if ever_confirmed {
        QueryEntry::ServerFirst
    } else {
        QueryEntry::CacheFirst
    }
}

/// The listener a subscription carries.
///
/// No data flows through it: the SDK's emitter writes the client's naming cache
/// before it notifies anyone, and DNS reads that cache directly. A listener is
/// still required by `NamingService::subscribe`, and its presence keeps the SDK
/// from dropping the change notification with "the key ... is not subscribed".
struct NoopListener;

impl NamingEventListener for NoopListener {
    fn event(&self, _event: Arc<NamingChangeEvent>) {}
}

/// Answers from the Nacos client's own naming cache.
///
/// No instance data is kept here. A name this process has already subscribed is
/// read with `get_all_instances(subscribe = true)`, which the SDK answers from
/// its naming cache when it has an entry; because the name was subscribed when
/// it entered the ledger, pushes keep that cache current — including a push that
/// removes the last instance, which reaches DNS on the next query.
///
/// The first query for a name asks the server (`subscribe = false`) unless the
/// registry has not answered this process yet. Neither an entry the client loaded
/// from disk nor the absence of one is evidence about a name this process has
/// never confirmed. But while no reply has ever arrived, the confirmation has
/// nothing to give and the client's own view is what stands between a start-up
/// outage and SERVFAIL for every name — so there the cache is read first,
/// briefly, and an empty list is still not served. [`entry_of`] is the table of
/// those rules.
///
/// A call that reaches the server and fails, or one that outlives the bound, is
/// counted by [`FailureBackoff`]; the window it opens leaves the client's cache as
/// the only source for names not yet subscribed.
///
/// A query maps to a service name under one of the configured zones: every
/// label above `<service>.<zone>` is part of the service name. The namespace
/// and group are client configuration, not DNS labels, and are never matched
/// against the query name.
pub struct NacosServiceWatcher {
    naming_service: Arc<NamingService>,
    group: String,
    filter: ServiceFilter,
    listener: Arc<dyn NamingEventListener>,
    subscriptions: SubscriptionLedger,
    /// Consecutive failures of the calls that actually reach Nacos.
    backoff: FailureBackoff,
}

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

    pub(crate) fn finish_retiring(&self, service: &str) {
        self.retiring.remove(service);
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
        if self.subscribed.len() + self.in_flight.len() > self.limit {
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
    pub async fn new(
        server_addr: &str,
        namespace: &str,
        group: &str,
        filter: ServiceFilter,
        max_subscriptions: usize,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            max_subscriptions > 0,
            "nacos max_subscriptions must be greater than 0"
        );
        let props = ClientProps::new()
            .server_addr(server_addr)
            .namespace(namespace)
            .app_name(doggy_dns_plugin::APP_NAME)
            // A service whose last instance disappears must reach the cache: with
            // the SDK's empty-push protection on, that push is dropped and the
            // stale address keeps being served until something else changes.
            .naming_push_empty_protection(false)
            // Load the client's naming cache from disk at start-up. What a loaded
            // entry answers is a name the registry has not been reached yet, so it
            // is the emergency view — never a substitute for the confirmation a
            // live server gives afterwards. It also keeps a Nacos outage at boot
            // from failing the build (the client retries in the background).
            .naming_load_cache_at_start(true);

        let naming_service = NamingServiceBuilder::new(props).build().await?;

        let watcher = Arc::new(Self {
            naming_service: Arc::new(naming_service),
            group: group.to_string(),
            filter,
            listener: Arc::new(NoopListener),
            subscriptions: SubscriptionLedger::with_limit(max_subscriptions),
            backoff: FailureBackoff::new(),
        });
        spawn_subscription_sweeper(Arc::downgrade(&watcher));
        Ok(watcher)
    }

    /// How many names this process has subscribed to, for the control plane's
    /// plugin-level live signal.
    pub fn subscribed_count(&self) -> usize {
        self.subscriptions.count()
    }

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
        for service in expired {
            let unsubscribe = self.naming_service.unsubscribe(
                service.clone(),
                Some(self.group.clone()),
                Vec::new(),
                Arc::clone(&self.listener),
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
            self.subscriptions.finish_retiring(&service);
        }
    }
}

fn spawn_subscription_sweeper(watcher: std::sync::Weak<NacosServiceWatcher>) {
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

impl ServiceCatalog for NacosServiceWatcher {
    /// What this process reads to answer for `service`, chosen by [`entry_of`].
    ///
    /// Bounded four ways: [`ServiceFilter`] has to select the name, the subscribed
    /// ledger keeps a `subscribe` call off the steady-state path, every call that
    /// reaches Nacos is capped at [`NACOS_LOOKUP_TIMEOUT`] and every cache read
    /// taken instead of a call at [`NACOS_CACHE_READ_TIMEOUT`], and while the
    /// [`FailureBackoff`] window is open a name the client cache does not hold is
    /// refused outright. The group and namespace are client configuration, not
    /// DNS labels: every label above the matched zone is the service name, and
    /// this client only ever asks the one pair it was built with.
    async fn instances(&self, service: &str) -> CatalogAnswer {
        if !self.filter.is_selected(service) {
            tracing::debug!(
                "nacos service '{}' left unsubscribed: the service filter did not select it",
                service
            );
            return CatalogAnswer::Unknown;
        }

        let now = doggy_dns_basic::time::unix_now_secs();
        self.subscriptions.touch(service, now);
        let entry = entry_of(
            self.subscriptions.is_confirmed(service),
            self.backoff.ever_confirmed(),
            self.backoff.is_open(now),
        );

        match entry {
            // Subscribed: the cache is the freshest source, so an outage does not
            // make it worth cutting off.
            QueryEntry::ClientCache => self.read_client_cache(service).await,
            // Nothing has ever come back from the registry, so the client's own
            // view is the only thing that can answer quickly - and a name it does
            // not hold still gets its required confirmation.
            QueryEntry::CacheFirst => match self.answer_from_cache(service).await {
                Some(answer) => answer,
                None => self.answer_from_server(service).await,
            },
            // The registry answers, so it is asked; the client's cache only gets a
            // say once that call has failed.
            QueryEntry::ServerFirst => match self.answer_from_server(service).await {
                CatalogAnswer::Unavailable => self
                    .answer_from_cache(service)
                    .await
                    .unwrap_or(CatalogAnswer::Unavailable),
                answer => answer,
            },
            // The window is open and the name is not subscribed: nothing is worth
            // a wait on the registry, and what the client holds is all there is.
            QueryEntry::CacheOnly => match self.answer_from_cache(service).await {
                Some(answer) => answer,
                None => {
                    tracing::debug!(
                        "nacos backoff window open and the client cache does not hold '{}'; answering SERVFAIL without waiting on the registry",
                        service
                    );
                    CatalogAnswer::Unavailable
                }
            },
        }
    }
}

impl NacosServiceWatcher {
    /// Ask the server for `service`, then answer from its own list.
    ///
    /// The confirmation is the rule that keeps a name this process has never seen
    /// from being answered by absence: only the server can tell "unknown service"
    /// apart from "the fetch failed", and only `subscribe = false` reports the
    /// failure. A name that gets here and answers is therefore served from the
    /// server's own list, and the reply is what credits the registry for
    /// [`entry_of`] from then on.
    /// Parse `instances` once per SDK snapshot and return its usable entries.
    ///
    /// The memo is valid only while the SDK hands back the same `Arc` snapshot;
    /// a push replaces that allocation and the next query reparses. Entries are
    /// kept only for ledgered names and dropped when the sweep unsubscribes or
    /// a subscribe attempt fails or is cancelled.
    fn parsed_answer(
        &self,
        service: &str,
        instances: &Arc<Vec<ServiceInstance>>,
    ) -> Option<CatalogAnswer> {
        self.subscriptions.parsed_answer(service, instances)
    }

    async fn answer_from_server(&self, service: &str) -> CatalogAnswer {
        let confirmed = match bounded_call(
            NACOS_LOOKUP_TIMEOUT,
            self.query_naming_service(service, false),
        )
        .await
        {
            Ok(instances) => instances,
            Err(failure) => {
                match failure {
                    CallFailure::Sdk(e) => {
                        tracing::warn!(
                            "nacos could not confirm service '{}': {}; answering SERVFAIL so a failure is not negative-cached as NXDOMAIN",
                            service,
                            e
                        );
                    }
                    CallFailure::Timeout => {
                        tracing::warn!(
                            "nacos did not confirm service '{}' within {:?}; answering SERVFAIL so a hang is not negative-cached as NXDOMAIN",
                            service,
                            NACOS_LOOKUP_TIMEOUT
                        );
                    }
                }
                self.record_remote_failure();
                return CatalogAnswer::Unavailable;
            }
        };
        // A reply is evidence the server answers, which is what the counter and
        // any window are measuring.
        self.backoff.record_success();

        // The answer is the server's own list, so it stands whether or not the
        // background subscribe below eventually succeeds.
        self.subscribe_name(service);
        self.subscriptions.confirm(service);

        self.parsed_answer(service, &confirmed)
            .unwrap_or(CatalogAnswer::Unknown)
    }

    /// What the client's own view answers for `service` right now, if anything.
    ///
    /// [`NACOS_CACHE_READ_TIMEOUT`] is the whole budget. A successful read never
    /// counts a failure: a cache that has nothing to say says nothing about the
    /// server. An SDK error is also only a miss here — the caller either confirms
    /// through the server next or is already backing off. Counting it would keep
    /// re-stamping an open window instead of letting it expire. The caller decides
    /// what a `None` means - ask the server, or refuse.
    ///
    /// A hit is what arms the subscription. `get_all_instances` returns a cached
    /// entry before a new subscribe request is sent, so without the call below a
    /// disk-loaded entry would never be refreshed by a push or the polling updater,
    /// and the name would stay out of the ledger to be probed again on every query.
    /// The subscribe itself runs in the background: a cache answer never waits
    /// for a registry round trip.
    async fn answer_from_cache(&self, service: &str) -> Option<CatalogAnswer> {
        if self.subscriptions.is_retiring(service) {
            return None;
        }
        if !self.subscriptions.contains(service) {
            let already_in_flight = self.subscriptions.is_in_flight(service);
            // `get_all_instances(subscribe = true)` subscribes the SDK on a
            // cache miss, which would bypass the ledger and grow the SDK's
            // listeners and retry tasks without bound. Reserve the name in the
            // ledger first and skip the cache when the ledger is full.
            self.subscribe_name(service);
            if already_in_flight {
                return None;
            }
            if !self.subscriptions.contains(service) && !self.subscriptions.is_in_flight(service) {
                return None;
            }
        }
        let instances = match bounded_call(
            NACOS_CACHE_READ_TIMEOUT,
            self.query_naming_service(service, true),
        )
        .await
        {
            Ok(instances) => instances,
            Err(CallFailure::Sdk(e)) => {
                tracing::debug!(
                    "the nacos client could not read service '{}': {}",
                    service,
                    e
                );
                return None;
            }
            Err(CallFailure::Timeout) => return None,
        };

        let hit = self.parsed_answer(service, &instances);
        if hit.is_some() {
            self.subscriptions.confirm(service);
            self.subscribe_name(service);
        }
        hit
    }

    /// Ask the SDK for `service`, reading its naming cache first when
    /// `subscribe` is set.
    ///
    /// `subscribe = false` is the only shape nacos-sdk has that always reports a
    /// failed request: it forwards the error straight out of `request_to_server`,
    /// touching neither the cache nor the subscription registry, which is what
    /// makes the answer a confirmation.
    ///
    /// With `subscribe = true` the SDK returns a usable cached snapshot when it
    /// holds the name, including a valid empty snapshot (`Some(empty)`). When it
    /// does not, it subscribes the name. The initial subscribe fails fast while
    /// the connection is not ready and falls back to cache; with no usable cache
    /// entry the original error is returned. A ready connection can still wait
    /// for its first reply, which is why every caller bounds this call rather
    /// than trusting it to be local.
    ///
    /// The list comes back as an `Arc`: the cache hands out the snapshot it
    /// already holds rather than a copy of it, so a cache hit costs a pointer
    /// bump instead of a deep clone of every instance.
    async fn query_naming_service(
        &self,
        service: &str,
        subscribe: bool,
    ) -> Result<Arc<Vec<ServiceInstance>>, nacos_sdk::api::error::Error> {
        self.naming_service
            .get_all_instances(service, Some(self.group.clone()), vec![], subscribe)
            .await
    }

    /// The client cache's own answer for a name this process subscribed.
    ///
    /// A ledgered name is read locally in the common case, but the cache only ever
    /// gets an entry from a push or the polling updater, so a name subscribed
    /// moments ago can still miss; the SDK then re-fetches inline, which is a call
    /// that reaches Nacos and is bounded and counted like any other.
    async fn read_client_cache(&self, service: &str) -> CatalogAnswer {
        let instances = match bounded_call(
            NACOS_LOOKUP_TIMEOUT,
            self.query_naming_service(service, true),
        )
        .await
        {
            Ok(instances) => instances,
            Err(CallFailure::Sdk(e)) => {
                tracing::warn!(
                    "failed to read the nacos client cache for subscribed service '{}': {}; answering SERVFAIL",
                    service,
                    e
                );
                self.record_remote_failure();
                return CatalogAnswer::Unavailable;
            }
            Err(CallFailure::Timeout) => {
                tracing::warn!(
                    "the nacos client did not answer for subscribed service '{}' within {:?}; answering SERVFAIL",
                    service,
                    NACOS_LOOKUP_TIMEOUT
                );
                self.record_remote_failure();
                return CatalogAnswer::Unavailable;
            }
        };

        self.parsed_answer(service, &instances)
            .unwrap_or(CatalogAnswer::Unknown)
    }

    /// Arm the subscription for `service` without waiting on it.
    ///
    /// `NamingService::subscribe` can issue a registry request through the
    /// SDK's `ensure_subscribed`, so the query path only spawns the work on
    /// the current runtime. The ledger is updated inside that task only after
    /// the subscribe succeeds, which means the next query reads the client's
    /// cache only once the subscription really exists; a query that races
    /// ahead takes whichever path [`entry_of`] gives an unledgered name. The
    /// in-flight set keeps concurrent answers for the same name from spawning
    /// duplicate attempts.
    fn subscribe_name(&self, service: &str) {
        self.subscriptions.arm(service, || {
            let naming_service = Arc::clone(&self.naming_service);
            let group = self.group.clone();
            let listener = Arc::clone(&self.listener);
            let name = service.to_string();
            async move {
                naming_service
                    .subscribe(name, Some(group), vec![], listener)
                    .await
            }
        });
    }

    /// Count one failure of a call that reached Nacos, and say so when that
    /// failure opened the backoff window.
    ///
    /// Only failures are counted here, never cache reads: an answer served from
    /// the client's cache says nothing about whether the server is up. The
    /// per-query cause is logged by the caller; this is the one line that says
    /// what happens next.
    fn record_remote_failure(&self) {
        let now = doggy_dns_basic::time::unix_now_secs();
        if self.backoff.record_failure(now) {
            tracing::warn!(
                "nacos remote failures have reached the {NACOS_FAILURE_THRESHOLD}-in-a-row threshold; holding {NACOS_FAILURE_BACKOFF:?} before asking about a new name again. Names already subscribed, and any the client cache holds, keep answering from it; the rest get SERVFAIL."
            );
        }
    }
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
        ledger.finish_retiring("old");
        ledger.finish_retiring("edge");
        assert!(!ledger.is_retiring("old"));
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
