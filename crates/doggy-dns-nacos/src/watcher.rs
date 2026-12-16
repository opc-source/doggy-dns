use crate::authority::{CatalogAnswer, ServiceCatalog};
use crate::bounded::{CallFailure, bounded_call};
use dashmap::DashSet;
use nacos_sdk::api::naming::{
    NamingChangeEvent, NamingEventListener, NamingService, NamingServiceBuilder, ServiceInstance,
};
use nacos_sdk::api::props::ClientProps;
use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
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

/// Names whose subscription this process has registered and names with an
/// attempt currently in flight.
///
/// The SDK offers no way to ask whether a name is subscribed and keeps every
/// listener it is handed, so this ledger is what makes the first answer for a
/// name the only one that subscribes it. It holds no instance data. The two
/// sets are separate because a name is entered in `subscribed` only once an
/// attempt succeeded, while `in_flight` keeps a concurrent query from spawning
/// a duplicate attempt in the meantime.
#[derive(Default)]
pub(crate) struct SubscriptionLedger {
    subscribed: Arc<DashSet<String>>,
    in_flight: Arc<DashSet<String>>,
}

/// Removes a name from the in-flight set when its task ends for any reason,
/// including a panic or an aborted task, so a failed attempt can be retried.
struct InFlightGuard {
    in_flight: Arc<DashSet<String>>,
    service: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight.remove(&self.service);
    }
}

impl SubscriptionLedger {
    pub(crate) fn contains(&self, service: &str) -> bool {
        self.subscribed.contains(service)
    }

    pub(crate) fn count(&self) -> usize {
        self.subscribed.len()
    }

    pub(crate) fn is_in_flight(&self, service: &str) -> bool {
        self.in_flight.contains(service)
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
        if self.subscribed.contains(service) || !self.in_flight.insert(service.to_string()) {
            return false;
        }
        let name = service.to_string();
        let guard = InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            service: name.clone(),
        };
        // A previous registration may have finished between the two set operations.
        if self.subscribed.contains(service) {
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
        let call = call();
        handle.spawn(async move {
            let _guard = guard;
            match call.await {
                Ok(()) => {
                    subscribed.insert(name.clone());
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
    ) -> anyhow::Result<Self> {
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

        Ok(Self {
            naming_service: Arc::new(naming_service),
            group: group.to_string(),
            filter,
            listener: Arc::new(NoopListener),
            subscriptions: SubscriptionLedger::default(),
            backoff: FailureBackoff::new(),
        })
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
        let entry = entry_of(
            self.subscriptions.contains(service),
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

        cache_hit_of(service, &confirmed).unwrap_or(CatalogAnswer::Unknown)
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

        let hit = cache_hit_of(service, &instances);
        if hit.is_some() {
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

        cache_hit_of(service, &instances).unwrap_or(CatalogAnswer::Unknown)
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
