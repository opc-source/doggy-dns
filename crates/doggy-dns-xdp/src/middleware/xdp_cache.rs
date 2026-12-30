//! Cache-writing middleware for the XDP fast path (Linux only).
//!
//! This submodule is gated by `middleware.rs`; it may use `aya`-backed types
//! without per-item `cfg` attributes.

use crate::cache::{DnsCacheMap, now_ktime_ns};
use crate::middleware::{compute_cache_entry_with_key, payload_ends_with_clean_opt};
use crate::types::{
    CACHE_SHAPE_EDNS, CacheKey, RRL_CATEGORY_NODATA, RRL_CATEGORY_NONE, RRL_CATEGORY_NXDOMAIN,
    RRL_CATEGORY_POSITIVE, RRL_CATEGORY_REFERRAL,
};
use doggy_dns_basic::XdpConfig;
use doggy_dns_plugin::{
    Middleware, MiddlewareAction, RequestOutcome, RrlCategory, XdpCacheShape, xdp_cache_admission,
};
use hickory_proto::op::ResponseCode;
use hickory_server::server::Request;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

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
    /// In stale mode a request without a cacheable payload may retire an
    /// expired entry while a refresh rewrites it.
    stale_mode: bool,
    /// Per-key writer locks: serializes refreshes and stale retirements for
    /// the same name hash across worker threads in every mode, so a rewrite
    /// never competes with itself through the EEXIST remove-and-retry path.
    writers: [Mutex<()>; 64],
}

fn lock_writer(writers: &[Mutex<()>; 64], name_hash: u64) -> MutexGuard<'_, ()> {
    writers[name_hash as usize % writers.len()]
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            stale_mode: matches!(config.refresh_mode, doggy_dns_basic::XdpRefreshMode::Stale),
            writers: std::array::from_fn(|_| Mutex::new(())),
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
            && (!self.stale_mode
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

        // The handler classified the request once while preparing the
        // payload; reuse its admission hash and question length instead of
        // reparsing or hashing the raw wire again. A caller that builds
        // RequestOutcome directly leaves it unset, so fall back to classifying
        // the request here. A payload-less response with a recorded rejection
        // (weighted bypass) still retires an expired entry, so it reclassifies
        // to obtain the key; it can never reach the insert branch below.
        let admission = if payload.is_none() {
            outcome.resolve_retire_admission(|| xdp_cache_admission(request))
        } else {
            outcome.resolve_xdp_admission(|| xdp_cache_admission(request))
        };
        let Some(admission) = admission else {
            return;
        };
        let shape = match admission.shape {
            XdpCacheShape::Plain => 0,
            XdpCacheShape::Edns => CACHE_SHAPE_EDNS,
        };
        let key = CacheKey {
            name_hash: admission.name_hash,
            qtype_class: ((admission.qtype as u32) << 16) | (admission.qclass as u32),
            question_len: admission.question_len,
            shape,
            view_id: outcome.xdp_view_id,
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
            let Some((key, value)) = compute_cache_entry_with_key(
                key,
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
            (key, None)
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

            let _guard = lock_writer(&self.writers, key.name_hash);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_writer_lock_is_recovered() {
        let writers: [Mutex<()>; 64] = std::array::from_fn(|_| Mutex::new(()));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = writers[0].lock().expect("fresh writer lock");
            panic!("poison the cache writer lock");
        }));
        assert!(poisoned.is_err());
        assert!(writers[0].is_poisoned());
        let _guard = lock_writer(&writers, 0);
    }
}
