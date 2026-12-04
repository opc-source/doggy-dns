//! Lazy single-zone authority backed by a [`ZoneSource`].

mod cache;
mod flight;

use crate::lazy::cache::{BoundedCache, CacheKey, CachedEntry, CachedValue, min_ttl};
use crate::lazy::flight::{FlightState, Flights};
use async_trait::async_trait;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType, SerialNumber};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::cmp::Ordering as CmpOrdering;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

/// Availability signal shared by every zone of one SQL plugin. The refresh task
/// marks it down when a database round fails and up when one succeeds; lookup
/// failures alone do not move it, so one bad name cannot mark the whole source
/// unavailable.
#[derive(Debug, Default)]
pub struct SourceHealth {
    down: AtomicBool,
}

impl SourceHealth {
    /// Returns whether this call changed the state, so callers log transitions
    /// only once instead of on every failed poll.
    pub fn mark_down(&self) -> bool {
        !self.down.swap(true, Ordering::Relaxed)
    }

    pub fn mark_up(&self) -> bool {
        self.down.swap(false, Ordering::Relaxed)
    }

    pub fn is_down(&self) -> bool {
        self.down.load(Ordering::Relaxed)
    }
}

/// Tuning knobs for one lazy zone. Phase 3 maps these from `[[plugins]]`.
#[derive(Clone)]
pub struct LazyZoneConfig {
    pub cache_size: usize,
    pub max_cache_bytes: usize,
    pub max_inflight_lookups: usize,
    pub query_timeout: Duration,
    pub max_stale: Duration,
    pub min_cache_ttl: Duration,
    /// Upper bound on a cached negative answer's lifetime. The source applies
    /// the same cap to the wire TTL; this one keeps the cache entry in step
    /// even when a source hands back a longer negative TTL.
    pub negative_ttl_cap: Option<u32>,
}

impl Default for LazyZoneConfig {
    fn default() -> Self {
        Self {
            cache_size: 65_536,
            max_cache_bytes: 256 * 1024 * 1024,
            max_inflight_lookups: 256,
            query_timeout: Duration::from_secs(3),
            max_stale: Duration::from_secs(3_600),
            min_cache_ttl: Duration::ZERO,
            negative_ttl_cap: None,
        }
    }
}

impl LazyZoneConfig {
    /// Divide the plugin-level totals across zones (at least one unit each).
    pub fn split(&self, zones: usize) -> Self {
        let zones = zones.max(1);
        Self {
            cache_size: (self.cache_size / zones).max(1),
            max_cache_bytes: (self.max_cache_bytes / zones).max(1),
            max_inflight_lookups: (self.max_inflight_lookups / zones).max(1),
            ..self.clone()
        }
    }
}

/// The zone's current SOA, its delegation cuts (empty when none) and whether
/// the row makes this zone an authoritative owner or an overlay. The mode is
/// part of the metadata, so it changes with the zone's serial like any other
/// metadata.
#[derive(Clone)]
pub struct ZoneMetadata {
    pub soa: Record,
    pub cuts: Arc<HashSet<LowerName>>,
    /// Whether the zone owns its names. An authoritative zone breaks on every
    /// answer, negative or error; an overlay only breaks on a positive or a
    /// referral and leaves the rest to a later resolver (`AA=0`, `RA=1`).
    pub authoritative: bool,
}

impl ZoneMetadata {
    pub fn serial(&self) -> u32 {
        match &self.soa.data {
            RData::SOA(soa) => soa.serial,
            _ => unreachable!("zone metadata always holds an SOA record"),
        }
    }
}

/// One source answer plus the serial the read transaction observed.
pub struct LookupResult {
    pub serial: u32,
    pub response: AuthorityResponse,
}

/// Read-only backend for one zone.
#[async_trait]
pub trait ZoneSource: Send + Sync {
    /// The zone's current SOA, its delegation cuts (empty when none) and its mode,
    /// or `None` when the zone row does not exist (the source is not the owner of
    /// `origin`).
    async fn metadata(&self, origin: &LowerName) -> anyhow::Result<Option<ZoneMetadata>>;
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult>;
}

#[derive(Clone)]
pub struct LazyZoneHandler {
    inner: Arc<Inner>,
}

