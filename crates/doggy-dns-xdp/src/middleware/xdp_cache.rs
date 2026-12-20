//! Cache-writing middleware for the XDP fast path (Linux only).
//!
//! This submodule is gated by `middleware.rs`; it may use `aya`-backed types
//! without per-item `cfg` attributes.

use crate::cache::{DnsCacheMap, now_ktime_ns};
use crate::middleware::{compute_cache_entry, payload_ends_with_clean_opt};
use crate::types::{
    CACHE_SHAPE_EDNS, RRL_CATEGORY_NODATA, RRL_CATEGORY_NONE, RRL_CATEGORY_NXDOMAIN,
    RRL_CATEGORY_POSITIVE, RRL_CATEGORY_REFERRAL,
};
use doggy_dns_basic::XdpConfig;
use doggy_dns_plugin::{
    Middleware, MiddlewareAction, RequestOutcome, RrlCategory, XdpCacheShape, xdp_cache_shape,
};
use hickory_proto::op::ResponseCode;
use hickory_server::server::Request;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Middleware that populates the XDP DNS cache after each request.
///
/// After the authority chain resolves a query, this middleware writes the
/// response bytes and TTL into the BPF map so that subsequent identical
/// queries can be served directly by the XDP program in kernel space.
pub struct XdpCacheMiddleware {
    /// The handle handed over by the manager. It is never written through: it
    /// exists so each worker thread can duplicate it once (a duplicated file
    /// descriptor, i.e. the same kernel map) and then write without a lock.
    template: Arc<DnsCacheMap>,
    instance_id: u64,
    positive_ttl: u64,
    negative_ttl: u64,
    /// Set by the first failed duplication so the warning is emitted once per
    /// process instead of once per query: the failure repeats on every write
    /// that worker attempts, and the diagnostic value is in the first.
    warned_clone_failure: AtomicBool,
    // A failed admission must not delete a concurrently refreshed answer.
    stale_writers: Option<[std::sync::Mutex<()>; 64]>,
}

/// Sharing the template across threads is the whole point of the field, so
/// this assertion is the precondition made executable: `DnsCacheMap` is a
/// descriptor plus the map's descriptor data, nothing mutable inside.
const _: fn() = || {
    fn assert_sync<T: Sync>() {}
    assert_sync::<DnsCacheMap>();
};

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// This thread's own duplicate of the cache map, taken on its first write.
    ///
    /// A `BPF_MAP_UPDATE_ELEM` syscall is thread-safe against the same map, so
    /// handing every worker its own descriptor removes the lock rather than
    /// hiding it. Workers are long-lived, so the one duplication per thread
    /// amortises to nothing. The entry is keyed by a monotonic instance id so
    /// a second middleware instance in the same process never writes through
    /// the first instance's map descriptor, even after the first is dropped.
    static CACHE_HANDLE: RefCell<Option<(u64, DnsCacheMap)>> = const { RefCell::new(None) };
}

impl XdpCacheMiddleware {
    pub fn new(cache: DnsCacheMap, config: &XdpConfig) -> Self {
        Self {
            template: Arc::new(cache),
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            positive_ttl: config.positive_ttl,
            negative_ttl: config.negative_ttl,
            warned_clone_failure: AtomicBool::new(false),
            stale_writers: matches!(config.refresh_mode, doggy_dns_basic::XdpRefreshMode::Stale)
                .then(|| std::array::from_fn(|_| std::sync::Mutex::new(()))),
        }
    }
}

/// Kernel bucket code stamped even if RRL is currently disabled.
fn rrl_category_code(category: Option<RrlCategory>) -> u8 {
    match category {
        Some(RrlCategory::Positive) => RRL_CATEGORY_POSITIVE,
        Some(RrlCategory::Nodata) => RRL_CATEGORY_NODATA,
        Some(RrlCategory::NxDomain) => RRL_CATEGORY_NXDOMAIN,
        Some(RrlCategory::Referral) => RRL_CATEGORY_REFERRAL,
        None | Some(RrlCategory::Error) => RRL_CATEGORY_NONE,
    }
}

