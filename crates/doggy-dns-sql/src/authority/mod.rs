//! Plugin-level handler over one or more SQL zones.
//!
//! Every served zone is either a lazy [`LazyZoneHandler`] with its own cache
//! and singleflight group, or a [`SnapshotZoneHandler`] holding the whole zone
//! in memory. This handler only routes a query to the owner of the longest
//! served suffix, refreshes the zones together and fans cache purges out.
//! The backend behind the source is one of SQLite, PostgreSQL or MySQL; nothing
//! here depends on which, beyond the [`SqlBackend`] seam.

mod handler;
mod poll;
mod refresh;
mod retry;
mod route;
mod views;
mod wrapper;

pub(crate) use handler::ZoneHandler;
pub use views::PreparedViews;
pub use wrapper::SqlAuthority;

use crate::backend::{SqlBackend, sql_read_impl};
use crate::lazy::{LazyZoneConfig, LazyZoneHandler};
use crate::snapshot::SnapshotZoneHandler;
use crate::source::{GenericSource, LoadedZone, ZoneSnapshot, is_permanent_zone_error};
use crate::{SourceHealth, ZoneMetadata, ZoneStats};
use doggy_dns_basic::view::ViewPolicy;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use retry::BuildRetries;
use route::{RouteTarget, Routing};
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

/// A metadata read is one zone row plus its cuts, but a refresh round reads
/// every configured zone and a large deployment cannot do that within one
/// lookup's 3 s budget. The bound only stops a stalled read from parking the
/// task; a timeout marks the round failed and retries it.
pub(super) const METADATA_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A whole-zone read — a startup snapshot or a refresh rebuild — gets a far
/// wider budget than a metadata read; the bound only stops a stalled read from
/// parking the task. A timeout leaves the zone unloaded (or on its previous
/// snapshot) and the refresh task retries it.
pub(super) const SNAPSHOT_BUILD_TIMEOUT: Duration = Duration::from_secs(300);

/// The backend-typed handler. The public [`SqlAuthority`] owns one variant of
/// these, picked from the source at build time.
pub(crate) struct Inner<DB: SqlBackend> {
    source: Arc<GenericSource<DB>>,
    /// The served origins and their handlers. Every configured origin is
    /// indexed, including a tombstone (configured with its handler removed) so
    /// its names keep answering SERVFAIL instead of leaking to a later plugin.
    /// Guarded because the database can add zones at runtime.
    routing: RwLock<Routing>,
    // Deleted and signed zones must never fall through to a resolver.
    blocked: RwLock<HashSet<LowerName>>,
    /// The configured `zones` pre-filter: `None` means every database zone.
    /// `Some` names are canonical lowercase FQDNs.
    filter: Option<Vec<String>>,
    /// Whether the served set is known. A filterless plugin that never reached
    /// the database has an unknown set and answers SERVFAIL for every name
    /// rather than silently skipping (which could leak internal names).
    set_known: AtomicBool,
    /// Whether the routing configured set still holds the startup filter as a
    /// provisional set because the database was unreachable. The first
    /// successful enumeration replaces it with the database's actual zones and
    /// warns about filter entries that no row backs.
    provisional: AtomicBool,
    #[cfg(test)]
    lazy_redistributions: AtomicU64,
    /// The plugin-level budgets divided across the zones served lazily at
    /// startup (a zone whose mode could not be read counts as lazy). Snapshot
    /// handlers only read the negative-TTL/ANY fields from it; a lazy zone
    /// installed later re-splits through `reshard_lazy`.
    zone_config: LazyZoneConfig,
    /// The unsplit plugin-level budgets, used to re-split every lazy zone when
    /// the database adds one at runtime.
    base_config: LazyZoneConfig,
    /// Configured origins that startup counted as lazy but left unloaded, so the
    /// initial budget split is diluted over them. The first time one loads, it
    /// leaves this set: a lazy load already resplits, while a snapshot load
    /// must call `reshard_lazy` so the remaining lazy zones take the share back.
    /// Origins the database discovers at runtime were never counted lazy and
    /// stay out of it.
    startup_unloaded: RwLock<HashSet<LowerName>>,
    /// Set when a startup-unloaded origin leaves [`Self::startup_unloaded`]
    /// (pruned or loaded as a snapshot), until a reshard recomputes the lazy
    /// budgets. Keeping it outside the metadata-round result makes the reclaim
    /// survive timeout or commit errors that drop the round.
    reclaim_pending: AtomicBool,
    #[cfg(test)]
    pause_after_prune: AtomicBool,
    #[cfg(test)]
    prune_gate: tokio::sync::Notify,
    /// The process-wide view policy, shared with every lazy handler so a
    /// lookup's view id names the rows its answer merges.
    views: ViewPolicy,
    /// Live availability flag shared with every zone handler. `mark_source_down`
    /// and `mark_source_up` are its only writers; `SqlSnapshot::source_down` is
    /// a point-in-time read of this flag, not a second mutable field.
    source_health: Arc<SourceHealth>,
    /// The mode a served origin answers with while its metadata is not
    /// loaded. Once a zone loads, its own `zones.authoritative` column decides;
    /// this is only the pre-metadata default (`[[plugins]].authoritative`).
    default_authoritative: bool,
    /// Failed refresh rounds (a read that errored or timed out), for `/readyz`
    /// and the `sql.refresh.failures` counter.
    refresh_failures: AtomicU64,
    /// When the change probe last answered; `None` while it never has. Its age
    /// is the poller's liveness signal, independent of writes.
    last_poll: RwLock<Option<Instant>>,
    poll_interval: tokio::sync::watch::Sender<Duration>,
    /// Snapshot builds that failed for one target serial. The next attempt is
    /// delayed, so a zone that cannot build (over its budget, or a busy
    /// connection) does not rebuild every poll and starve the zones after it.
    build_retries: BuildRetries,
    /// Serializes reload view publication against normal metadata rounds, so a
    /// poll cannot apply metadata read under the old catalog while a new-view
    /// preparation or commit is in flight.
    reload_barrier: Arc<tokio::sync::Mutex<()>>,
    /// Bumped every time a metadata round or snapshot install acquires
    /// [`Self::reload_barrier`]. A reload records it under the barrier while
    /// preparing views and re-prepares in commit if it moved meanwhile.
    reload_epoch: AtomicU64,
}

