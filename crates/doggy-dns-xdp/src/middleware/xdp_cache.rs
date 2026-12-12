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
use std::sync::atomic::{AtomicBool, Ordering};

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
    positive_ttl: u64,
    negative_ttl: u64,
    /// Set by the first failed duplication so the warning is emitted once per
    /// process instead of once per query: the failure repeats on every write
    /// that worker attempts, and the diagnostic value is in the first.
    warned_clone_failure: AtomicBool,
}

/// Sharing the template across threads is the whole point of the field, so
/// this assertion is the precondition made executable: `DnsCacheMap` is a
/// descriptor plus the map's descriptor data, nothing mutable inside.
const _: fn() = || {
    fn assert_sync<T: Sync>() {}
    assert_sync::<DnsCacheMap>();
};

thread_local! {
    /// This thread's own duplicate of the cache map, taken on its first write.
    ///
    /// A `BPF_MAP_UPDATE_ELEM` syscall is thread-safe against the same map, so
    /// handing every worker its own descriptor removes the lock rather than
    /// hiding it. Workers are long-lived, so the one duplication per thread
    /// amortises to nothing. The server installs exactly one of these
    /// middlewares per process, so one thread-local covers every write; a
    /// second instance sharing the process would have to key the handle by
    /// template as well.
    static CACHE_HANDLE: RefCell<Option<DnsCacheMap>> = const { RefCell::new(None) };
}

impl XdpCacheMiddleware {
    pub fn new(cache: DnsCacheMap, config: &XdpConfig) -> Self {
        Self {
            template: Arc::new(cache),
            positive_ttl: config.positive_ttl,
            negative_ttl: config.negative_ttl,
            warned_clone_failure: AtomicBool::new(false),
        }
    }
}

/// The kernel's RRL category bits for one cached response. A response the
/// userspace limiter would not charge (overlay/recursive positive) is stored
/// as `RRL_CATEGORY_NONE`, so a hit is never limited by the kernel either.
fn rrl_category_code(category: Option<RrlCategory>) -> u8 {
    match category {
        Some(RrlCategory::Positive) => RRL_CATEGORY_POSITIVE,
        Some(RrlCategory::Nodata) => RRL_CATEGORY_NODATA,
        Some(RrlCategory::NxDomain) => RRL_CATEGORY_NXDOMAIN,
        Some(RrlCategory::Referral) => RRL_CATEGORY_REFERRAL,
        None => RRL_CATEGORY_NONE,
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

        let Some(ref resp_bytes) = outcome.response_bytes else {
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

        // The payload writer admitted this reply, so the shape must classify;
        // return rather than guess if the two sides ever disagree.
        let shape = match xdp_cache_shape(request) {
            Some(XdpCacheShape::Plain) => 0,
            Some(XdpCacheShape::Edns) => CACHE_SHAPE_EDNS,
            None => return,
        };
        if shape == CACHE_SHAPE_EDNS && !payload_ends_with_clean_opt(resp_bytes) {
            tracing::warn!(
                qname = %qname,
                "EDNS cache payload does not end with a clean OPT; entry not written"
            );
            return;
        }

        // Use kernel-compatible monotonic clock for TTL expiry
        let now_ns = now_ktime_ns();

        let (key, value) = compute_cache_entry(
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
        );

        // The thread-local is borrowed and released inside this one synchronous
        // section: there is no `.await` between the borrow and its end, so the
        // handle cannot travel to another worker thread or outlive its own.
        CACHE_HANDLE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                match self.template.try_clone() {
                    Ok(handle) => *slot = Some(handle),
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
            let cache = slot.as_mut().expect("handle initialised above");
            if let Err(e) = cache.insert(&key, &value) {
                tracing::warn!(error = %e, qname = %qname, "failed to write XDP cache entry");
            }
        });
    }
}