struct Inner {
    origin: LowerName,
    source: Arc<dyn ZoneSource>,
    config: LazyZoneConfig,
    /// Shared by every zone of one SQL plugin; the refresh task moves it.
    health: Arc<SourceHealth>,
    state: RwLock<State>,
    cache: Mutex<BoundedCache>,
    flights: Flights<FlightKey>,
    permits: Semaphore,
    stats: Stats,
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

/// A point-in-time snapshot of one lazy zone: the metadata serial, the cache's
/// size plus the per-process counters. Phase 3's control plane renders these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LazyZoneStats {
    /// The serial of the metadata the zone is currently answering under.
    pub serial: u32,
    /// Whether the current metadata makes this zone an authoritative owner
    /// (`true`) or an overlay (`false`).
    pub authoritative: bool,
    pub epoch: u64,
    pub entries: usize,
    pub bytes: usize,
    pub retired_entries: usize,
    pub retired_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub stale_hits: u64,
    /// Stale answers served while the source is confirmed unavailable.
    pub outage_stale_hits: u64,
    /// Answers served from the generation retired by the latest serial move.
    pub retired_hits: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub rejected_stale: u64,
    /// Lookups refused because `max_inflight_lookups` was already reached.
    pub rejected_inflight: u64,
    /// Lookups currently holding an in-flight permit.
    pub in_flight: usize,
}

/// What one singleflight deduplicates: a query, or the NS lookup at a cut.
#[derive(Clone, PartialEq, Eq, Hash)]
enum FlightKey {
    Query { name: LowerName, qtype: RecordType },
    Referral { cut: LowerName },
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

fn query_keys(name: &LowerName, record_type: RecordType) -> [CacheKey; 3] {
    [
        CacheKey::NxDomain { name: name.clone() },
        CacheKey::NoData {
            name: name.clone(),
            qtype: record_type,
        },
        CacheKey::Positive {
            name: name.clone(),
            qtype: record_type,
        },
    ]
}

impl LazyZoneHandler {
    pub fn new(
        origin: LowerName,
        source: Arc<dyn ZoneSource>,
        metadata: ZoneMetadata,
        config: LazyZoneConfig,
        health: Arc<SourceHealth>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                cache: Mutex::new(BoundedCache::new(config.cache_size, config.max_cache_bytes)),
                flights: Flights::new(),
                permits: Semaphore::new(config.max_inflight_lookups),
                stats: Stats::default(),
                origin,
                source,
                config,
                health,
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
        self.inner.state.read().expect("state lock poisoned").epoch
    }

    pub fn metadata(&self) -> ZoneMetadata {
        self.inner
            .state
            .read()
            .expect("state lock poisoned")
            .metadata
            .clone()
    }

    /// Snapshot the counters and the cache's size. The serial, the mode and the
    /// epoch are read under one state guard, released before the cache lock is
    /// taken, so this probe never nests the two locks. `store_response` is the
    /// one path that holds the state read guard across the cache insert; every
    /// nested path takes them in state-then-cache order.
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
            .expect("state lock poisoned")
            .metadata
            .authoritative
    }

    /// Apply refreshed metadata. Returns the `(old, new)` serial pair when the
    /// epoch advanced (and the previous generation was retired). Rollbacks and
    /// the RFC 1982 half-range keep the old metadata.
    ///
    /// The mode travels with the metadata: a serial that moved and flipped
    /// `authoritative` takes effect on the next lookup (and the epoch bump
    /// drops the entries cached under the old mode).
    pub fn apply_metadata(&self, metadata: ZoneMetadata) -> Option<(u32, u32)> {
        let mut state = self.inner.state.write().expect("state lock poisoned");
        let old = state.metadata.serial();
        match SerialNumber::new(metadata.serial()).partial_cmp(&SerialNumber::new(old)) {
            Some(CmpOrdering::Greater) => {
                let new = metadata.serial();
                let old_epoch = state.epoch;
                state.metadata = metadata;
                state.epoch += 1;
                state.retired_epoch = Some(old_epoch);
                state.loaded_at = Instant::now();
                drop(state);
                // Keep exactly one generation: the one just retired. Anything
                // older is dropped so repeated updates cannot grow the cache.
                self.inner
                    .cache
                    .lock()
                    .expect("cache lock poisoned")
                    .retain_epoch(old_epoch);
                Some((old, new))
            }
            Some(CmpOrdering::Equal) => {
                // An unchanged serial still proves the database answered.
                state.loaded_at = Instant::now();
                None
            }
            Some(CmpOrdering::Less) => {
                warn!(
                    old,
                    new = metadata.serial(),
                    "zone serial went backwards; keeping metadata"
                );
                None
            }
            None => {
                warn!(
                    old,
                    new = metadata.serial(),
                    "zone serial differs by 2^31; RFC 1982 undefined; keeping metadata"
                );
                None
            }
        }
    }

