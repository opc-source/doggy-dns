use crate::authority::{CatalogAnswer, CatalogPeek, ServiceCatalog};
use crate::bounded::{CallFailure, bounded_call};
use crate::client::{NACOS_CLIENT_BUILD_TIMEOUT, build_with_timeout, client_props};
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder, ServiceInstance,
};
use std::sync::Arc;
use std::time::Duration;

pub use crate::backoff::{FailureBackoff, NACOS_FAILURE_BACKOFF, NACOS_FAILURE_THRESHOLD};
pub use crate::filter::ServiceFilter;
pub use crate::instances::{CachedInstance, usable_instances};

mod subscriptions;
pub(crate) use subscriptions::SubscriptionLedger;
use subscriptions::spawn_subscription_sweeper;
pub use subscriptions::{NACOS_SUBSCRIPTION_IDLE_TTL, NACOS_SUBSCRIPTION_SWEEP_INTERVAL};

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

/// Which source a query reads first, and what it may fall back to.
///
/// The three inputs are everything the watcher knows about the name and about
/// Nacos: whether the name is confirmed (subscribed with an answer behind it),
/// whether the registry has ever answered anything, and whether the failure
/// window is open. Keeping that as a table rather than as branches spread
/// across the call sites is what lets the rules be read - and tested - as one
/// statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryEntry {
    /// The name is confirmed: read the client's cache. Pushes keep it current, so
    /// it is the freshest source there is, and it answers locally even while the
    /// registry is down. A name whose entry has not been written yet is the one
    /// case where this read reaches the server, and it keeps the full
    /// [`NACOS_LOOKUP_TIMEOUT`] for that.
    ClientCache,
    /// Not confirmed, and the registry has never answered this process: the
    /// client's cache first. An entry it holds answers a start-up outage; an empty
    /// list is not served, so the name still gets its server confirmation.
    CacheFirst,
    /// Not confirmed, and the registry does answer: ask it, and read the client's
    /// cache only after that call failed. A disk-loaded entry is not evidence
    /// about a name this process has never confirmed, and serving it ahead of a
    /// live server would hold the previous run's addresses for a TTL.
    ServerFirst,
    /// Not confirmed and the failure window is open: read the client's cache
    /// only when the ledger already holds a subscription for the name; any other
    /// name is refused without reading the cache, arming a subscription or
    /// waiting on the registry.
    CacheOnly,
}