/// One loaded zone's stats plus how long since its metadata was read.
#[derive(Clone, Debug)]
pub struct SqlZoneSnapshot {
    pub origin: LowerName,
    pub stats: ZoneStats,
    pub metadata_age: Duration,
}

/// A plugin's point-in-time view: every loaded zone, the configured count (so a
/// zone that never loaded is visible), the failed-round count and how long ago
/// the change probe last answered.
#[derive(Clone, Debug)]
pub struct SqlSnapshot {
    pub configured: usize,
    pub refresh_failures: u64,
    pub poll_age: Option<Duration>,
    /// Whether the source was down when `snapshot()` captured this view. The live
    /// flag lives on the backend-typed `Inner`; this field is a copy, never
    /// updated in place.
    pub source_down: bool,
    pub zones: Vec<SqlZoneSnapshot>,
}

sql_read_impl!(
    impl<DB> Inner<DB> {
        /// Load every zone the database serves. The database owns the set; an
        /// unreadable database is not fatal — a filter becomes a provisional set
        /// and a filterless plugin leaves the set unknown, so both answer SERVFAIL
        /// until the refresh task reaches the database.
        pub(crate) async fn build(
            source: Arc<GenericSource<DB>>,
            origins: Vec<LowerName>,
            config: LazyZoneConfig,
            views: impl Into<ViewPolicy>,
            source_health: Arc<SourceHealth>,
            default_authoritative: bool,
        ) -> anyhow::Result<Self> {
            // The database owns the zone set; a non-empty `origins` is a pre-filter.
            let filter = (!origins.is_empty()).then(|| {
                origins
                    .iter()
                    .map(|name| name.to_ascii())
                    .collect::<Vec<_>>()
            });

            let (configured, enumerated) = match tokio::time::timeout(
                METADATA_READ_TIMEOUT,
                source.zone_names(),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("initial zone enumeration timed out")))
            {
                Ok(names) => {
                    if let Some(filter) = &filter {
                        for name in filter {
                            if !names.iter().any(|db_name| db_name == name) {
                                warn!(
                                    zone = %name,
                                    "configured zones filter entry is not in the database; ignored"
                                );
                            }
                        }
                    }
                    let filter_set: Option<HashSet<&str>> = filter
                        .as_ref()
                        .map(|names| names.iter().map(String::as_str).collect());
                    let configured = names
                        .into_iter()
                        .filter(|name| {
                            filter_set
                                .as_ref()
                                .is_none_or(|set| set.contains(name.as_str()))
                        })
                        .filter_map(|name| match Name::from_ascii(&name) {
                            Ok(name) => Some(LowerName::from(name)),
                            Err(error) => {
                                warn!(zone = %name, error = %error, "skipping an invalid zone row");
                                None
                            }
                        })
                        .collect::<BTreeSet<_>>();
                    (configured, true)
                }
                // Without a filter there is no provisional set: the authority cannot
                // claim any name safely, so every query answers SERVFAIL until the
                // first successful enumeration. With a filter, those zones are the
                // operator's explicit claim and answer SERVFAIL as before.
                Err(error) => {
                    if filter.is_some() {
                        warn!(error = %error, "database unavailable at startup; serving the configured zones");
                        (origins.iter().cloned().collect::<BTreeSet<_>>(), false)
                    } else {
                        warn!(error = %error, "database unavailable at startup; every name answers SERVFAIL until it returns");
                        (BTreeSet::new(), false)
                    }
                }
            };
            let set_known = enumerated || filter.is_some();
            // Only a filter can supply a provisional set without the database; the
            // first successful enumeration replaces it with the real one.
            let provisional = !enumerated && filter.is_some();

            let mut loaded = Vec::with_capacity(configured.len());
            let mut blocked = HashSet::new();
            let mut unavailable = !enumerated;
            // Startup shares the management runtime with the control plane, so a
            // database that accepts the connection but never answers must not park
            // it: metadata gets its own budget and a whole snapshot the build one.
            let metadata_timeout = METADATA_READ_TIMEOUT;
            for origin in configured.iter().filter(|_| enumerated) {
                match source
                    .load(origin, metadata_timeout, SNAPSHOT_BUILD_TIMEOUT)
                    .await
                {
                    Ok(Some(zone)) => loaded.push((origin.clone(), zone)),
                    // Only a successful enumeration proves the origin once existed.
                    Ok(None) if enumerated => {
                        blocked.insert(origin.clone());
                        warn!(zone = %origin, "zone disappeared during startup");
                    }
                    Ok(None) => {}
                    // A data condition — DNSSEC RRsets, or a value the columns
                    // cannot represent — is a configuration error, not an
                    // availability one: it cannot clear by waiting for the database,
                    // so startup fails instead of leaving the zone unloaded.
                    Err(error) if is_permanent_zone_error(&error) => return Err(error),
                    Err(error) => {
                        warn!(zone = %origin, error = %error, "zone unavailable at startup");
                        unavailable = true;
                        break;
                    }
                }
            }
            // The plugin-level cache budgets belong to the lazy zones. A zone
            // whose mode startup could not read (the database is down) counts as
            // lazy, so the per-zone share stays a true slice of the total. Keep
            // explicit track of those unloaded origins: they are the only ones
            // whose later snapshot install must resplit the lazy shares.
            let unloaded: HashSet<LowerName> = {
                let loaded_origins: HashSet<&LowerName> =
                    loaded.iter().map(|(origin, _)| origin).collect();
                configured
                    .iter()
                    .filter(|origin| {
                        !loaded_origins.contains(*origin) && !blocked.contains(*origin)
                    })
                    .cloned()
                    .collect()
            };
            let lazy_zones = loaded
                .iter()
                .filter(|(_, zone)| matches!(zone, LoadedZone::Lazy(_)))
                .count()
                + unloaded.len();
            let views = views.into();
            let authority = Self {
                source,
                routing: RwLock::new(Routing::new(configured)),
                blocked: RwLock::new(blocked),
                filter,
                set_known: AtomicBool::new(set_known),
                provisional: AtomicBool::new(provisional),
                #[cfg(test)]
                lazy_redistributions: AtomicU64::new(0),
                zone_config: config.split(lazy_zones),
                base_config: config,
                startup_unloaded: RwLock::new(unloaded),
                reclaim_pending: AtomicBool::new(false),
                #[cfg(test)]
                pause_after_prune: AtomicBool::new(false),
                #[cfg(test)]
                prune_gate: tokio::sync::Notify::new(),
                views,
                source_health,
                default_authoritative,
                refresh_failures: AtomicU64::new(0),
                last_poll: RwLock::new(None),
                poll_interval: tokio::sync::watch::channel(Duration::ZERO).0,
                build_retries: BuildRetries::new(),
                reload_barrier: Arc::new(tokio::sync::Mutex::new(())),
                reload_epoch: AtomicU64::new(0),
            };
            for (origin, zone) in loaded {
                match zone {
                    LoadedZone::Lazy(metadata) => {
                        let handler = authority.lazy_handler(
                            &origin,
                            *metadata,
                            authority.zone_config.clone(),
                        );
                        authority
                            .routing
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert_handler(&origin, handler);
                    }
                    LoadedZone::Snapshot(snapshot) => {
                        let (serial, records, bytes) =
                            (snapshot.serial(), snapshot.records(), snapshot.bytes());
                        authority.install_snapshot(&origin, *snapshot);
                        info!(
                            zone = %origin,
                            serial,
                            records,
                            bytes,
                            "snapshot loaded"
                        );
                    }
                }
            }
            info!(
                zones = authority
                    .routing
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .configured
                    .len(),
                filtered = authority.filter.is_some(),
                "SQL zone set loaded"
            );
            if unavailable {
                authority.mark_source_down();
                info!("SQL zones answer SERVFAIL until the database returns");
            }
            Ok(authority)
        }

        fn lazy_handler(
            &self,
            origin: &LowerName,
            metadata: ZoneMetadata,
            config: LazyZoneConfig,
        ) -> Arc<ZoneHandler> {
            let handler = LazyZoneHandler::new(
                origin.clone(),
                self.source.clone(),
                metadata,
                config,
                Arc::clone(&self.source_health),
                self.views.clone(),
            );
            Arc::new(ZoneHandler::Lazy(Arc::new(handler)))
        }

        /// Whether `origin` was counted as a lazy-but-unloaded startup zone and is
        /// now loading for the first time. The entry is consumed either way.
        fn take_startup_unloaded(&self, origin: &LowerName) -> bool {
            let removed = self
                .startup_unloaded
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(origin);
            if removed {
                self.reclaim_pending.store(true, Ordering::Release);
            }
            removed
        }

        fn take_reclaim_pending(&self) -> bool {
            self.reclaim_pending.swap(false, Ordering::AcqRel)
        }

        fn reshard_pending_lazy(&self) {
            if self.take_reclaim_pending() {
                self.reshard_lazy(Vec::new());
            }
        }

        /// Include all additions and flips to lazy before dividing the budgets.
        fn reshard_lazy(&self, extra: Vec<(LowerName, ZoneMetadata)>) {
            self.reclaim_pending.store(false, Ordering::Release);
            #[cfg(test)]
            self.lazy_redistributions.fetch_add(1, Ordering::Relaxed);
            // Prepare replacements off the routing write lock. Drop the old
            // caches after publication so readers never wait for LRU cleanup.
            let mut next = self
                .routing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .zones
                .clone();
            let lazy_count = next.values().filter(|handler| handler.is_lazy()).count();
            let share = self.base_config.split(lazy_count + extra.len());
            for (origin, handler) in &mut next {
                if let Some(lazy) = handler.as_lazy() {
                    *handler = self.lazy_handler(origin, lazy.metadata_clone(), share.clone());
                }
            }
            next.reserve(extra.len());
            let mut added = Vec::with_capacity(extra.len());
            for (origin, metadata) in extra {
                let handler = self.lazy_handler(&origin, metadata, share.clone());
                added.push(origin.clone());
                next.insert(origin, handler);
            }
            let old = self
                .routing
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replace_zones(next);
            drop(old);
            if !added.is_empty() {
                let mut unloaded = self
                    .startup_unloaded
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut blocked = self
                    .blocked
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for origin in added {
                    unloaded.remove(&origin);
                    blocked.remove(&origin);
                }
            }
        }
    }
);