impl Middleware for XdpCacheMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    fn after_request(&self, request: &Request, _duration_ms: u64, outcome: &RequestOutcome) {
        // Only cache NoError (positive or NODATA) and NXDomain responses
        if outcome.response_code != ResponseCode::NoError
            && outcome.response_code != ResponseCode::NXDomain
        {
            return;
        }

        let payload = outcome.response_bytes.as_deref();
        if payload.is_none()
            && (self.stale_writers.is_none()
                || outcome.xdp_rrl_category.is_none()
                || outcome.rrl.is_some_and(|v| !v.log_only))
        {
            return;
        };

        let request_info = match request.request_info() {
            Ok(info) => info,
            Err(e) => {
                tracing::warn!(error = %e, "failed to get request info for XDP cache");
                return;
            }
        };

        let qname = request_info.query.name();
        let qtype = u16::from(request_info.query.query_type());
        let qclass = u16::from(request_info.query.query_class());

        // The handler classified the request once while preparing the
        // payload; reuse that shape instead of reparsing the raw wire. A
        // caller that builds RequestOutcome directly leaves it unset, so fall
        // back to classifying the request here.
        let shape = match outcome.xdp_shape {
            Some(XdpCacheShape::Plain) => 0,
            Some(XdpCacheShape::Edns) => CACHE_SHAPE_EDNS,
            None => match xdp_cache_shape(request) {
                Some(XdpCacheShape::Plain) => 0,
                Some(XdpCacheShape::Edns) => CACHE_SHAPE_EDNS,
                None => return,
            },
        };
        if shape == CACHE_SHAPE_EDNS
            && payload.is_some_and(|bytes| !payload_ends_with_clean_opt(bytes))
        {
            tracing::warn!(
                qname = %qname,
                "EDNS cache payload does not end with a clean OPT; entry not written"
            );
            return;
        }

        // Use kernel-compatible monotonic clock for TTL expiry
        let now_ns = now_ktime_ns();

        let (key, value) = if let Some(resp_bytes) = payload {
            let Some((key, value)) = compute_cache_entry(
                qname,
                qtype,
                qclass,
                shape,
                outcome.xdp_view_id,
                outcome.negative,
                rrl_category_code(outcome.xdp_rrl_category),
                resp_bytes,
                outcome.min_answer_ttl,
                self.positive_ttl,
                self.negative_ttl,
                now_ns,
            ) else {
                tracing::debug!(
                    qname = %qname,
                    bytes = resp_bytes.len(),
                    "response exceeds XDP cache capacity; entry not written"
                );
                return;
            };
            (key, Some(value))
        } else {
            (
                crate::cache::make_cache_key(qname, qtype, qclass, shape, outcome.xdp_view_id),
                None,
            )
        };

        // The thread-local is borrowed and released inside this one synchronous
        // section: there is no `.await` between the borrow and its end, so the
        // handle cannot travel to another worker thread or outlive its own.
        CACHE_HANDLE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|(key, _)| *key != self.instance_id)
            {
                *slot = None;
            }
            if slot.is_none() {
                match self.template.try_clone() {
                    Ok(handle) => *slot = Some((self.instance_id, handle)),
                    Err(error) => {
                        // Without a handle of its own this worker cannot write
                        // at all; the fast path just misses until one succeeds.
                        // The flag is diagnostic only, so `Relaxed` is enough;
                        // only the first failure is worth a line in the log.
                        if !self.warned_clone_failure.swap(true, Ordering::Relaxed) {
                            tracing::warn!(
                                error = %error,
                                "failed to duplicate the XDP cache map for this worker, \
                                 entry not written"
                            );
                        }
                        return;
                    }
                }
            }
            let (_, cache) = slot.as_mut().expect("handle initialised above");

            let _guard = self.stale_writers.as_ref().map(|locks| {
                locks[key.name_hash as usize % locks.len()]
                    .lock()
                    .expect("cache writer lock")
            });
            let Some(value) = value else {
                if let Err(error) = cache.retire_stale(&key, now_ns) {
                    tracing::warn!(%error, %qname, "failed to retire stale XDP entry");
                }
                return;
            };
            if let Err(e) = cache.insert(&key, &value) {
                tracing::warn!(error = %e, qname = %qname, "failed to write XDP cache entry");
            }
        });
    }
}