/// The table behind [`QueryEntry`]. See the variants for what each state means
/// and why it reads what it reads.
pub fn entry_of(confirmed: bool, ever_confirmed: bool, window_open: bool) -> QueryEntry {
    if confirmed {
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

/// Why a bounded SDK call is being made; drives its budget and whether a
/// failure counts as a remote failure.
#[derive(Debug, Clone, Copy)]
enum CallPurpose {
    /// Confirm a name against the server with `subscribe = false`.
    Confirm,
    /// Read the client cache for a name already in the subscribed ledger.
    SubscribedCache,
    /// Short cache probe; a failure is only a miss and never counts.
    CacheProbe,
}

impl CallPurpose {
    fn subscribe(self) -> bool {
        !matches!(self, Self::Confirm)
    }

    fn bound(self) -> Duration {
        match self {
            Self::CacheProbe => NACOS_CACHE_READ_TIMEOUT,
            Self::Confirm | Self::SubscribedCache => NACOS_LOOKUP_TIMEOUT,
        }
    }

    fn counts_as_remote_failure(self) -> bool {
        !matches!(self, Self::CacheProbe)
    }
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
/// counted by [`FailureBackoff`]; while the window it opens is active, only a
/// name with an active subscription reads the client cache. Every other name is
/// refused without reading the cache, arming a subscription or asking the
/// registry.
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

impl NacosServiceWatcher {
    pub async fn new(
        server_addr: &str,
        namespace: &str,
        group: &str,
        filter: ServiceFilter,
        max_subscriptions: usize,
    ) -> anyhow::Result<Arc<Self>> {
        Self::new_with_auth(
            server_addr,
            namespace,
            group,
            filter,
            max_subscriptions,
            None,
        )
        .await
    }

    pub async fn new_with_auth(
        server_addr: &str,
        namespace: &str,
        group: &str,
        filter: ServiceFilter,
        max_subscriptions: usize,
        auth: Option<(&str, &str)>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::with_cache_dir(
            server_addr,
            namespace,
            group,
            filter,
            max_subscriptions,
            auth,
            None,
        )
        .await
    }

    async fn with_cache_dir(
        server_addr: &str,
        namespace: &str,
        group: &str,
        filter: ServiceFilter,
        max_subscriptions: usize,
        auth: Option<(&str, &str)>,
        cache_dir: Option<std::path::PathBuf>,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            max_subscriptions > 0,
            "nacos max_subscriptions must be greater than 0"
        );
        let (props, auth_enabled) = client_props(server_addr, namespace, auth);
        // A service whose last instance disappears must reach the cache: with
        // the SDK's empty-push protection on, that push is dropped and the
        // stale address keeps being served until something else changes.
        let props = props
            .naming_push_empty_protection(false)
            // Load the client's naming cache from disk at start-up. What a loaded
            // entry answers is a name the registry has not been reached yet, so it
            // is the emergency view — never a substitute for the confirmation a
            // live server gives afterwards. It also keeps a Nacos outage at boot
            // from failing the build (the client retries in the background).
            .naming_load_cache_at_start(true);
        let props = match cache_dir {
            Some(cache_dir) => props.cache_dir(cache_dir),
            None => props,
        };

        let builder = NamingServiceBuilder::new(props);
        let builder = if auth_enabled {
            builder.enable_auth_plugin_http()
        } else {
            builder
        };
        let naming_service = build_with_timeout(
            NACOS_CLIENT_BUILD_TIMEOUT,
            "Nacos NamingService build",
            builder.build(),
        )
        .await?;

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
}

impl ServiceCatalog for NacosServiceWatcher {
    /// What this process reads to answer for `service`, chosen by [`entry_of`].
    ///
    /// Bounded four ways: [`ServiceFilter`] has to select the name, the subscribed
    /// ledger keeps a `subscribe` call off the steady-state path, every call that
    /// reaches Nacos is capped at [`NACOS_LOOKUP_TIMEOUT`] and every cache read
    /// taken instead of a call at [`NACOS_CACHE_READ_TIMEOUT`], and while the
    /// [`FailureBackoff`] window is open a name without an active subscription is
    /// refused outright without reading the cache. The group and namespace are
    /// client configuration, not DNS labels: every label above the matched zone
    /// is the service name, and this client only ever asks the one pair it was
    /// built with.
    async fn instances(&self, service: &str) -> CatalogAnswer {
        if !self.filter.is_selected(service) {
            tracing::debug!(
                "nacos service '{}' left unsubscribed: the service filter did not select it",
                service
            );
            return CatalogAnswer::Unknown;
        }

        let now = doggy_dns_basic::time::unix_now_secs();
        // Touch the idle timestamp and read confirmation under one ledger lock.
        let entry = entry_of(
            self.subscriptions.touch_and_is_confirmed(service, now),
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
            // The window is open and the name is not confirmed: only a name the
            // ledger already subscribed may read the client's cache. Arming a
            // new subscription here would register the SDK's redo task and ask
            // the registry again, which the window exists to stop.
            QueryEntry::CacheOnly => match self.answer_from_quiet_cache(service).await {
                Some(answer) => answer,
                None => {
                    tracing::debug!(
                        "nacos backoff window open and '{}' has no active subscription; answering SERVFAIL without waiting on the registry",
                        service
                    );
                    CatalogAnswer::Unavailable
                }
            },
        }
    }

    async fn peek(&self, service: &str) -> CatalogPeek {
        if !self.filter.is_selected(service) {
            return CatalogPeek::Local(CatalogAnswer::Unknown);
        }
        let now = doggy_dns_basic::time::unix_now_secs();
        // An unsubscribed name in the open backoff window is refused before
        // any cache read, so its outcome is already fixed.
        if self.backoff.is_open(now) && !self.subscriptions.contains(service) {
            return CatalogPeek::Local(CatalogAnswer::Unavailable);
        }
        match self.subscriptions.peek_parsed_answer(service) {
            Some(answer) => CatalogPeek::Cached(answer),
            None => CatalogPeek::Miss,
        }
    }
}

impl NacosServiceWatcher {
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

    /// Ask the server for `service`, then answer from its own list.
    ///
    /// The confirmation is the rule that keeps a name this process has never seen
    /// from being answered by absence: only the server can tell "unknown service"
    /// apart from "the fetch failed", and only `subscribe = false` reports the
    /// failure. A name that gets here and answers is therefore served from the
    /// server's own list, and the reply is what credits the registry for
    /// [`entry_of`] from then on.
    async fn answer_from_server(&self, service: &str) -> CatalogAnswer {
        let Some(confirmed) = self.bounded_query(service, CallPurpose::Confirm).await else {
            return CatalogAnswer::Unavailable;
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
    /// `arm_cache_probe` arms the subscription when the name is new (reserving
    /// its ledger slot before the read), so even a disk-loaded entry is later
    /// refreshed by a push or the polling updater instead of being probed again
    /// on every query. A cache hit confirms the probe. The subscribe itself runs
    /// in the background: a cache answer never waits for a registry round trip.
    async fn answer_from_cache(&self, service: &str) -> Option<CatalogAnswer> {
        if !self
            .subscriptions
            .arm_cache_probe(service, || self.subscribe_name(service))
        {
            return None;
        }
        let hit = self.read_cache_bounded(service).await;
        if hit.is_some() {
            self.subscriptions.confirm(service);
        }
        hit
    }

    /// One bounded client-cache read shared by the two cache answer paths:
    /// timeout and error policy stay in one place, and callers add their own
    /// ledger rules around it.
    async fn read_cache_bounded(&self, service: &str) -> Option<CatalogAnswer> {
        let instances = self.bounded_query(service, CallPurpose::CacheProbe).await?;
        self.parsed_answer(service, &instances)
    }

    /// Cache-only read during the backoff window.
    ///
    /// Unlike [`Self::answer_from_cache`], this never arms a subscription and
    /// requires an active subscribed ledger entry: a name without one would make
    /// `get_all_instances(subscribe = true)` register the SDK's redo task and
    /// attempt a registry request, which the backoff window is meant to stop. An
    /// in-flight or retiring attempt is not an active subscription.
    async fn answer_from_quiet_cache(&self, service: &str) -> Option<CatalogAnswer> {
        if !self.subscriptions.contains(service) {
            return None;
        }
        let hit = self.read_cache_bounded(service).await;
        if hit.is_some() {
            self.subscriptions.confirm(service);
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
        let Some(instances) = self
            .bounded_query(service, CallPurpose::SubscribedCache)
            .await
        else {
            return CatalogAnswer::Unavailable;
        };
        self.parsed_answer(service, &instances)
            .unwrap_or(CatalogAnswer::Unknown)
    }

    /// Run one bounded SDK call for `service`; failures go through the single
    /// classifier and return `None` for the caller's own answer policy.
    async fn bounded_query(
        &self,
        service: &str,
        purpose: CallPurpose,
    ) -> Option<Arc<Vec<ServiceInstance>>> {
        match bounded_call(
            purpose.bound(),
            self.query_naming_service(service, purpose.subscribe()),
        )
        .await
        {
            Ok(instances) => Some(instances),
            Err(failure) => {
                self.classify_failure(service, purpose, failure);
                None
            }
        }
    }

    /// Log and account for one failed bounded call. Only calls that reach Nacos
    /// count toward backoff; a cache probe only logs an SDK error as debug.
    fn classify_failure(
        &self,
        service: &str,
        purpose: CallPurpose,
        failure: CallFailure<nacos_sdk::api::error::Error>,
    ) {
        match purpose {
            CallPurpose::Confirm => match failure {
                CallFailure::Sdk(error) => tracing::warn!(
                    "nacos could not confirm service '{}': {}; answering SERVFAIL so a failure is not negative-cached as NXDOMAIN",
                    service,
                    error
                ),
                CallFailure::Timeout => tracing::warn!(
                    "nacos did not confirm service '{}' within {:?}; answering SERVFAIL so a hang is not negative-cached as NXDOMAIN",
                    service,
                    purpose.bound()
                ),
            },
            CallPurpose::SubscribedCache => match failure {
                CallFailure::Sdk(error) => tracing::warn!(
                    "failed to read the nacos client cache for subscribed service '{}': {}; answering SERVFAIL",
                    service,
                    error
                ),
                CallFailure::Timeout => tracing::warn!(
                    "the nacos client did not answer for subscribed service '{}' within {:?}; answering SERVFAIL",
                    service,
                    purpose.bound()
                ),
            },
            CallPurpose::CacheProbe => {
                if let CallFailure::Sdk(error) = failure {
                    tracing::debug!(
                        "the nacos client could not read service '{}': {}",
                        service,
                        error
                    );
                }
            }
        }
        if purpose.counts_as_remote_failure() {
            self.record_remote_failure();
        }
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
                "nacos remote failures have reached the {NACOS_FAILURE_THRESHOLD}-in-a-row threshold; holding {NACOS_FAILURE_BACKOFF:?} before asking about a new name again. Names already subscribed keep answering from the client cache; the rest get SERVFAIL without reading it."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::ServiceFilter;

    #[tokio::test]
    async fn quiet_cache_refuses_an_unsubscribed_name_without_arming() {
        let cache_dir = std::env::temp_dir().join(format!(
            "doggy-dns-nacos-quiet-cache-{}",
            std::process::id()
        ));
        let watcher = NacosServiceWatcher::with_cache_dir(
            "127.0.0.1:1",
            "ns",
            "group",
            ServiceFilter::from_config(None).expect("default filter"),
            8,
            None,
            Some(cache_dir.clone()),
        )
        .await
        .expect("watcher builds without a reachable server");

        assert!(
            watcher
                .answer_from_quiet_cache("new-service")
                .await
                .is_none()
        );
        assert_eq!(watcher.subscriptions.count(), 0);
        assert!(!watcher.subscriptions.is_in_flight("new-service"));
        assert!(!watcher.subscriptions.is_confirmed("new-service"));
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[tokio::test]
    async fn peek_reports_local_miss_failure_and_filter_rejection_without_side_effects() {
        let cache_dir =
            std::env::temp_dir().join(format!("doggy-dns-nacos-peek-{}", std::process::id()));
        let watcher = NacosServiceWatcher::with_cache_dir(
            "127.0.0.1:1",
            "ns",
            "group",
            ServiceFilter::from_config(None).expect("default filter"),
            8,
            None,
            Some(cache_dir.clone()),
        )
        .await
        .expect("watcher builds without a reachable server");

        assert!(matches!(
            watcher.peek("order-service").await,
            CatalogPeek::Miss
        ));
        assert!(matches!(
            watcher.peek("com.foo.Bar").await,
            CatalogPeek::Local(CatalogAnswer::Unknown)
        ));

        let now = doggy_dns_basic::time::unix_now_secs();
        watcher.backoff.record_failure(now);
        watcher.backoff.record_failure(now);
        assert!(watcher.backoff.record_failure(now));
        assert!(matches!(
            watcher.peek("order-service").await,
            CatalogPeek::Local(CatalogAnswer::Unavailable)
        ));
        assert_eq!(watcher.subscriptions.count(), 0);
        assert!(!watcher.subscriptions.is_in_flight("order-service"));
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}
