//! Singleflight misses, cache stores and source reads.

use super::super::cache::{CacheKey, CachedEntry, CachedValue};
use super::super::flight::FlightState;

use super::{FlightKey, LazyZoneHandler, Route, cached_form};
use crate::LookupResult;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType, SerialNumber};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

impl LazyZoneHandler {
    /// Fetch one miss through the singleflight group: the leader reads the
    /// source and stores the result, a follower waits for the leader's outcome.
    /// A source failure returns its code; the caller may still fall back to a
    /// retired generation.
    pub(super) async fn resolve_miss(
        &self,
        flight_key: FlightKey,
        replace: Option<(CacheKey, u64)>,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let admin = crate::refreshing();
        let mut flight = self.inner.flights.join(flight_key, admin);
        if !flight.is_leader() {
            if !admin && flight.queued() {
                self.inner
                    .stats
                    .rejected_inflight
                    .fetch_add(1, Ordering::Relaxed);
                return Err(ResponseCode::ServFail);
            }
            let state = match tokio::time::timeout_at(deadline, flight.wait()).await {
                Ok(state) => state,
                Err(_) => return Err(ResponseCode::ServFail),
            };
            // The result may never fit in the LRU, or may already be evicted.
            if let FlightState::Succeeded(value, epoch) = state
                && epoch == self.epoch()
            {
                return Ok(value.to_response());
            }
            return Err(ResponseCode::ServFail);
        }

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
                flight.finish(FlightState::Failed);
                return Err(ResponseCode::ServFail);
            }
        };
        if admin {
            flight.admitted();
        }
        let result = self.fetch_checked(name, record_type, route, deadline).await;
        drop(permit);
        match result {
            Ok(response) => {
                let outcome =
                    self.store_response(name, record_type, route, &response, replace.as_ref());
                flight.finish(outcome);
                Ok(response)
            }
            Err(code) => {
                // Only the leader owns the attempt, so only it records the
                // failure: a follower stamping its older snapshot afterwards
                // could overwrite an entry the leader (or a later refresh)
                // already replaced. A refused permit is not an attempt either.
                if let Some((key, revision)) = replace {
                    self.mark_failure(&key, revision, route.epoch);
                }
                flight.finish(FlightState::Failed);
                Err(code)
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
        let flight_key = FlightKey::Query {
            epoch: route.epoch,
            view: route.view,
            name: name.clone(),
            qtype: record_type,
        };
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
            handler
                .background_refresh(flight_key, old, name, record_type, route, deadline)
                .await;
        });
    }

    async fn background_refresh(
        &self,
        flight_key: FlightKey,
        old: (CacheKey, u64),
        name: LowerName,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) {
        let mut flight = self.inner.flights.join(flight_key, false);
        if !flight.is_leader() {
            let _ = flight.wait().await;
            return;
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
                return;
            }
        };
        let result = self
            .fetch_checked(&name, record_type, route, deadline)
            .await;
        drop(permit);
        match result {
            Ok(response) => {
                let outcome = self.store_response(&name, record_type, route, &response, Some(&old));
                self.inner.stats.refreshes.fetch_add(1, Ordering::Relaxed);
                flight.finish(outcome);
            }
            Err(_) => {
                // A failed refresh keeps the entry: it is still served stale
                // until `max_stale`, and the backoff spaces out the retries.
                self.mark_failure(&old.0, old.1, route.epoch);
                flight.finish(FlightState::Failed);
            }
        }
    }

    /// Store a response under the epoch it was validated against, so an epoch
    /// bump between validation and the write cannot leave a stale entry visible
    /// to `peek`'s epoch filter.
    pub(super) fn store_response(
        &self,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        response: &AuthorityResponse,
        replace: Option<&(CacheKey, u64)>,
    ) -> FlightState {
        let epoch = route.epoch;
        let prepared =
            cached_form(name, record_type, route.view, response).map(|(key, value, ttl)| {
                // Overlay negatives are shared fall-through markers. Empty
                // answers have no TTL and only reach singleflight followers.
                let entry = ttl.map(|ttl| {
                    let ttl = self.cache_ttl(&value, ttl);
                    CachedEntry::new(value.clone(), ttl, Instant::now(), epoch)
                });
                (key, value, entry)
            });
        // A late refresh must neither evict a retired answer nor overwrite a
        // newer generation. Commit both changes under the same epoch guard.
        let state = self.inner.state.read().expect("state lock poisoned");
        if epoch != state.epoch {
            return FlightState::Failed;
        }
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        let Some((key, value, entry)) = prepared else {
            return FlightState::Failed;
        };
        let current = replace.is_none_or(|(old, revision)| {
            if matches!(old, CacheKey::NxDomain { .. })
                && matches!(key, CacheKey::Positive { .. } | CacheKey::NoData { .. })
            {
                cache.consume_nxdomain(
                    &super::resolve::query_keys(name, record_type, route.view),
                    epoch,
                    *revision,
                )
            } else {
                cache.remove_if_current(old, *revision)
            }
        });
        if current && let Some(entry) = entry {
            cache.insert(key, entry);
        }
        FlightState::Succeeded(value, epoch)
    }

    fn cache_ttl(&self, value: &CachedValue, ttl: u32) -> Duration {
        let ttl = Duration::from_secs(u64::from(ttl));
        match value {
            CachedValue::Negative { .. } | CachedValue::ChainedNegative { .. } => {
                match self.inner.config.negative_ttl_cap {
                    Some(cap) => ttl.min(Duration::from_secs(u64::from(cap))),
                    None => ttl,
                }
            }
            _ => ttl.max(self.inner.config.min_cache_ttl),
        }
    }

    /// Keep the original delegation decision and epoch across retries.
    /// Only a fresh route can use the new serial without checking for cuts.
    async fn fetch_checked(
        &self,
        name: &LowerName,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        for _ in 0..2 {
            let result = self.fetch(name, record_type, route, deadline).await?;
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
                return Ok(result.response);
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
        route: Route,
        deadline: Instant,
    ) -> Result<LookupResult, ResponseCode> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ResponseCode::ServFail);
        }
        let lookup = self.inner.source.lookup_routed(
            &self.inner.origin,
            route.view,
            name,
            record_type,
            Some((route.serial, route.authoritative)),
        );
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
                if let AuthorityResponse::Negative { response_code, .. }
                | AuthorityResponse::ChainedNegative { response_code, .. } = &result.response
                    && !matches!(
                        response_code,
                        ResponseCode::NoError | ResponseCode::NXDomain
                    )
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
