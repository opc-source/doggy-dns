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
mod wrapper;

pub(crate) use handler::ZoneHandler;
pub use wrapper::SqlAuthority;

use crate::backend::SqlBackend;
use crate::lazy::{LazyZoneConfig, LazyZoneHandler};
use crate::snapshot::SnapshotZoneHandler;
use crate::source::{
    GenericSource, LoadedZone, SqlSourceConfig, ZoneSnapshot, is_permanent_zone_error,
};
use crate::{SourceHealth, ZoneMetadata, ZoneStats};
use doggy_dns_basic::view::{ViewCatalog, ViewPolicy};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use retry::BuildRetries;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeSet, HashMap, HashSet};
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
    /// The served origins: the database's `zones` rows, narrowed by the
    /// configured filter. A zone whose row was deleted stays here as a
    /// tombstone (its handler is removed) so its names keep answering SERVFAIL
    /// instead of leaking to a later plugin. Guarded because the database can
    /// add zones at runtime.
    configured: RwLock<BTreeSet<LowerName>>,
    // Deleted and signed zones must never fall through to a resolver.
    blocked: RwLock<HashSet<LowerName>>,
    /// The configured `zones` pre-filter: `None` means every database zone.
    /// `Some` names are canonical lowercase FQDNs.
    filter: Option<Vec<String>>,
    /// Whether the served set is known. A filterless plugin that never reached
    /// the database has an unknown set and answers SERVFAIL for every name
    /// rather than silently skipping (which could leak internal names).
    set_known: AtomicBool,
    /// Whether `configured` still holds the startup filter as a provisional set
    /// because the database was unreachable. The first successful enumeration
    /// replaces it with the database's actual zones and warns about filter
    /// entries that no row backs.
    provisional: AtomicBool,
    zones: RwLock<HashMap<LowerName, Arc<ZoneHandler>>>,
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
    /// Serializes a reload's prepare/commit (holding the catalog swap) against
    /// normal metadata rounds, so a poll cannot apply metadata read under the
    /// old catalog while a new-view preparation is in flight.
    reload_barrier: Arc<tokio::sync::Mutex<()>>,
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