    fn nearest_cut(&self, name: &LowerName) -> Option<LowerName> {
        let state = self.inner.state.read().expect("state lock poisoned");
        if state.metadata.cuts.is_empty() {
            return None;
        }
        let mut probe = name.clone();
        while probe != self.inner.origin {
            if state.metadata.cuts.contains(&probe) {
                return Some(probe);
            }
            probe = probe.base_name();
        }
        None
    }

    /// Snapshot the metadata and the epoch in one state read, so an entry
    /// derived from this metadata is stamped with the epoch it was read under.
    fn metadata_and_epoch(&self) -> (ZoneMetadata, u64) {
        let state = self.inner.state.read().expect("state lock poisoned");
        (state.metadata.clone(), state.epoch)
    }

    /// The synthesized DS-at-cut NODATA. The carried SOA is clamped to the
    /// negative TTL — and to the configured cap, exactly as `store_response`
    /// clamps the entry — so the wire TTL and the cache expiry agree.
    fn apex_nodata(&self, metadata: &ZoneMetadata) -> AuthorityResponse {
        let mut soa = metadata.soa.clone();
        let mut negative_ttl = negative_ttl(&soa);
        if let Some(cap) = self.inner.config.negative_ttl_cap {
            negative_ttl = negative_ttl.min(cap);
        }
        soa.ttl = negative_ttl;
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa),
            negative_ttl,
        }
    }

    async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        if let Some(cut) = self.nearest_cut(name) {
            // The parent owns DS at the cut; with DNSSEC RRsets refused this
            // phase, that answer is NODATA and needs no source.
            if cut == *name && record_type == RecordType::DS {
                let key = CacheKey::NoData {
                    name: name.clone(),
                    qtype: record_type,
                };
                if let Some(entry) = self.peek(&key)
                    && Instant::now() < entry.expires_at
                {
                    self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(entry.value.to_response());
                }
                self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
                let (metadata, epoch) = self.metadata_and_epoch();
                let response = self.apex_nodata(&metadata);
                self.store_response(name, record_type, &response, epoch);
                return Ok(response);
            }
            return self.referral(cut, deadline).await;
        }

        let keys = query_keys(name, record_type);
        for key in &keys {
            if let Some(entry) = self.peek(key) {
                return self
                    .handle_entry(key, entry, name, record_type, deadline)
                    .await;
            }
        }

        self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
        if self.inner.health.is_down() {
            return self.retired_response(&keys).ok_or(ResponseCode::ServFail);
        }

        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        match self
            .resolve_miss(flight_key, None, name, record_type, deadline)
            .await
        {
            Ok(response) => Ok(response),
            Err(code) => self.retired_response(&keys).ok_or(code),
        }
    }

    async fn referral(
        &self,
        cut: LowerName,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let key = CacheKey::Referral { cut: cut.clone() };
        let response = match self.peek(&key) {
            Some(entry) => {
                self.handle_entry(&key, entry, &cut, RecordType::NS, deadline)
                    .await?
            }
            None => {
                self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
                if self.inner.health.is_down() {
                    self.retired_response(std::slice::from_ref(&key))
                        .ok_or(ResponseCode::ServFail)?
                } else {
                    let flight_key = FlightKey::Referral { cut: cut.clone() };
                    match self
                        .resolve_miss(flight_key, None, &cut, RecordType::NS, deadline)
                        .await
                    {
                        Ok(response) => response,
                        Err(code) => self
                            .retired_response(std::slice::from_ref(&key))
                            .ok_or(code)?,
                    }
                }
            }
        };
        if !matches!(response, AuthorityResponse::Referral { .. }) {
            warn!(cut = %cut, "zone source did not return a referral for a cut");
            self.clear_cut_entries(&cut);
            return Err(ResponseCode::ServFail);
        }
        Ok(response)
    }

    /// Drop every entry derived from a cut whose source answer violated the
    /// referral contract: the referral itself, plus anything cached at the cut
    /// (unreachable through `resolve`, which routes cut names to `referral`).
    fn clear_cut_entries(&self, cut: &LowerName) {
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .clear_name(cut, &[]);
    }

    /// Read an entry without judging its freshness; `handle_entry` and the DS
    /// branch decide what an expired entry means. Entries left over from an
    /// older zone epoch are invisible.
    fn peek(&self, key: &CacheKey) -> Option<CachedEntry> {
        let epoch = self.epoch();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        let entry = cache.get(key)?;
        (entry.epoch == epoch).then_some(entry)
    }

    /// The previous generation's entry for `key`. A confirmed source outage
    /// suspends the staleness bound; while the source is healthy, the retired
    /// entry still has to be within `max_stale` to be served.
    fn peek_retired(&self, key: &CacheKey) -> Option<CachedEntry> {
        let state = self.inner.state.read().expect("state lock poisoned");
        let retired_epoch = state.retired_epoch?;
        let down = self.inner.health.is_down();
        let cache = self.inner.cache.lock().expect("cache lock poisoned");
        let entry = cache.peek(key)?;
        if entry.epoch != retired_epoch {
            return None;
        }
        if down {
            return Some(entry);
        }
        if entry.stale_for(Instant::now()) <= self.inner.config.max_stale {
            Some(entry)
        } else {
            self.inner
                .stats
                .rejected_stale
                .fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    fn retired_response(&self, keys: &[CacheKey]) -> Option<AuthorityResponse> {
        for key in keys {
            // An update may have added the name or type, so a retired negative
            // is not safe to serve: a false authoritative NXDOMAIN/NODATA is
            // worse than SERVFAIL. Only positives and referrals fall back.
            if matches!(key, CacheKey::NxDomain { .. } | CacheKey::NoData { .. }) {
                continue;
            }
            if let Some(entry) = self.peek_retired(key) {
                self.inner
                    .stats
                    .retired_hits
                    .fetch_add(1, Ordering::Relaxed);
                return Some(entry.value.to_response());
            }
        }
        None
    }

    /// Serve a cached entry, refreshing an expired one or falling back to stale.
    async fn handle_entry(
        &self,
        key: &CacheKey,
        entry: CachedEntry,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let now = Instant::now();
        if now < entry.expires_at {
            self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);
            // A near-expiry hit is served from the cache; the refresh runs off
            // the request path and must not delay this answer.
            if !self.inner.health.is_down()
                && now >= entry.refresh_at
                && now >= entry.next_attempt_at
            {
                self.spawn_refresh(key.clone(), name.clone(), record_type);
            }
            return Ok(entry.value.to_response());
        }
        // A confirmed source outage suspends the staleness bound: the entry is
        // still the best data this process has, and clearing it would turn the
        // outage into an immediate SERVFAIL.
        if self.inner.health.is_down() {
            self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
            self.inner
                .stats
                .outage_stale_hits
                .fetch_add(1, Ordering::Relaxed);
            return Ok(entry.value.to_response());
        }
        if entry.stale_for(now) > self.inner.config.max_stale {
            self.inner
                .stats
                .rejected_stale
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .cache
                .lock()
                .expect("cache lock poisoned")
                .remove(key);
            return Err(ResponseCode::ServFail);
        }
        if now < entry.next_attempt_at {
            self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(entry.value.to_response());
        }
        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        match self
            .resolve_miss(flight_key, Some(key.clone()), name, record_type, deadline)
            .await
        {
            Ok(response) => {
                self.inner.stats.refreshes.fetch_add(1, Ordering::Relaxed);
                Ok(response)
            }
            // The leader already recorded the failure; serve the stale entry.
            Err(_) => {
                self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
                Ok(entry.value.to_response())
            }
        }
    }

    fn mark_failure(&self, key: &CacheKey, entry: &CachedEntry) {
        let failures = entry.failures.saturating_add(1);
        let mut updated = entry.clone();
        updated.next_attempt_at = Instant::now() + backoff(failures);
        updated.failures = failures;
        // Same epoch guard as `store_response`: a purge or metadata bump that
        // lands between the caller's `peek` and this insert must not leave an
        // invisible entry charging bytes under a dead epoch.
        let state = self.inner.state.read().expect("state lock poisoned");
        if updated.epoch != state.epoch {
            return;
        }
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .insert(key.clone(), updated);
    }

    /// Run one cache miss under the singleflight: the leader fetches and stores,
    /// followers wait for its signal and read the cache it filled. An expired
    /// entry passes its own key as `replace` so a refreshed answer that moved to
    /// another key does not leave the old one behind.
    async fn resolve_miss(
        &self,
        flight_key: FlightKey,
        replace: Option<CacheKey>,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let mut flight = self.inner.flights.join(flight_key);
        if !flight.is_leader() {
            let state = match tokio::time::timeout_at(deadline, flight.wait()).await {
                Ok(state) => state,
                Err(_) => return Err(ResponseCode::ServFail),
            };
            if state == FlightState::Succeeded
                && let Some(response) =
                    self.cached_after_success(replace.as_ref(), name, record_type)
            {
                return Ok(response);
            }
            return Err(ResponseCode::ServFail);
        }

        let permit = match self.inner.permits.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                self.inner
                    .stats
                    .rejected_inflight
                    .fetch_add(1, Ordering::Relaxed);
                warn!(name = %name, "in-flight limit reached; answering SERVFAIL");
                flight.finish(FlightState::Failed);
                return Err(ResponseCode::ServFail);
            }
        };
        let result = self.fetch_checked(name, record_type, deadline).await;
        drop(permit);
        match result {
            Ok((response, epoch)) => {
                if let Some(old) = replace.as_ref() {
                    self.inner
                        .cache
                        .lock()
                        .expect("cache lock poisoned")
                        .remove(old);
                }
                self.store_response(name, record_type, &response, epoch);
                flight.finish(FlightState::Succeeded);
                Ok(response)
            }
            Err(code) => {
                // Only the leader owns the attempt, so only it records the
                // failure: a follower stamping its older snapshot afterwards
                // could overwrite an entry the leader (or a later refresh)
                // already replaced. A refused permit is not an attempt either.
                if let Some(old) = replace.as_ref()
                    && let Some(current) = self.peek(old)
                {
                    self.mark_failure(old, &current);
                }
                flight.finish(FlightState::Failed);
                Err(code)
            }
        }
    }

    /// Read what the leader just filled. The entry may have moved to another
    /// key, so the old key is tried first and the four possible new keys after.
    /// The referral key covers a cold referral miss, where the leader stores a
    /// `Referral` for the cut and a follower must read it instead of answering
    /// `SERVFAIL`; for an ordinary lookup the extra probe simply misses.
    fn cached_after_success(
        &self,
        fallback: Option<&CacheKey>,
        name: &LowerName,
        record_type: RecordType,
    ) -> Option<AuthorityResponse> {
        let epoch = self.epoch();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        if let Some(entry) = fallback.and_then(|key| cache.get(key))
            && entry.epoch == epoch
        {
            return Some(entry.value.to_response());
        }
        for key in [
            CacheKey::NxDomain { name: name.clone() },
            CacheKey::NoData {
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Positive {
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Referral { cut: name.clone() },
        ] {
            if let Some(entry) = cache.get(&key)
                && entry.epoch == epoch
            {
                return Some(entry.value.to_response());
            }
        }
        None
    }

    /// Start a background refresh unless one is already running for this key.
    /// The entry keeps being served until the refresh replaces it.
    fn spawn_refresh(&self, key: CacheKey, name: LowerName, record_type: RecordType) {
        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        if self.inner.flights.in_flight(&flight_key) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let handler = LazyZoneHandler { inner };
            let deadline = Instant::now() + handler.inner.config.query_timeout;
            let _ = handler
                .background_refresh(flight_key, key, name, record_type, deadline)
                .await;
        });
    }

    async fn background_refresh(
        &self,
        flight_key: FlightKey,
        old_key: CacheKey,
        name: LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<(), ResponseCode> {
        let mut flight = self.inner.flights.join(flight_key);
        if !flight.is_leader() {
            let _ = flight.wait().await;
            return Ok(());
        }
        let permit = match self.inner.permits.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                self.inner
                    .stats
                    .rejected_inflight
                    .fetch_add(1, Ordering::Relaxed);
                warn!(name = %name, "in-flight limit reached; skipping background refresh");
                flight.finish(FlightState::Failed);
                return Ok(());
            }
        };
        let result = self.fetch_checked(&name, record_type, deadline).await;
        drop(permit);
        match result {
            Ok((response, epoch)) => {
                self.inner
                    .cache
                    .lock()
                    .expect("cache lock poisoned")
                    .remove(&old_key);
                self.store_response(&name, record_type, &response, epoch);
                self.inner.stats.refreshes.fetch_add(1, Ordering::Relaxed);
                flight.finish(FlightState::Succeeded);
            }
            Err(_) => {
                // A failed refresh keeps the entry: it is still served stale
                // until `max_stale`, and the backoff spaces out the retries.
                if let Some(entry) = self.peek(&old_key) {
                    self.mark_failure(&old_key, &entry);
                }
                flight.finish(FlightState::Failed);
            }
        }
        Ok(())
    }

    /// Store a response under the epoch it was validated against, so an epoch
    /// bump between validation and the write cannot leave a stale entry visible
    /// to `peek`'s epoch filter.
    fn store_response(
        &self,
        name: &LowerName,
        record_type: RecordType,
        response: &AuthorityResponse,
        epoch: u64,
    ) {
        let Some((key, value, ttl)) = cached_form(name, record_type, response) else {
            return;
        };
        // An overlay caches its negatives too: they are correct data, and the
        // client-facing rule is enforced by `AuthorityHandler::lookup`, which
        // still classifies `Negative` as `Skip`. A cached negative is only a
        // fall-through marker — never answered — and sharing it keeps a
        // singleflight follower waking after the leader's negative from
        // answering `SERVFAIL` while the leader skips.
        let ttl = Duration::from_secs(u64::from(ttl.unwrap_or(0)));
        let ttl = if matches!(&value, CachedValue::Negative { .. }) {
            // The source already clamps the negative TTL it hands back; clamping
            // here too keeps the entry's lifetime bounded for any `ZoneSource`.
            match self.inner.config.negative_ttl_cap {
                Some(cap) => ttl.min(Duration::from_secs(u64::from(cap))),
                None => ttl,
            }
        } else {
            ttl.max(self.inner.config.min_cache_ttl)
        };
        let entry = CachedEntry::new(value, ttl, Instant::now(), epoch);
        // Hold the state read guard across the epoch check and the insert: a
        // metadata bump or purge cannot clear the cache between them and leave
        // an invisible, byte-charging entry under a dead epoch.
        let state = self.inner.state.read().expect("state lock poisoned");
        if epoch != state.epoch {
            return;
        }
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .insert(key, entry);
    }

    /// Fetch and validate one answer, returning it with the epoch it was
    /// validated against. The epoch is captured *before* the fetch: a metadata
    /// bump or a `flush_cache` during the read increments it, so the result is
    /// answered but not cached under the epoch that already cleared the cache.
    async fn fetch_checked(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<(AuthorityResponse, u64), ResponseCode> {
        let epoch = self.epoch();
        for _ in 0..2 {
            let result = self.fetch(name, record_type, deadline).await?;
            // Validate against the serial *after* the fetch: metadata may have
            // moved while the source was reading.
            let state = self.inner.state.read().expect("state lock poisoned");
            // A writer that commits between the poll and this lookup leaves the
            // metadata one serial behind. Accepting a *newer* read answers the
            // query instead of opening a SERVFAIL window; the next poll bumps
            // the epoch and drops what this entry cached. A read behind the
            // cached serial (a rollback), or one exactly 2^31 away, is refused.
            if SerialNumber::new(result.serial) >= SerialNumber::new(state.metadata.serial()) {
                drop(state);
                return Ok((result.response, epoch));
            }
            drop(state);
            warn!(name = %name, "zone serial moved during lookup; retrying");
        }
        Err(ResponseCode::ServFail)
    }

    async fn fetch(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<LookupResult, ResponseCode> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ResponseCode::ServFail);
        }
        let lookup = self
            .inner
            .source
            .lookup(&self.inner.origin, name, record_type);
        match tokio::time::timeout(remaining, lookup).await {
            Err(_) => {
                self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                warn!(name = %name, "zone source timed out");
                Err(ResponseCode::ServFail)
            }
            Ok(Err(error)) => {
                self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                warn!(name = %name, error = %error, "zone source lookup failed");
                Err(ResponseCode::ServFail)
            }
            Ok(Ok(result)) => {
                if matches!(result.response, AuthorityResponse::External(_)) {
                    self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                    warn!(name = %name, "zone source returned an external response");
                    return Err(ResponseCode::ServFail);
                }
                // Only NXDOMAIN and NODATA are negative answers; anything else
                // on the negative channel is an error, and an error must never
                // be cached as NODATA.
                if let AuthorityResponse::Negative { response_code, .. } = &result.response
                    && *response_code != ResponseCode::NoError
                    && *response_code != ResponseCode::NXDomain
                {
                    self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        name = %name,
                        code = %response_code,
                        "zone source returned an error as a negative response"
                    );
                    return Err(ResponseCode::ServFail);
                }
                Ok(result)
            }
        }
    }
}

