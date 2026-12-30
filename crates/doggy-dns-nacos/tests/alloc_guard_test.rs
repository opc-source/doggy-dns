#![allow(clippy::disallowed_methods)]

//! Allocation counts on the Nacos resolve path.
//!
//! Timings on a shared runner are easy to wave away; an allocation count is not.
//! This wraps the system allocator and measures one `lookup` call, which is the
//! unit of work the hot-path refactor owns. The budgets were measured with a zero
//! budget on this file's first run, not guessed. The measurement runs through
//! `NacosAuthority::into_authority()`, which is what the handler actually calls:
//! it materializes the authoritative answer into `AuthorityResponse`'s
//! `Arc<[Record]>`, so the hit budget includes that one copy, and each hop also
//! pays its own boxed `AuthorityHandler::lookup` future (the miss path's only
//! extra cost). The `Vec<Record>` and the per-record answer `Name` are the sites
//! a regression would grow; the count is the contract, not a sum of its parts.
//!
//! Both measurements live in one test on purpose: libtest runs tests in a file
//! concurrently, and a second thread allocating inside the measured window would
//! make the count meaningless.

use dashmap::DashMap;
use doggy_dns_nacos::authority::{CatalogAnswer, NacosAuthority, ServiceCatalog};
use doggy_dns_nacos::watcher::CachedInstance;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use std::alloc::{GlobalAlloc, Layout, System};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: this forwards every request to `System` unchanged and only counts the
// allocations it passes through. `dealloc` deliberately does not count, so the
// figure is "allocations requested", which is what the budgets describe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct ArcSliceCatalog(DashMap<String, Arc<[CachedInstance]>>);

impl ServiceCatalog for ArcSliceCatalog {
    async fn instances(&self, service: &str) -> CatalogAnswer {
        match self.0.get(service) {
            Some(entry) => CatalogAnswer::Instances(Arc::clone(entry.value())),
            None => CatalogAnswer::Unknown,
        }
    }
}

type MapCatalog = ArcSliceCatalog;

fn authority() -> NacosAuthority<MapCatalog> {
    let cache = Arc::new(ArcSliceCatalog(DashMap::new()));
    cache.0.insert(
        "user-service".to_string(),
        Arc::from(vec![CachedInstance {
            ip: IpAddr::from([10, 0, 1, 5]),
            weight: 1000,
            weighted: false,
        }]),
    );
    NacosAuthority::new(
        cache,
        vec![LowerName::from(
            Name::from_str("nacos.local.").expect("zone name"),
        )],
        6,
    )
}

/// Count allocations made by one `AuthorityHandler::lookup` call — the adapter
/// the authority chain reaches, including its materialization of the plugin
/// answer into `AuthorityResponse`.
///
/// The runtime is passed in rather than built here: building it allocates, and
/// the counter is reset inside the window, so a runtime built here would report
/// its own allocations as the cost of a lookup.
fn measure_adapter(
    query: &str,
    runtime: &tokio::runtime::Runtime,
    authority: &Arc<dyn AuthorityHandler>,
    rtype: RecordType,
) -> usize {
    let lower = LowerName::from(Name::from_str(query).unwrap());
    ALLOCS.store(0, Ordering::Relaxed);
    let result = runtime.block_on(authority.lookup(
        &lower,
        rtype,
        None,
        LookupOptions::default(),
        DEFAULT_VIEW_ID,
    ));
    let count = ALLOCS.load(Ordering::Relaxed);
    assert!(
        matches!(result, LookupControlFlow::Break(Ok(_))),
        "{query}: expected a Break result inside the zone"
    );
    count
}

#[test]
fn hit_and_miss_paths_allocate_within_budget() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // `user-service` is cached; `unknown-svc` is in the zone but not in the
    // cache, which is the NXDOMAIN path. The adapter is built before the window:
    // the boxed `NacosAuthority` and the apex SOA it carries are one-time costs,
    // not per-query ones.
    let adapter = authority().into_authority(true);
    let adapter_hit = measure_adapter(
        "user-service.nacos.local.",
        &runtime,
        &adapter,
        RecordType::A,
    );
    let adapter_miss = measure_adapter(
        "unknown-svc.nacos.local.",
        &runtime,
        &adapter,
        RecordType::A,
    );

    // Measured: 7 allocations for the adapter's answering path and 2 for its
    // in-zone miss. The budget equals the measurement - no slack - so the next
    // `to_lowercase`, `format!` or extra `Vec` clone on this path fails the suite
    // instead of the next review. The lookup borrows the service name out of the
    // `LowerName` it already holds, so a bare application name — the shape the
    // default `service_pattern` selects — costs no string at all; the composite
    // key this replaced built one per query. The authority's catalog is generic,
    // so reading it costs no boxed future; the answer name is built per record
    // from the `LowerName` the lookup already holds, so a NODATA answer allocates
    // no name at all. The remaining costs are the boxed future the outer
    // `AuthorityHandler::lookup` allocates (one per hop, so the miss pays it too)
    // and, on the hit, the `Arc<[Record]>` materialization of the answer
    // (`AuthorityResponse::Answer` holds an `Arc<[Record]>`, so the split answer
    // is copied once). Changing the seed above means re-measuring; that is
    // deliberate, not routine.
    const ADAPTER_HIT_BUDGET: usize = 7;
    const ADAPTER_MISS_BUDGET: usize = 2;
    assert!(
        adapter_hit <= ADAPTER_HIT_BUDGET,
        "adapter hit path: {adapter_hit} allocations (budget {ADAPTER_HIT_BUDGET}) \
         - record the measured count"
    );
    assert!(
        adapter_miss <= ADAPTER_MISS_BUDGET,
        "adapter miss path: {adapter_miss} allocations (budget {ADAPTER_MISS_BUDGET}) \
         - record the measured count"
    );
}