/// The rest needs no read-layer bounds: it installs handlers and snapshots the
/// loaded zone map.
impl<DB: SqlBackend> Inner<DB> {
    fn install_snapshot(&self, origin: &LowerName, snapshot: ZoneSnapshot) {
        let handler = Arc::new(ZoneHandler::Snapshot(Arc::new(SnapshotZoneHandler::new(
            snapshot,
            self.source.source_config(),
        ))));
        self.routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert_handler(origin, handler);
        self.blocked
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(origin);
    }

    /// One point-in-time view for the metrics collector, which stores it for
    /// `/readyz`. Both consumers therefore render the same instant, and the
    /// unauthenticated probe never walks the zone map itself.
    pub fn snapshot(&self) -> SqlSnapshot {
        let (configured, zones) = {
            let routing = self
                .routing
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut zones: Vec<SqlZoneSnapshot> = routing
                .zones
                .iter()
                .map(|(origin, handler)| {
                    let (stats, metadata_age) = handler.stats_with_age();
                    SqlZoneSnapshot {
                        origin: origin.clone(),
                        stats,
                        metadata_age,
                    }
                })
                .collect();
            zones.sort_unstable_by(|left, right| left.origin.cmp(&right.origin));
            (routing.configured.len(), zones)
        };
        SqlSnapshot {
            configured,
            refresh_failures: self.refresh_failures.load(Ordering::Relaxed),
            poll_age: self
                .last_poll
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map(|at| at.elapsed()),
            // Read the live flag once so this snapshot stays internally
            // consistent; the field is not updated in place.
            source_down: self.source_health.is_down(),
            zones,
        }
    }
}