/// The cache key, value and TTL for a response. `External` is never cached,
/// and neither is `Overlay`: the source only ever produces `Answer`, so the
/// overlay variant is finalized by the `AuthorityHandler` wrapper after the
/// response was stored, if at all.
fn cached_form(
    name: &LowerName,
    record_type: RecordType,
    response: &AuthorityResponse,
) -> Option<(CacheKey, CachedValue, Option<u32>)> {
    match response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => Some((
            CacheKey::Positive {
                name: name.clone(),
                qtype: record_type,
            },
            CachedValue::Positive {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::Negative {
            response_code,
            soa,
            negative_ttl,
        } => {
            let key = if *response_code == ResponseCode::NXDomain {
                CacheKey::NxDomain { name: name.clone() }
            } else {
                CacheKey::NoData {
                    name: name.clone(),
                    qtype: record_type,
                }
            };
            Some((
                key,
                CachedValue::Negative {
                    response_code: *response_code,
                    soa: Arc::clone(soa),
                    negative_ttl: *negative_ttl,
                },
                Some(*negative_ttl),
            ))
        }
        AuthorityResponse::Referral {
            authorities,
            additionals,
        } => Some((
            CacheKey::Referral { cut: name.clone() },
            CachedValue::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            },
            min_ttl(authorities)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
        AuthorityResponse::External(_) => None,
        AuthorityResponse::Overlay { .. } => None,
    }
}

fn negative_ttl(soa: &Record) -> u32 {
    match &soa.data {
        RData::SOA(data) => data.minimum.min(soa.ttl),
        _ => soa.ttl,
    }
}

/// Exponential backoff after `failures` consecutive refresh failures: 1s, 2s,
/// 4s, 8s, 16s, then 30s (capped at 1 << 5 == 32).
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
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.inner.origin.zone_of(name) {
            return LookupControlFlow::Skip;
        }
        let deadline = Instant::now() + self.inner.config.query_timeout;
        let authoritative = self.authoritative();
        match self.resolve(name, record_type, deadline).await {
            Ok(response) if authoritative => LookupControlFlow::Break(Ok(response)),
            // An overlay is not the zone owner: a positive or referral still
            // wins over later plugins, while a negative is left to them. That
            // holds for a negative served from the overlay's own cache too:
            // the entry is a fall-through marker, not an answer. The source
            // never emits `External`, so that arm is unreachable.
            Ok(AuthorityResponse::Answer {
                answers,
                additionals,
            }) => LookupControlFlow::Break(Ok(AuthorityResponse::Overlay {
                answers,
                additionals,
            })),
            Ok(response @ AuthorityResponse::Referral { .. }) => {
                LookupControlFlow::Break(Ok(response))
            }
            Ok(_) => LookupControlFlow::Skip,
            Err(code) if authoritative => {
                LookupControlFlow::Break(Err(LookupError::ResponseCode(code)))
            }
            // A backend failure is provisional in overlay mode, so a later
            // resolver can answer; if none does, the chain still answers
            // SERVFAIL from this fallback.
            Err(code) => LookupControlFlow::Continue(Err(LookupError::ResponseCode(code))),
        }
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
        {
            let mut state = self.inner.state.write().expect("state lock poisoned");
            state.epoch += 1;
            state.retired_epoch = None;
        }
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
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
            .expect("cache lock poisoned")
            .clear_name(&lower, record_types);
    }
}
