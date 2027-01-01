//! Lazy single-zone handler: cache, singleflight and source refresh.

mod explain;
mod fetch;
mod resolve;

use super::cache::{BoundedCache, CacheKey, CachedValue, Owner, Slot, min_ttl};
use super::config::LazyZoneConfig;
use super::flight::Flights;
use crate::health::SourceHealth;
use crate::stats::LazyZoneStats;
use crate::{ZoneMetadata, ZoneSource};
use async_trait::async_trait;
use doggy_dns_basic::view::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME, ViewPolicy};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType, SerialNumber};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::cmp::Ordering as CmpOrdering;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

#[derive(Clone)]
pub struct LazyZoneHandler {
    inner: Arc<Inner>,
}

/// How a newly read serial compares with the metadata currently in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SerialOrder {
    Newer,
    Same,
    Older,
    Incomparable,
}

impl SerialOrder {
    /// RFC 1982 ordering of `new` against `old`; an exact 2^31 difference is
    /// incomparable rather than newer or older.
    pub(crate) fn compare(old: u32, new: u32) -> Self {
        match SerialNumber::new(new).partial_cmp(&SerialNumber::new(old)) {
            Some(CmpOrdering::Greater) => Self::Newer,
            Some(CmpOrdering::Equal) => Self::Same,
            Some(CmpOrdering::Less) => Self::Older,
            None => Self::Incomparable,
        }
    }
}

/// What a same-serial metadata update does to the stored delegation cuts.
#[derive(Clone, Copy)]
enum SameSerial {
    Keep,
    ReplaceCuts,
}

/// Delegation and the version used to validate it must come from one read.
#[derive(Clone, Copy)]
struct Route {
    delegated: bool,
    view: u32,
    serial: u32,
    authoritative: bool,
    epoch: u64,
    has_cuts: bool,
}

impl Route {
    fn owner(self, name: &LowerName) -> Owner {
        Owner {
            epoch: self.epoch,
            view: self.view,
            name: name.clone(),
        }
    }

    fn question(self, name: &LowerName, ty: RecordType) -> CacheKey {
        self.key(
            name,
            if self.delegated {
                Slot::Referral
            } else {
                Slot::Typed(ty)
            },
        )
    }

    fn key(self, name: &LowerName, slot: Slot) -> CacheKey {
        CacheKey {
            owner: self.owner(name),
            slot,
        }
    }
}

struct Inner {
    origin: LowerName,
    source: Arc<dyn ZoneSource>,
    /// The process-wide view policy: a lookup's view id is mapped to the view
    /// name its cut set was read under, and an unknown id is `default`.
    views: ViewPolicy,
    config: LazyZoneConfig,
    /// Shared by every zone of one SQL plugin; the refresh task moves it.
    health: Arc<SourceHealth>,
    state: RwLock<State>,
    cache: Mutex<BoundedCache>,
    // Deduplicate by source query. A routed delegation reads NS at the cut,
    // and refreshing a shared NXDOMAIN still depends on the requested type.
    flights: Flights<(Owner, RecordType)>,
    permits: Semaphore,
    stats: Stats,
    last_source_warn_secs: AtomicU64,
}

/// Monotonic counters for one lazy zone, read without the cache lock.
#[derive(Default)]
struct Stats {
    hits: AtomicU64,
    misses: AtomicU64,
    stale_hits: AtomicU64,
    outage_stale_hits: AtomicU64,
    retired_hits: AtomicU64,
    refreshes: AtomicU64,
    failures: AtomicU64,
    rejected_stale: AtomicU64,
    rejected_inflight: AtomicU64,
}

struct State {
    metadata: ZoneMetadata,
    epoch: u64,
    /// The generation retired by the latest serial move. It is kept only as a
    /// fallback when the current generation misses and the source cannot answer.
    retired_epoch: Option<u64>,
    /// When this zone's metadata was last read successfully, for the age gauge.
    loaded_at: Instant,
}