#[async_trait::async_trait]
impl<DB: SqlBackend> AuthorityHandler for Inner<DB> {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        // The zone set itself is unknown (a filterless plugin that never reached
        // the database): neither an answer nor a skip would be truthful, and a
        // skip could leak internal names to a later resolver.
        if !self.set_known.load(Ordering::Relaxed) {
            return enter_chain(
                self.default_authoritative,
                Err(LookupError::ResponseCode(ResponseCode::ServFail)),
            );
        }
        match self.target(name) {
            Some(RouteTarget::Loaded(handler)) => {
                handler
                    .lookup(name, record_type, request_info, options, view)
                    .await
            }
            // Configured but not loaded: the database has not answered yet, so
            // neither an answer nor NXDOMAIN would be truthful. The zone's own
            // mode is not known either, so the plugin-level default classifies
            // the failure.
            Some(RouteTarget::Tombstone(origin)) => enter_chain(
                self.unloaded_authoritative(&origin),
                Err(LookupError::ResponseCode(ResponseCode::ServFail)),
            ),
            None => LookupControlFlow::Skip,
        }
    }

    /// The plugin-level default. It decides the pre-metadata `SERVFAIL` above; a
    /// loaded zone's answers follow its own `zones.authoritative` column, and
    /// [`Self::is_authoritative_for`] reports that column for error outcomes.
    fn is_authoritative(&self) -> bool {
        self.default_authoritative
    }

    /// The AA bit for a *failed* lookup follows the zone that owns the name, not
    /// the plugin default: `Err` carries no response class, and a plugin may
    /// hold an authoritative zone beside an overlay one.
    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        if !self.set_known.load(Ordering::Relaxed) {
            return self.default_authoritative;
        }
        match self.target(name) {
            Some(RouteTarget::Loaded(handler)) => handler.authoritative(),
            Some(RouteTarget::Tombstone(origin)) => self.unloaded_authoritative(&origin),
            None => self.default_authoritative,
        }
    }
}

