//! Cache-first resolution: hits, stale fallback and referral routing.

use super::super::cache::{CacheKey, CachedEntry};
use super::{FlightKey, LazyZoneHandler, Route, backoff};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RecordType};
use std::sync::atomic::Ordering;
use tokio::time::Instant;
use tracing::warn;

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
                let key = CacheKey::NoData {
                    view,
                    name: name.clone(),
                    qtype: record_type,
                };
                if let Some(entry) = self.peek(&key, route.epoch)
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
                self.store_response(name, record_type, route, &response, None);
                return Ok(response);
            }
            return self.referral(cut, route, deadline).await;
        }

        let keys = query_keys(name, record_type, view);
        for key in &keys {
            if let Some(entry) = self.peek(key, route.epoch) {
                return self
                    .handle_entry(key, entry, name, record_type, route, deadline)
                    .await;
            }
        }

        self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
        if self.inner.health.is_down() {
            return self
                .retired_response(&keys, route.epoch)
                .ok_or(ResponseCode::ServFail);
        }

        let flight_key = FlightKey::Query {
            epoch: route.epoch,
            view,
            name: name.clone(),
            qtype: record_type,
        };
        match self
            .resolve_miss(flight_key, None, name, record_type, route, deadline)
            .await
        {
            Ok(response) => Ok(response),
            Err(code) if crate::refreshing() => Err(code),
            Err(code) => self.retired_response(&keys, route.epoch).ok_or(code),
        }
    }

    async fn referral(
        &self,
        cut: LowerName,
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let view = route.view;
        let key = CacheKey::Referral {
            view,
            cut: cut.clone(),
        };
        let response = match self.peek(&key, route.epoch) {
            Some(entry) => {
                self.handle_entry(&key, entry, &cut, RecordType::NS, route, deadline)
                    .await?
            }
            None => {
                self.inner.stats.misses.fetch_add(1, Ordering::Relaxed);
                if self.inner.health.is_down() {
                    self.retired_response(std::slice::from_ref(&key), route.epoch)
                        .ok_or(ResponseCode::ServFail)?
                } else {
                    let flight_key = FlightKey::Referral {
                        epoch: route.epoch,
                        view,
                        cut: cut.clone(),
                    };
                    match self
                        .resolve_miss(flight_key, None, &cut, RecordType::NS, route, deadline)
                        .await
                    {
                        Ok(response) => response,
                        Err(code) if crate::refreshing() => return Err(code),
                        Err(code) => self
                            .retired_response(std::slice::from_ref(&key), route.epoch)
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
    pub(super) fn peek(&self, key: &CacheKey, epoch: u64) -> Option<CachedEntry> {
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        let entry = cache.get(key)?;
        (entry.epoch == epoch).then_some(entry)
    }

    /// The previous generation's entry for `key`. A confirmed source outage
    /// suspends the staleness bound; while the source is healthy, the retired
    /// entry still has to be within `max_stale` to be served.
    fn peek_retired(&self, key: &CacheKey, epoch: u64) -> Option<CachedEntry> {
        let state = self.inner.state.read().expect("state lock poisoned");
        // A newly retired answer may now sit below a delegation.
        if state.epoch != epoch {
            return None;
        }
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

    fn retired_response(&self, keys: &[CacheKey], epoch: u64) -> Option<AuthorityResponse> {
        for key in keys {
            // An update may have added the name or type, so a retired negative
            // is not safe to serve: a false authoritative NXDOMAIN/NODATA is
            // worse than SERVFAIL. Only positives and referrals fall back.
            if matches!(key, CacheKey::NxDomain { .. } | CacheKey::NoData { .. }) {
                continue;
            }
            if let Some(entry) = self.peek_retired(key, epoch) {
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
        route: Route,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let view = route.view;
        let now = Instant::now();
        let refresh = crate::refreshing();
        if !refresh && now < entry.expires_at {
            self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);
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
        let over_age = entry.stale_for(now) > self.inner.config.max_stale;
        if !refresh && !over_age && now < entry.next_attempt_at {
            self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(entry.value.to_response());
        }
        let flight_key = FlightKey::Query {
            epoch: route.epoch,
            view,
            name: name.clone(),
            qtype: record_type,
        };
        match self
            .resolve_miss(
                flight_key,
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
            Err(code) if refresh || route.epoch != self.epoch() => Err(code),
            // Waiting for the source or a flight leader can exhaust the stale window.
            Err(code)
                if over_age
                    || (entry.stale_for(Instant::now()) > self.inner.config.max_stale
                        && !self.inner.health.is_down()) =>
            {
                self.inner
                    .stats
                    .rejected_stale
                    .fetch_add(1, Ordering::Relaxed);
                Err(code)
            }
            // The leader already recorded the failure; serve the stale entry.
            Err(_) => {
                self.inner.stats.stale_hits.fetch_add(1, Ordering::Relaxed);
                Ok(entry.value.to_response())
            }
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

pub(super) fn query_keys(name: &LowerName, record_type: RecordType, view: u32) -> [CacheKey; 3] {
    [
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
    ]
}
