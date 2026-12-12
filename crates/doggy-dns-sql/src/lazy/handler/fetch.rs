//! Singleflight misses, cache stores and source reads.

use super::super::cache::{CacheKey, CachedEntry, CachedValue};
use super::super::flight::FlightState;
use super::{FlightKey, LazyZoneHandler, cached_form};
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
        replace: Option<CacheKey>,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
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
                    self.cached_after_success(replace.as_ref(), name, record_type, view)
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
        let result = self.fetch_checked(name, record_type, view, deadline).await;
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
                self.store_response(name, record_type, view, &response, epoch);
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
        view: u32,
    ) -> Option<AuthorityResponse> {
        let epoch = self.epoch();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        if let Some(entry) = fallback.and_then(|key| cache.get(key))
            && entry.epoch == epoch
        {
            return Some(entry.value.to_response());
        }
        for key in [
            CacheKey::NxDomain {
                view,
                name: name.clone(),
            },
            CacheKey::NoData {
                view,
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Positive {
                view,
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Referral {
                view,
                cut: name.clone(),
            },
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
    pub(super) fn spawn_refresh(
        &self,
        key: CacheKey,
        name: LowerName,
        record_type: RecordType,
        view: u32,
    ) {
        let flight_key = FlightKey::Query {
            view,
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
            handler
                .background_refresh(flight_key, key, name, record_type, view, deadline)
                .await;
        });
    }

    async fn background_refresh(
        &self,
        flight_key: FlightKey,
        old_key: CacheKey,
        name: LowerName,
        record_type: RecordType,
        view: u32,
        deadline: Instant,
    ) {
        let mut flight = self.inner.flights.join(flight_key);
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
        let result = self.fetch_checked(&name, record_type, view, deadline).await;
        drop(permit);
        match result {
            Ok((response, epoch)) => {
                self.inner
                    .cache
                    .lock()
                    .expect("cache lock poisoned")
                    .remove(&old_key);
                self.store_response(&name, record_type, view, &response, epoch);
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
    }

    /// Store a response under the epoch it was validated against, so an epoch
    /// bump between validation and the write cannot leave a stale entry visible
    /// to `peek`'s epoch filter.
    pub(super) fn store_response(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
        response: &AuthorityResponse,
        epoch: u64,
    ) {
        let Some((key, value, ttl)) = cached_form(name, record_type, view, response) else {
            return;
        };
        // An overlay caches its negatives too: they are correct data, and the
        // client-facing rule is enforced by `AuthorityHandler::lookup`, which
        // still classifies `Negative` as `Skip`. A cached negative is only a
        // fall-through marker — never answered — and sharing it keeps a
        // singleflight follower waking after the leader's negative from
        // answering `SERVFAIL` while the leader skips.
        // No TTL means no records to derive one from: an empty answer is not
        // cached, rather than cached with a lifetime nothing vouched for.
        let Some(ttl) = ttl else {
            return;
        };
        let ttl = Duration::from_secs(u64::from(ttl));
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
        view: u32,
        deadline: Instant,
    ) -> Result<(AuthorityResponse, u64), ResponseCode> {
        let epoch = self.epoch();
        for _ in 0..2 {
            let result = self.fetch(name, record_type, view, deadline).await?;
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
        view: u32,
        deadline: Instant,
    ) -> Result<LookupResult, ResponseCode> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ResponseCode::ServFail);
        }
        let lookup = self
            .inner
            .source
            .lookup(&self.inner.origin, view, name, record_type);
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
