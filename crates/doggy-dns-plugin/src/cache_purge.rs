//! Response-cache purge contract over the forward/native resolver caches.

use hickory_proto::rr::{Name, RecordType};
use hickory_resolver::Resolver;
use hickory_resolver::net::runtime::TokioRuntimeProvider;

/// Purges entries from one authority's hickory resolver cache.
///
/// `name` must be fully qualified: `clear_lookup_cache` builds its key through
/// `build_names`, whose search-list path produces non-FQDN keys that the cache
/// (written from wire queries) never holds.
pub trait CachePurge: Send + Sync {
    /// Drop every cached entry.
    fn clear_all(&self);
    /// Drop the `(name, type)` lookups for each requested type.
    fn clear_name(&self, name: &Name, record_types: &[RecordType]);
    /// Layers with atomic refresh replace their entries during resolution.
    fn clear_before_refresh(&self) -> bool {
        true
    }
    /// Whether a name-scoped clear reaches this layer. A recursion cache is
    /// dropped whole; a targeted flush would cold-start it.
    fn flushes_by_name(&self) -> bool {
        true
    }
}

/// The `clear_name` body of the forward/native authorities, which hold the
/// same resolver type.
pub(crate) fn clear_resolver_name(
    resolver: &Resolver<TokioRuntimeProvider>,
    name: &Name,
    record_types: &[RecordType],
) {
    for &rtype in record_types {
        resolver.clear_lookup_cache(name.clone(), rtype);
    }
}