impl<DB> Inner<DB>
where
    DB: SqlBackend,
    for<'q> DB::Arguments<'q>: IntoArguments<'q, DB>,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'a> &'a str: Encode<'a, DB>,
    for<'a> &'a str: ColumnIndex<DB::Row>,
    for<'a> i64: Encode<'a, DB> + Decode<'a, DB>,
    for<'a> String: Decode<'a, DB>,
    for<'a> Vec<u8>: Decode<'a, DB>,
    i64: Type<DB>,
    String: Type<DB>,
    Vec<u8>: Type<DB>,
    str: Type<DB>,
{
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
                .filter(|origin| !loaded_origins.contains(*origin) && !blocked.contains(*origin))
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
            configured: RwLock::new(configured),
            blocked: RwLock::new(blocked),
            filter,
            set_known: AtomicBool::new(set_known),
            provisional: AtomicBool::new(provisional),
            zones: RwLock::new(HashMap::with_capacity(origins.len())),
            #[cfg(test)]
            lazy_redistributions: AtomicU64::new(0),
            zone_config: config.split(lazy_zones),
            base_config: config,
            startup_unloaded: RwLock::new(unloaded),
            views,
            source_health,
            default_authoritative,
            refresh_failures: AtomicU64::new(0),
            last_poll: RwLock::new(None),
            poll_interval: tokio::sync::watch::channel(Duration::ZERO).0,
            build_retries: BuildRetries::new(),
            reload_barrier: Arc::new(tokio::sync::Mutex::new(())),
        };
        for (origin, zone) in loaded {
            match zone {
                LoadedZone::Lazy(metadata) => {
                    let handler =
                        authority.lazy_handler(&origin, *metadata, authority.zone_config.clone());
                    authority
                        .zones
                        .write()
                        .expect("zones lock")
                        .insert(origin, handler);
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
                .configured
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    pub(crate) async fn prepare_views(&self, views: &ViewCatalog) -> anyhow::Result<PreparedViews> {
        let handlers: Vec<(LowerName, Arc<ZoneHandler>)> = self
            .zones
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(origin, handler)| (origin.clone(), Arc::clone(handler)))
            .collect();
        enum PreparedOne {
            Lazy(Arc<LazyZoneHandler>, Option<ZoneMetadata>),
            Snapshot(Arc<SnapshotZoneHandler>, Option<ZoneSnapshot>),
        }
        // Prepare zones concurrently so a view change's wall-clock cost is
        // bounded by one zone's build timeout, not the sum over every zone.
        let prepared = handlers.into_iter().map(|(origin, handler)| async move {
            match handler.as_ref() {
                ZoneHandler::Lazy(handler) => {
                    let metadata = tokio::time::timeout(
                        METADATA_READ_TIMEOUT,
                        self.source.metadata_for_views(&origin, views),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("metadata read for a view change timed out"))??;
                    Ok::<_, anyhow::Error>(PreparedOne::Lazy(Arc::clone(handler), metadata))
                }
                ZoneHandler::Snapshot(handler) => {
                    let snapshot = tokio::time::timeout(
                        SNAPSHOT_BUILD_TIMEOUT,
                        self.source.snapshot_for_views(&origin, views),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("snapshot build for a view change timed out"))??;
                    Ok::<_, anyhow::Error>(PreparedOne::Snapshot(Arc::clone(handler), snapshot))
                }
            }
        });
        let mut lazy = Vec::new();
        let mut lazy_handlers = Vec::new();
        let mut snapshots = Vec::new();
        for result in futures_util::future::join_all(prepared).await {
            match result? {
                PreparedOne::Lazy(handler, metadata) => {
                    lazy_handlers.push(Arc::clone(&handler));
                    if let Some(metadata) = metadata {
                        lazy.push((handler, metadata));
                    }
                }
                PreparedOne::Snapshot(handler, Some(snapshot)) => {
                    snapshots.push((handler, snapshot));
                }
                PreparedOne::Snapshot(_, None) => {}
            }
        }
        let removed_views = self.views.load().removed_view_ids(views);
        Ok(PreparedViews {
            lazy,
            lazy_handlers,
            snapshots,
            removed_views,
        })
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
        self.startup_unloaded
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(origin)
    }

    /// Include all additions and flips to lazy before dividing the budgets.
    fn reshard_lazy(&self, extra: Vec<(LowerName, ZoneMetadata)>) {
        #[cfg(test)]
        self.lazy_redistributions.fetch_add(1, Ordering::Relaxed);
        // Prepare replacements off the routing write lock. Drop the old
        // caches after publication so readers never wait for LRU cleanup.
        let mut next = self.zones.read().expect("zones lock").clone();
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
        std::mem::swap(&mut *self.zones.write().expect("zones lock"), &mut next);
        if !added.is_empty() {
            let mut unloaded = self.startup_unloaded.write().expect("unloaded zones lock");
            let mut blocked = self.blocked.write().expect("blocked zones lock");
            for origin in added {
                unloaded.remove(&origin);
                blocked.remove(&origin);
            }
        }
    }
}

/// Database data read against a candidate view catalog. Building it performs
/// the affected SQL reads without changing the live handlers; `commit` publishes
/// the data beside the new policy.
pub struct PreparedViews {
    lazy: Vec<(Arc<LazyZoneHandler>, ZoneMetadata)>,
    lazy_handlers: Vec<Arc<LazyZoneHandler>>,
    snapshots: Vec<(Arc<SnapshotZoneHandler>, ZoneSnapshot)>,
    removed_views: Vec<u32>,
}

impl PreparedViews {
    pub fn commit(self) {
        for handler in &self.lazy_handlers {
            handler.purge_views(&self.removed_views);
        }
        for (handler, metadata) in self.lazy {
            handler.apply_view_metadata(metadata);
        }
        for (handler, snapshot) in self.snapshots {
            handler.replace(snapshot);
        }
    }
}

/// The rest needs no read-layer bounds: it routes on config and the handlers
/// already installed.
impl<DB: SqlBackend> Inner<DB> {
    fn unloaded_authoritative(&self, origin: &LowerName) -> bool {
        self.default_authoritative
            || self
                .blocked
                .read()
                .expect("blocked zones lock")
                .contains(origin)
    }

    async fn explain_route(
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
        let origin = self.owner(name)?;
        let Some(handler) = self.handler(&origin) else {
            let tombstoned = self
                .blocked
                .read()
                .expect("blocked zones lock")
                .contains(&origin);
            return Some(AuthorityExplain {
                matched_zone: Some(origin.clone()),
                authoritative: Some(self.unloaded_authoritative(&origin)),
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

    fn install_snapshot(&self, origin: &LowerName, snapshot: ZoneSnapshot) {
        let handler = SnapshotZoneHandler::new(
            snapshot,
            SqlSourceConfig {
                negative_ttl_cap: self.zone_config.negative_ttl_cap,
                any: self.zone_config.any,
            },
        );
        self.zones
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                origin.clone(),
                Arc::new(ZoneHandler::Snapshot(Arc::new(handler))),
            );
        self.blocked
            .write()
            .expect("blocked zones lock")
            .remove(origin);
    }

    /// The served zone that owns `name`: the longest served suffix.
    fn owner(&self, name: &LowerName) -> Option<LowerName> {
        let configured = self
            .configured
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut probe = name.clone();
        loop {
            if configured.contains(&probe) {
                return Some(probe);
            }
            if probe.num_labels() == 0 {
                return None;
            }
            probe = probe.base_name();
        }
    }

    fn handler(&self, origin: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.zones
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(origin)
            .cloned()
    }

    /// The loaded handler for the longest served suffix of `name`. A tombstone
    /// (configured but unloaded) has no handler and therefore no answer.
    fn owner_handler(&self, name: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.owner(name).and_then(|origin| self.handler(&origin))
    }

    /// One point-in-time view for the metrics collector, which stores it for
    /// `/readyz`. Both consumers therefore render the same instant, and the
    /// unauthenticated probe never walks the zone map itself.
    pub fn snapshot(&self) -> SqlSnapshot {
        let zones = {
            let zones = self
                .zones
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut zones: Vec<SqlZoneSnapshot> = zones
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
            zones
        };
        SqlSnapshot {
            configured: self
                .configured
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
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
        let Some(origin) = self.owner(name) else {
            return LookupControlFlow::Skip;
        };
        match self.handler(&origin) {
            Some(handler) => {
                handler
                    .lookup(name, record_type, request_info, options, view)
                    .await
            }
            // Configured but not loaded: the database has not answered yet, so
            // neither an answer nor NXDOMAIN would be truthful. The zone's own
            // mode is not known either, so the plugin-level default classifies
            // the failure.
            None => enter_chain(
                self.unloaded_authoritative(&origin),
                Err(LookupError::ResponseCode(ResponseCode::ServFail)),
            ),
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
        let Some(origin) = self.owner(name) else {
            return self.default_authoritative;
        };
        self.handler(&origin)
            .map(|handler| handler.authoritative())
            .unwrap_or_else(|| self.unloaded_authoritative(&origin))
    }
}

impl<DB: SqlBackend> CachePurge for Inner<DB> {
    fn clear_all(&self) {
        let zones = self
            .zones
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for handler in zones.values() {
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