impl LazyZoneHandler {
    pub fn new(
        origin: LowerName,
        source: Arc<dyn ZoneSource>,
        metadata: ZoneMetadata,
        config: LazyZoneConfig,
        health: Arc<SourceHealth>,
        views: impl Into<ViewPolicy>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                cache: Mutex::new(BoundedCache::new(config.cache_size, config.max_cache_bytes)),
                flights: Flights::new(),
                permits: Semaphore::new(config.max_inflight_lookups),
                stats: Stats::default(),
                last_source_warn_secs: AtomicU64::new(0),
                origin,
                source,
                config,
                health,
                views: views.into(),
                state: RwLock::new(State {
                    metadata,
                    epoch: 0,
                    retired_epoch: None,
                    loaded_at: Instant::now(),
                }),
            }),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epoch
    }

    pub fn serial(&self) -> u32 {
        self.inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metadata
            .serial()
    }

    /// Snapshot the counters and the cache's size. The serial, the mode and the
    /// epoch are read under one state guard, released before the cache lock is
    /// taken, so this probe never nests the two locks. The cache insert paths
    /// (`store_response`, `mark_failure`) take the state guard first; no path
    /// takes the two locks in the other order. Test/benchmark convenience;
    /// production reads [`Self::stats_with_age`].
    #[doc(hidden)]
    pub fn stats(&self) -> LazyZoneStats {
        self.stats_with_age().0
    }

    /// The same snapshot plus how long since the zone's metadata was read.
    pub fn stats_with_age(&self) -> (LazyZoneStats, Duration) {
        // A poisoned lock must not turn the unauthenticated readiness probe
        // into a panic: these values are read-only, so the guard is usable.
        let (serial, authoritative, epoch, retired_epoch, age) = {
            let state = self
                .inner
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.metadata.serial(),
                state.metadata.authoritative,
                state.epoch,
                state.retired_epoch,
                Instant::now().saturating_duration_since(state.loaded_at),
            )
        };
        let cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (retired_entries, retired_bytes) =
            retired_epoch.map_or((0, 0), |retired| cache.stats_for_epoch(retired));
        let stats = LazyZoneStats {
            serial,
            authoritative,
            epoch,
            entries: cache.len(),
            bytes: cache.bytes(),
            retired_entries,
            retired_bytes,
            hits: self.inner.stats.hits.load(Ordering::Relaxed),
            misses: self.inner.stats.misses.load(Ordering::Relaxed),
            stale_hits: self.inner.stats.stale_hits.load(Ordering::Relaxed),
            outage_stale_hits: self.inner.stats.outage_stale_hits.load(Ordering::Relaxed),
            retired_hits: self.inner.stats.retired_hits.load(Ordering::Relaxed),
            refreshes: self.inner.stats.refreshes.load(Ordering::Relaxed),
            failures: self.inner.stats.failures.load(Ordering::Relaxed),
            rejected_stale: self.inner.stats.rejected_stale.load(Ordering::Relaxed),
            rejected_inflight: self.inner.stats.rejected_inflight.load(Ordering::Relaxed),
            in_flight: self
                .inner
                .config
                .max_inflight_lookups
                .saturating_sub(self.inner.permits.available_permits()),
        };
        (stats, age)
    }

    /// Whether the current metadata makes the zone an authoritative owner.
    /// Read per lookup rather than stored in the config: the mode is a `zones`
    /// column, so it moves with the metadata.
    pub(crate) fn authoritative(&self) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metadata
            .authoritative
    }

    /// The current metadata, cloned for a reshard rebuild that replaces this
    /// handler with an equivalent one under a new per-zone budget share.
    pub(crate) fn metadata_clone(&self) -> ZoneMetadata {
        self.inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metadata
            .clone()
    }

    pub(crate) fn snapshot_pending(&self) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metadata
            .load_mode
            == crate::LoadMode::Snapshot
    }

    /// Drop cache entries for views the new catalog no longer declares.
    pub fn purge_views(&self, views: &[u32]) {
        if views.is_empty() {
            return;
        }
        let removed: std::collections::HashSet<u32> = views.iter().copied().collect();
        let mut cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.remove_views(&removed);
    }

    /// Publish a forward serial and bump the epoch. The caller still holds the
    /// state write guard; it must lock the cache before releasing that guard
    /// and retire the old epoch under the cache lock, so a reader of the new
    /// route cannot reach the cache before retirement finishes.
    fn advance_epoch(state: &mut State, metadata: ZoneMetadata) -> (u32, u32, u64) {
        let old = state.metadata.serial();
        let new = metadata.serial();
        let old_epoch = state.epoch;
        state.metadata = metadata;
        state.epoch += 1;
        state.retired_epoch = Some(old_epoch);
        state.loaded_at = Instant::now();
        (old, new, old_epoch)
    }

    /// Apply metadata read against a newly published view catalog. A same-serial
    /// update replaces the cut/name view data without retiring cache entries;
    /// a forward serial follows the normal epoch rules.
    pub fn apply_view_metadata(&self, metadata: ZoneMetadata) {
        let (order, old, new) = self.apply_metadata_inner(metadata, SameSerial::ReplaceCuts);
        match order {
            SerialOrder::Newer => warn!(old, new, "zone epoch advanced after view change"),
            SerialOrder::Older => warn!(old, new, "zone serial went backwards; keeping metadata"),
            SerialOrder::Incomparable => warn!(
                old,
                new, "zone serial differs by 2^31; RFC 1982 undefined; keeping metadata"
            ),
            SerialOrder::Same => {}
        }
    }

    /// Apply refreshed metadata. Returns the `(old, new)` serial pair when the
    /// epoch advanced (and the previous generation was retired). Rollbacks and
    /// the RFC 1982 half-range keep the old metadata.
    ///
    /// The mode travels with the metadata: a serial that moved and flipped
    /// `authoritative` takes effect on the next lookup (and the epoch bump
    /// drops the entries cached under the old mode).
    pub fn apply_metadata(&self, metadata: ZoneMetadata) -> Option<(u32, u32)> {
        let (order, old, new) = self.apply_metadata_inner(metadata, SameSerial::Keep);
        match order {
            SerialOrder::Newer => Some((old, new)),
            SerialOrder::Same => None,
            SerialOrder::Older => {
                warn!(old, new, "zone serial went backwards; keeping metadata");
                None
            }
            SerialOrder::Incomparable => {
                warn!(
                    old,
                    new, "zone serial differs by 2^31; RFC 1982 undefined; keeping metadata"
                );
                None
            }
        }
    }

    /// Shared metadata application: compare serials under the state guard and
    /// advance the epoch and retire the old generation on a forward move. The
    /// age gauge tracks every successful read, even one whose serial is refused.
    fn apply_metadata_inner(
        &self,
        metadata: ZoneMetadata,
        same_serial: SameSerial,
    ) -> (SerialOrder, u32, u32) {
        let mut state = self
            .inner
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = state.metadata.serial();
        let new = metadata.serial();
        let order = SerialOrder::compare(old, new);
        match order {
            SerialOrder::Newer => {
                let (old, new, old_epoch) = Self::advance_epoch(&mut state, metadata);
                // A reader of the new route must see the matching retired keys:
                // take the cache lock before releasing the state guard.
                let mut cache = self
                    .inner
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(state);
                cache.retire(old_epoch);
                return (SerialOrder::Newer, old, new);
            }
            SerialOrder::Same => {
                if matches!(same_serial, SameSerial::ReplaceCuts) {
                    // A same-serial view preparation refreshes cuts only; the
                    // zone mode and SOA still require a serial increment.
                    state.metadata.cuts = metadata.cuts;
                }
            }
            SerialOrder::Older | SerialOrder::Incomparable => {}
        }
        // An unchanged serial still proves the database answered; a refused
        // one still proves the read succeeded, so the age gauge tracks the read.
        state.loaded_at = Instant::now();
        (order, old, new)
    }

    /// The closest cut at or above `name`: the selected view's own cut, or
    /// `default`'s (which applies to every view).
    fn route(&self, name: &LowerName, view: u32) -> (Route, Option<LowerName>) {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.route_from_state(&state, name, view)
    }

    fn route_from_state(
        &self,
        state: &State,
        name: &LowerName,
        view: u32,
    ) -> (Route, Option<LowerName>) {
        let views = self.inner.views.load();
        let view_name = views.data_view_name(view);
        let view = views.id(view_name).unwrap_or(DEFAULT_VIEW_ID);
        let view_cuts = state.metadata.cuts.get(view_name);
        let default_cuts = state.metadata.cuts.get(DEFAULT_VIEW_NAME);
        let cut = crate::query::nearest_cut(view_cuts, default_cuts, &self.inner.origin, name);
        let has_cuts = view_cuts.is_some_and(|cuts| !cuts.is_empty())
            || default_cuts.is_some_and(|cuts| !cuts.is_empty());
        (
            Route {
                delegated: cut.is_some(),
                view,
                serial: state.metadata.serial(),
                authoritative: state.metadata.authoritative,
                epoch: state.epoch,
                has_cuts,
            },
            cut,
        )
    }

    /// One consistent metadata snapshot for read-only explanation: the route
    /// and a DS-at-cut synthesized NODATA share the same locked state, so a
    /// concurrent refresh cannot leave the pair mismatched.
    fn route_for_explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> (Route, CacheKey, Option<AuthorityResponse>) {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (route, cut) = self.route_from_state(&state, name, view);
        if let Some(key) = Self::ds_cut_key(route, name, record_type, cut.as_ref()) {
            return (route, key, Some(self.apex_nodata(&state.metadata)));
        }
        let key = match &cut {
            Some(cut) => route.question(cut, RecordType::NS),
            None => route.question(name, record_type),
        };
        (route, key, None)
    }

    /// The key the DS-at-cut question shares with the synthesized NODATA.
    fn ds_cut_key(
        route: Route,
        name: &LowerName,
        record_type: RecordType,
        cut: Option<&LowerName>,
    ) -> Option<CacheKey> {
        let cut = cut?;
        (cut == name && record_type == RecordType::DS)
            .then(|| route.key(name, Slot::Typed(record_type)))
    }

    /// The synthesized DS-at-cut NODATA when the route's epoch is still current.
    fn ds_cut_nodata(&self, route: Route) -> Option<AuthorityResponse> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.epoch == route.epoch).then(|| self.apex_nodata(&state.metadata))
    }

    /// The synthesized DS-at-cut NODATA. The carried SOA is clamped to the
    /// negative TTL — and to the configured cap, exactly as `store_response`
    /// clamps the entry — so the wire TTL and the cache expiry agree.
    fn apex_nodata(&self, metadata: &ZoneMetadata) -> AuthorityResponse {
        let mut soa = metadata.soa.clone();
        let negative_ttl = crate::query::negative_ttl(
            crate::query::negative_ttl_of_soa(&soa),
            self.inner.config.negative_ttl_cap,
        );
        soa.ttl = negative_ttl;
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa),
        }
    }
}

