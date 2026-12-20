//! Cache-first resolution: hits, stale fallback and referral routing.

use super::super::cache::{CacheKey, CachedEntry, CachedValue, Slot};
use super::super::flight::FetchError;
use super::{LazyZoneHandler, Route, backoff};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType};
use std::sync::atomic::Ordering;
use tokio::time::Instant;

#[derive(Clone, Copy)]
enum CachedServe {
    Hit,
    Stale,
    OutageStale,
    RetiredHit,
}

impl LazyZoneHandler {
    pub(super) async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let (route, cut) = self.route(name, view);
        if crate::refreshing() && self.inner.health.is_down() {
            return Err(ResponseCode::ServFail);
        }
        if let Some(cut) = cut {
            // The parent owns DS at the cut; with DNSSEC RRsets refused this
            // phase, that answer is NODATA and needs no source.
            if cut == *name && record_type == RecordType::DS {
                let key = route.key(name, Slot::Typed(record_type));
                let current = self.peek(&key);
                if let Some(entry) = &current
                    && Instant::now() < entry.expires_at
                {
                    self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(entry.value.to_response());
                }
                self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
                let response = {
                    let state = self.inner.state.read().expect("state lock poisoned");
                    if state.epoch != route.epoch {
                        return Err(ResponseCode::ServFail);
                    }
                    self.apex_nodata(&state.metadata)
                };
                // DS comes directly from metadata and has no waiting readers.
                let _ = self.store_response(
                    name,
                    record_type,
                    route,
                    route.serial,
                    &response,
                    current.map(|entry| entry.revision),
                );
                return Ok(response);
            }
            let key = route.question(&cut, RecordType::NS);
            return self
                .resolve_cached(key, RecordType::NS, route, deadline)
                .await;
        }
        self.resolve_cached(
            route.question(name, record_type),
            record_type,
            route,
            deadline,
        )
        .await
    }

    async fn resolve_cached(
        &self,
        mut key: CacheKey,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let hit = self
            .inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .question_mut(&mut key);
        if let Some((slot, entry)) = hit {
            key.slot = slot;
            return self
                .handle_entry(&key, entry, record_type, route, deadline)
                .await;
        }
        self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
        if self.inner.health.is_down() {
            return self.fallback(&key, true).ok_or(ResponseCode::ServFail);
        }
        match self
            .resolve_miss(None, &key.owner.name, record_type, route, deadline)
            .await
        {
            Ok(response) => Ok(response),
            Err(FetchError::InvalidReferral | FetchError::Superseded) => {
                Err(ResponseCode::ServFail)
            }
            Err(FetchError::Unavailable) => self.fallback(&key, true).ok_or(ResponseCode::ServFail),
        }
    }

    /// Read an entry without judging its freshness; `handle_entry` and the DS
    /// branch decide what an expired entry means. Entries left over from an
    /// older zone epoch are invisible.
    fn peek(&self, key: &CacheKey) -> Option<std::sync::Arc<CachedEntry>> {
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .get(key)
    }

    /// A concurrent fill can turn a miss into a hit while SQL is pending.
    /// Only a cold miss can use the retired generation. A failed refresh
    /// must not restore an entry that was purged or superseded.
    fn fallback(&self, key: &CacheKey, allow_retired: bool) -> Option<AuthorityResponse> {
        if crate::refreshing() {
            return None;
        }
        let state = self.inner.state.read().expect("state lock poisoned");
        if state.epoch != key.owner.epoch {
            return None;
        }
        let (entry, retired) = {
            let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
            let current = cache.question(key).map(|(_, entry)| entry);
            if let Some(entry) = current {
                (entry, false)
            } else if allow_retired {
                let mut previous = key.clone();
                previous.owner.epoch = state.retired_epoch?;
                let entry = cache.peek(&previous)?;
                if !matches!(
                    entry.value,
                    CachedValue::Positive { .. } | CachedValue::Referral { .. }
                ) {
                    return None;
                }
                (entry, true)
            } else {
                return None;
            }
        };
        let now = Instant::now();
        let down = self.inner.health.is_down();
        if !down && entry.stale_for(now) > self.inner.config.max_stale {
            self.inner
                .stats
                .rejected_stale
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let serve = if retired {
            CachedServe::RetiredHit
        } else if now < entry.expires_at {
            CachedServe::Hit
        } else if down {
            CachedServe::OutageStale
        } else {
            CachedServe::Stale
        };
        Some(self.serve_cached(&entry, serve))
    }

    fn serve_cached(&self, entry: &CachedEntry, serve: CachedServe) -> AuthorityResponse {
        match serve {
            CachedServe::Hit => {
                self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);
            }
            CachedServe::Stale => {
                self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
            }
            CachedServe::OutageStale => {
                self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
                self.inner
                    .stats
                    .outage_stale_hits
                    .fetch_add(1, Ordering::Relaxed);
            }
            CachedServe::RetiredHit => {
                self.inner
                    .stats
                    .retired_hits
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        entry.value.to_response()
    }

    /// Serve a cached entry, refreshing an expired one or falling back to stale.
    async fn handle_entry(
        &self,
        key: &CacheKey,
        entry: std::sync::Arc<CachedEntry>,
        record_type: RecordType,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let name = &key.owner.name;
        let now = Instant::now();
        let refresh = crate::refreshing();
        if !refresh && now < entry.expires_at {
            let response = self.serve_cached(&entry, CachedServe::Hit);
            // A near-expiry hit is served from the cache; the refresh runs off
            // the request path and must not delay this answer.
            if !self.inner.health.is_down()
                && now >= entry.refresh_at
                && now >= entry.next_attempt_at
            {
                self.spawn_refresh(
                    (key.clone(), entry.revision),
                    name.clone(),
                    record_type,
                    route,
                );
            }
            return Ok(response);
        }
        // A confirmed source outage suspends the staleness bound: the entry is
        // still the best data this process has, and clearing it would turn the
        // outage into an immediate SERVFAIL.
        if self.inner.health.is_down() {
            return if refresh {
                Err(ResponseCode::ServFail)
            } else {
                Ok(self.serve_cached(&entry, CachedServe::OutageStale))
            };
        }
        let over_age = entry.stale_for(now) > self.inner.config.max_stale;
        if !refresh && !over_age && now < entry.next_attempt_at {
            return Ok(self.serve_cached(&entry, CachedServe::Stale));
        }
        match self
            .resolve_miss(
                Some((key.clone(), entry.revision)),
                name,
                record_type,
                route,
                deadline,
            )
            .await
        {
            Ok(response) => {
                self.inner.stats.refreshes.fetch_add(1, Ordering::Relaxed);
                Ok(response)
            }
            Err(FetchError::InvalidReferral | FetchError::Superseded) => {
                Err(ResponseCode::ServFail)
            }
            Err(FetchError::Unavailable) => self
                .fallback(&route.question(name, record_type), false)
                .ok_or(ResponseCode::ServFail),
        }
    }

    pub(super) fn mark_failure(&self, key: &CacheKey, revision: u64, epoch: u64) {
        let state = self.inner.state.read().expect("state lock poisoned");
        if epoch != state.epoch {
            return;
        }
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        if let Some(entry) = cache.current_mut(key, revision) {
            entry.failures = entry.failures.saturating_add(1);
            entry.next_attempt_at = Instant::now() + backoff(entry.failures);
        }
    }
}