impl<DB: SqlBackend> CachePurge for Inner<DB> {
    fn clear_all(&self) {
        let routing = self
            .routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for handler in routing.zones.values() {
            CachePurge::clear_all(handler.as_ref());
        }
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        let lower = LowerName::from(name.clone());
        if let Some(handler) = self.owner_handler(&lower) {
            CachePurge::clear_name(handler.as_ref(), name, record_types);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SqlSourceConfig;
    use doggy_dns_basic::AnyPolicy;
    use doggy_dns_basic::view::{ViewCatalog, ViewPolicy};
    use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
    use hickory_proto::rr::{LowerName, Name, RecordType};
    use hickory_server::zone_handler::{LookupError, LookupOptions};
    use sqlx::Sqlite;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(0);

    fn poison<T>(lock: &RwLock<T>) {
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.write().expect("fresh lock");
            panic!("poison the SQL authority lock");
        }));
        assert!(poisoned.is_err());
        assert!(lock.is_poisoned());
    }

    #[tokio::test]
    async fn a_poisoned_authority_lock_is_recovered() {
        let path = std::env::temp_dir().join(format!(
            "doggy-sql-poison-{}-{}.db",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let url = format!("sqlite://{}", path.display());
        let views = Arc::new(ViewCatalog::empty());
        let source = Arc::new(
            GenericSource::<Sqlite>::connect(
                &url,
                1,
                SqlSourceConfig {
                    negative_ttl_cap: None,
                    any: AnyPolicy::Minimal,
                },
                ViewPolicy::new(Arc::clone(&views)),
            )
            .expect("connect unreachable source"),
        );
        let origin = LowerName::from(Name::from_ascii("example.com.").expect("origin"));
        let inner = Inner::<Sqlite>::build(
            source,
            vec![origin.clone()],
            LazyZoneConfig::default(),
            views,
            Arc::new(SourceHealth::default()),
            false,
        )
        .await
        .expect("build with a provisional filter set");
        poison(&inner.routing);
        poison(&inner.blocked);
        poison(&inner.startup_unloaded);
        poison(&inner.last_poll);

        assert_eq!(inner.snapshot().configured, 1);
        let query = LowerName::from(Name::from_ascii("www.example.com.").expect("query"));
        assert!(matches!(
            AuthorityHandler::lookup(
                &inner,
                &query,
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID
            )
            .await,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert!(inner.take_startup_unloaded(&origin));
        assert!(!inner.unloaded_authoritative(&origin));
        assert!(!inner.is_authoritative_for(&query));
        let _ = std::fs::remove_file(&path);
    }
}