/// The cache key, value and TTL for a response. `External` is never cached,
/// and neither is `Overlay`: the source only ever produces `Answer` or
/// `Weighted`, so an overlay is finalized by `enter_chain` on lookup after the
/// response was stored, if at all.
fn cached_form(
    name: &LowerName,
    record_type: RecordType,
    route: Route,
    response: &AuthorityResponse,
) -> Option<(CacheKey, CachedValue, Option<u32>)> {
    match response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::Positive {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::Negative { response_code, soa } => {
            let key = if *response_code == ResponseCode::NXDomain {
                route.key(name, Slot::NxDomain)
            } else {
                route.key(name, Slot::Typed(record_type))
            };
            Some((
                key,
                CachedValue::Negative {
                    response_code: *response_code,
                    soa: Arc::clone(soa),
                },
                Some(soa.ttl),
            ))
        }
        AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            soa,
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::ChainedNegative {
                response_code: *response_code,
                answers: Arc::clone(answers),
                soa: Arc::clone(soa),
            },
            Some(min_ttl(answers).unwrap_or(soa.ttl).min(soa.ttl)),
        )),
        AuthorityResponse::Referral {
            authorities,
            additionals,
        } => Some((
            // The route determines which questions may share this result.
            // A newly discovered delegation must replace the queried name's
            // old answer before metadata starts routing by the cut.
            route.question(name, record_type),
            CachedValue::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            },
            min_ttl(authorities)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            ..
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::Weighted {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
                start: *start,
                weights: Arc::clone(weights),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::External(_) => None,
        AuthorityResponse::Overlay { .. } => None,
    }
}

