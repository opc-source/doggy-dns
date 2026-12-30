//! Singleflight misses, cache stores and source reads.

use super::super::cache::{BoundedCache, CacheKey, CachedEntry, CachedValue, Commit, PendingRead};
use super::super::flight::{FetchError, Flight, FlightResult};

use super::{LazyZoneHandler, Owner, Route, cached_form};
use crate::LookupResult;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType, SerialNumber};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// Minimum interval between source-failure warnings for one zone handler.
const SOURCE_FAILURE_WARN_INTERVAL_SECS: u64 = 5;

impl LazyZoneHandler {
    fn source_failure_warn_allowed(&self) -> bool {
        let now = u64::try_from(doggy_dns_basic::time::unix_now_secs()).unwrap_or(0);
        let last = self.inner.last_source_warn_secs.load(Ordering::Relaxed);
        if now.saturating_sub(last) < SOURCE_FAILURE_WARN_INTERVAL_SECS {
            return false;
        }
        self.inner
            .last_source_warn_secs
            .store(now, Ordering::Relaxed);
        true
    }

    /// Fetch one miss through the singleflight group: the leader reads the
    /// source and stores the result, a follower waits for the leader's outcome.
    /// A source failure returns its code; the caller may still fall back to a
    /// retired generation.
    pub(super) async fn resolve_miss(
        &self,
        replace: Option<(CacheKey, u64)>,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, FetchError> {
        let admin = crate::refreshing();
        // Keep the serial through eviction until the last waiter has checked it.
        let read = BoundedCache::begin_read(&self.inner.cache, route.owner(name));
        let mut retry = false;
        loop {
            let mut flight = self
                .inner
                .flights
                .join((read.owner.clone(), record_type), admin);
            let answer = if flight.is_leader() {
                self.lead_miss(flight, replace.as_ref(), route, deadline, &read, retry)
                    .await
            } else if !admin && flight.queued() {
                self.inner
                    .stats
                    .rejected_inflight
                    .fetch_add(1, Ordering::Relaxed);
                Err(FetchError::Unavailable)
            } else {
                let result = tokio::time::timeout_at(deadline, flight.wait())
                    .await
                    .unwrap_or(Err(FetchError::Unavailable));
                self.shared_answer(route.question(name, record_type), result)
            };
            match answer {
                Err(FetchError::Superseded)
                    if !retry && Instant::now() < deadline && !self.inner.health.is_down() =>
                {
                    retry = true
                }
                // A failed retry must not resurrect retired data.
                Err(_) if retry => return Err(FetchError::Superseded),
                answer => return answer,
            }
        }
    }

    /// Another type can advance the name while a follower waits, including
    /// between a successful commit and delivery of the notification.
    fn shared_answer(
        &self,
        mut key: CacheKey,
        result: FlightResult,
    ) -> Result<AuthorityResponse, FetchError> {
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.epoch != key.owner.epoch {
            return Err(FetchError::Unavailable);
        }
        let mut cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match result {
            Ok((value, serial)) if cache.still_current(&key.owner, serial) => {
                Ok(value.to_response())
            }
            Ok(_) | Err(FetchError::Superseded) => cache
                .question_mut(&mut key)
                .filter(|(_, entry)| Instant::now() < entry.expires_at)
                .map(|(_, entry)| entry.value.to_response())
                .ok_or(FetchError::Superseded),
            Err(error) => Err(error),
        }
    }

    async fn lead_miss(
        &self,
        flight: Flight<(Owner, RecordType)>,
        replace: Option<&(CacheKey, u64)>,
        route: Route,
        deadline: Instant,
        read: &PendingRead<'_>,
        retry: bool,
    ) -> Result<AuthorityResponse, FetchError> {
        let (owner, record_type) = flight.key();
        let name = &owner.name;
        let admin = crate::refreshing();
        let permit = if admin {
            tokio::time::timeout_at(deadline, self.inner.permits.acquire())
                .await
                .ok()
                .and_then(Result::ok)
        } else {
            self.inner.permits.try_acquire().ok()
        };
        let permit = match permit {
            Some(permit) => permit,
            None => {
                self.inner
                    .stats
                    .rejected_inflight
                    .fetch_add(1, Ordering::Relaxed);
                warn!(name = %name, "in-flight limit reached; answering SERVFAIL");
                flight.finish(Err(FetchError::Unavailable));
                return Err(FetchError::Unavailable);
            }
        };
        if admin {
            flight.admitted();
        }
        let result = self
            .fetch_and_store(read, *record_type, route, deadline, replace)
            .await;
        drop(permit);
        match result {
            Ok((response, outcome)) => {
                // Only the original reader may finish with its private snapshot.
                let rejection = outcome.as_ref().err().copied();
                flight.finish(outcome);
                if retry && let Some(error) = rejection {
                    return Err(error);
                }
                Ok(response)
            }
            Err(error) => {
                // Only the leader owns the attempt, so only it records the
                // failure: a follower stamping its older snapshot afterwards
                // could overwrite an entry the leader (or a later refresh)
                // already replaced. A refused permit is not an attempt either.
                if error == FetchError::Unavailable
                    && let Some((key, revision)) = replace
                {
                    self.mark_failure(key, *revision, route.epoch);
                }
                flight.finish(Err(error));
                Err(error)
            }
        }
    }

    /// Start a background refresh unless one is already running for this key.
    /// The entry keeps being served until the refresh replaces it.
    pub(super) fn spawn_refresh(
        &self,
        old: (CacheKey, u64),
        name: LowerName,
        record_type: RecordType,
        route: Route,
    ) {
        let flight_key = (route.owner(&name), record_type);
        if self.inner.flights.in_flight(&flight_key) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let handler = LazyZoneHandler { inner };
            if handler.epoch() != route.epoch {
                return;
            }
            let deadline = Instant::now() + handler.inner.config.query_timeout;
            let read = BoundedCache::begin_read(&handler.inner.cache, flight_key.0.clone());
            let flight = handler.inner.flights.join(flight_key, false);
            if flight.is_leader()
                && handler
                    .lead_miss(flight, Some(&old), route, deadline, &read, false)
                    .await
                    .is_ok()
            {
                handler
                    .inner
                    .stats
                    .refreshes
                    .fetch_add(1, Ordering::Relaxed);
            }
        });
    }

    async fn fetch_and_store(
        &self,
        read: &PendingRead<'_>,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
        replace: Option<&(CacheKey, u64)>,
    ) -> Result<(AuthorityResponse, FlightResult), FetchError> {
        let name = &read.owner.name;
        let LookupResult { serial, response } = self
            .fetch_checked(read, record_type, route, deadline)
            .await?;
        // An NS answer for a removed cut cannot answer the original child
        // question. Reject it before publication, including background reads.
        if route.delegated && !matches!(response, AuthorityResponse::Referral { .. }) {
            self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
            warn!(cut = %name, "zone source did not return a referral for a cut");
            return Err(FetchError::InvalidReferral);
        }
        let outcome = self.store_response(
            name,
            record_type,
            route,
            serial,
            &response,
            replace.map(|(_, revision)| *revision),
        );
        Ok((response, outcome))
    }

    pub(super) fn store_response(
        &self,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        serial: u32,
        response: &AuthorityResponse,
        observed: Option<u64>,
    ) -> FlightResult {
        let epoch = route.epoch;
        let views = self.inner.views.load();
        if route.view != doggy_dns_basic::view::DEFAULT_VIEW_ID
            && views.data_view_name(route.view) == doggy_dns_basic::view::DEFAULT_VIEW_NAME
        {
            return Err(FetchError::Unavailable);
        }
        let prepared = cached_form(name, record_type, route, response).map(|(key, value, ttl)| {
            // Overlay negatives are shared fall-through markers. Empty
            // answers have no TTL and only reach singleflight followers.
            let entry = ttl.map(|ttl| {
                let ttl = self.cache_ttl(&value, ttl);
                CachedEntry::new(value.clone(), ttl, Instant::now())
            });
            (key, value, entry)
        });
        // A late refresh must neither evict a retired answer nor overwrite a
        // newer generation. Commit both changes under the same epoch guard.
        let state = self
            .inner
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if epoch != state.epoch {
            return Err(FetchError::Unavailable);
        }
        let mut cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((key, value, entry)) = prepared else {
            return Err(FetchError::Unavailable);
        };
        match cache.commit(key, serial, observed, entry) {
            Commit::Accepted => Ok((value, serial)),
            Commit::Superseded => Err(FetchError::Superseded),
        }
    }

    fn cache_ttl(&self, value: &CachedValue, ttl: u32) -> Duration {
        match value {
            CachedValue::Negative { .. } | CachedValue::ChainedNegative { .. } => {
                let secs = crate::query::negative_ttl(ttl, self.inner.config.negative_ttl_cap);
                Duration::from_secs(u64::from(secs))
            }
            _ => Duration::from_secs(u64::from(ttl)).max(self.inner.config.min_cache_ttl),
        }
    }

    /// Keep the original delegation decision and epoch across retries.
    /// Only a fresh route can use the new serial without checking for cuts.
    async fn fetch_checked(
        &self,
        read: &PendingRead<'_>,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<LookupResult, FetchError> {
        let name = &read.owner.name;
        for _ in 0..2 {
            let result = self.fetch(name, record_type, route, deadline).await?;
            // A concurrent publication can supersede a valid private read.
            // A version already obsolete at admission is invalid even for the leader.
            let serial = SerialNumber::new(result.serial);
            if serial >= SerialNumber::new(self.serial())
                && read.floor.is_none_or(|known| serial >= known)
            {
                return Ok(result);
            }
            warn!(name = %name, serial = result.serial, "source serial behind or incomparable with known serial");
        }
        Err(FetchError::Unavailable)
    }

    async fn fetch(
        &self,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<LookupResult, FetchError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(FetchError::Unavailable);
        }
        let lookup = self.inner.source.lookup_routed(
            &self.inner.origin,
            route.view,
            name,
            record_type,
            Some((route.serial, route.authoritative, route.has_cuts)),
        );
        match tokio::time::timeout(remaining, lookup).await {
            Err(_) => {
                self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                if self.source_failure_warn_allowed() {
                    warn!(name = %name, "zone source timed out");
                }
                Err(FetchError::Unavailable)
            }
            Ok(Err(error)) => {
                self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                if self.source_failure_warn_allowed() {
                    warn!(name = %name, error = %error, "zone source lookup failed");
                }
                Err(FetchError::Unavailable)
            }
            Ok(Ok(result)) => {
                if matches!(result.response, AuthorityResponse::External(_)) {
                    self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                    if self.source_failure_warn_allowed() {
                        warn!(name = %name, "zone source returned an external response");
                    }
                    return Err(FetchError::Unavailable);
                }
                // Only NXDOMAIN and NODATA are negative answers; anything else
                // on the negative channel is an error, and an error must never
                // be cached as NODATA.
                if let AuthorityResponse::Negative { response_code, .. }
                | AuthorityResponse::ChainedNegative { response_code, .. } = &result.response
                    && !matches!(
                        response_code,
                        ResponseCode::NoError | ResponseCode::NXDomain
                    )
                {
                    self.inner.stats.failures.fetch_add(1, Ordering::Relaxed);
                    if self.source_failure_warn_allowed() {
                        warn!(
                            name = %name,
                            code = %response_code,
                            "zone source returned an error as a negative response"
                        );
                    }
                    return Err(FetchError::Unavailable);
                }
                Ok(result)
            }
        }
    }
}
