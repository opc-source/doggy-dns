//! Zone routing over the configured set and installed handlers.

use super::{Inner, ZoneHandler};
use crate::backend::SqlBackend;
use doggy_dns_plugin::zone_scope::ZoneIndex;
use hickory_proto::rr::{LowerName, RecordType};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// What a query name routes to without cloning its origin on the loaded path.
pub(super) enum RouteTarget {
    Loaded(Arc<ZoneHandler>),
    /// Configured but without a handler; carries the origin for diagnostics
    /// and the tombstone's authoritative class.
    Tombstone(LowerName),
}

/// The configured origins and their installed handlers, indexed for
/// longest-suffix lookup.
///
/// The index covers configured origins only, and handlers are resolved from
/// `zones`, so a tombstone (configured without a handler) still answers
/// `SERVFAIL` instead of falling through to a later plugin and installing or
/// replacing handlers needs no index rebuild.
pub(super) struct Routing {
    pub(super) configured: BTreeSet<LowerName>,
    pub(super) zones: HashMap<LowerName, Arc<ZoneHandler>>,
    index: ZoneIndex<()>,
}

impl Routing {
    pub(super) fn new(configured: BTreeSet<LowerName>) -> Self {
        let mut index = ZoneIndex::new();
        for origin in &configured {
            index.insert(origin, ());
        }
        Self {
            configured,
            zones: HashMap::new(),
            index,
        }
    }

    /// Add a configured origin without a handler; returns whether it was new.
    pub(super) fn insert_configured(&mut self, origin: LowerName) -> bool {
        if self.configured.insert(origin.clone()) {
            self.index.insert(&origin, ());
            true
        } else {
            false
        }
    }

    /// Remove a configured origin and its handler, if any.
    pub(super) fn remove_configured(&mut self, origin: &LowerName) -> bool {
        if !self.configured.remove(origin) {
            return false;
        }
        self.zones.remove(origin);
        self.index.remove(origin);
        true
    }

    pub(super) fn insert_handler(&mut self, origin: &LowerName, handler: Arc<ZoneHandler>) {
        debug_assert!(
            self.configured.contains(origin),
            "installed handler for an unconfigured origin cannot be routed"
        );
        self.zones.insert(origin.clone(), Arc::clone(&handler));
    }

    /// Drop a handler while keeping its configured origin as a tombstone.
    pub(super) fn remove_handler(&mut self, origin: &LowerName) {
        self.zones.remove(origin);
    }

    /// Replace every handler, returning the old map so its caches drop outside
    /// the routing lock. The configured-origin index is unchanged, so this is
    /// a constant-time swap.
    pub(super) fn replace_zones(
        &mut self,
        zones: HashMap<LowerName, Arc<ZoneHandler>>,
    ) -> HashMap<LowerName, Arc<ZoneHandler>> {
        std::mem::replace(&mut self.zones, zones)
    }

    fn route(&self, name: &LowerName) -> Option<(LowerName, Option<Arc<ZoneHandler>>)> {
        let origin = self.index.longest_match(name)?.0;
        Some((origin.clone(), self.zones.get(origin).cloned()))
    }

    fn target(&self, name: &LowerName) -> Option<RouteTarget> {
        let origin = self.index.longest_match(name)?.0;
        Some(match self.zones.get(origin) {
            Some(handler) => RouteTarget::Loaded(Arc::clone(handler)),
            None => RouteTarget::Tombstone(origin.clone()),
        })
    }

    fn handler(&self, origin: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.zones.get(origin).cloned()
    }
}

/// The rest needs no read-layer bounds: it routes on config and the handlers
/// already installed.
impl<DB: SqlBackend> Inner<DB> {
    pub(super) fn unloaded_authoritative(&self, origin: &LowerName) -> bool {
        self.default_authoritative
            || self
                .blocked
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(origin)
    }

    pub(super) async fn explain_route(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<doggy_dns_plugin::explain::AuthorityExplain> {
        use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
        if !self.set_known.load(Ordering::Relaxed) {
            return Some(AuthorityExplain {
                matched_zone: None,
                authoritative: Some(self.default_authoritative),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some("zone_set_unknown"),
            });
        }
        let (origin, handler) = self.route(name)?;
        let Some(handler) = handler else {
            let tombstoned = self
                .blocked
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&origin);
            return Some(AuthorityExplain {
                matched_zone: Some(origin.clone()),
                authoritative: Some(self.default_authoritative || tombstoned),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some(if tombstoned {
                    "zone_tombstoned"
                } else {
                    "zone_not_loaded"
                }),
            });
        };
        match handler.as_ref() {
            ZoneHandler::Lazy(lazy) => lazy.explain_read_only(name, record_type, view),
            ZoneHandler::Snapshot(snapshot) => snapshot.explain(name, record_type, view).await,
        }
    }

    /// The served origin owning `name` and its handler, if loaded.
    pub(super) fn route(&self, name: &LowerName) -> Option<(LowerName, Option<Arc<ZoneHandler>>)> {
        self.routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .route(name)
    }

    /// The query-path target for `name`; the loaded path clones only its
    /// handler handle, never the origin name.
    pub(super) fn target(&self, name: &LowerName) -> Option<RouteTarget> {
        self.routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .target(name)
    }

    /// The loaded handler for the longest served suffix of `name`. A tombstone
    /// (configured but unloaded) has no handler and therefore no answer.
    pub(super) fn owner_handler(&self, name: &LowerName) -> Option<Arc<ZoneHandler>> {
        match self.target(name)? {
            RouteTarget::Loaded(handler) => Some(handler),
            RouteTarget::Tombstone(_) => None,
        }
    }

    /// The installed handler for exactly `origin`, without suffix matching.
    pub(super) fn handler(&self, origin: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handler(origin)
    }
}