/// Exponential backoff after `failures` consecutive refresh failures: 1s, 2s,
/// 4s, 8s, 16s, then 30s.
fn backoff(failures: u8) -> Duration {
    let exponent = failures.saturating_sub(1).min(5);
    Duration::from_secs((1u64 << exponent).min(30))
}

#[async_trait]
impl AuthorityHandler for LazyZoneHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.inner.origin.zone_of(name) {
            return LookupControlFlow::Skip;
        }
        let deadline = Instant::now() + self.inner.config.query_timeout;
        let outcome = self.resolve(name, record_type, view, deadline).await;
        // Read the mode after the resolve: a serial bump that flips
        // `zones.authoritative` while the source was reading must classify this
        // answer under the new mode, not the one the lookup started with.
        let authoritative = self.authoritative();
        enter_chain(authoritative, outcome.map_err(LookupError::ResponseCode))
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative()
    }
}

impl CachePurge for LazyZoneHandler {
    fn clear_all(&self) {
        // Bumping the epoch makes a fetch that was already in flight store its
        // result under a dead epoch (`store_response` drops it), so a purge
        // cannot be undone by a lookup that started before it.
        let mut state = self
            .inner
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.epoch += 1;
        state.retired_epoch = None;
        self.inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        // Per-name purge stays per-name: an in-flight leader may re-insert what
        // it just read from the source, which is current data, not a stale copy
        // of the entry being dropped.
        let lower = LowerName::from(name.clone());
        self.inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_name(&lower, record_types);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoadMode, LookupResult, ZoneSource};
    use hickory_proto::rr::rdata::SOA;
    use std::collections::HashMap;

    struct UnusedSource;

    #[async_trait]
    impl ZoneSource for UnusedSource {
        async fn lookup(
            &self,
            _origin: &LowerName,
            _view: u32,
            _name: &LowerName,
            _record_type: RecordType,
        ) -> anyhow::Result<LookupResult> {
            anyhow::bail!("unused")
        }
    }

    #[tokio::test]
    async fn a_poisoned_state_lock_is_recovered() {
        let origin_name = Name::from_ascii("example.com.").expect("origin name");
        let origin = LowerName::from(origin_name.clone());
        let soa = SOA::new(
            Name::from_ascii("ns.example.com.").expect("mname"),
            Name::from_ascii("admin.example.com.").expect("rname"),
            7,
            3600,
            600,
            86400,
            60,
        );
        let metadata = ZoneMetadata::new(
            origin_name,
            60,
            soa,
            Arc::new(HashMap::new()),
            true,
            LoadMode::Lazy,
        );
        let handler = LazyZoneHandler::new(
            origin.clone(),
            Arc::new(UnusedSource),
            metadata,
            LazyZoneConfig::default(),
            Arc::new(SourceHealth::default()),
            Arc::new(doggy_dns_basic::view::ViewCatalog::empty()),
        );
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = handler.inner.state.write().expect("fresh state lock");
            panic!("poison the lazy state lock");
        }));
        assert!(poisoned.is_err());
        assert!(handler.inner.state.is_poisoned());
        assert_eq!(handler.serial(), 7);
        assert_eq!(handler.epoch(), 0);
        assert!(handler.authoritative());
        assert_eq!(handler.stats().serial, 7);
        let flow = handler
            .lookup(
                &origin,
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await;
        assert!(matches!(
            flow,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
}
