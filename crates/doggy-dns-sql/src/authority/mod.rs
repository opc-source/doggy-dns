//! Plugin-level handler over one or more SQL zones.
//!
//! Every configured zone is either a lazy [`LazyZoneHandler`] with its own cache
//! and singleflight group, or a [`SnapshotZoneHandler`] holding the whole zone
//! in memory. This handler only routes a query to the owner of the longest
//! configured suffix, refreshes the zones together and fans cache purges out.
//! The backend behind the source is one of SQLite, PostgreSQL or MySQL; nothing
//! here depends on which, beyond the [`SqlBackend`] seam.

mod handler;
mod poll;
mod refresh;
mod retry;
mod wrapper;

pub(crate) use handler::{ZoneHandler, classify};
pub use wrapper::SqlAuthority;

use crate::backend::SqlBackend;
use crate::lazy::{LazyZoneConfig, LazyZoneHandler};
use crate::snapshot::SnapshotZoneHandler;
use crate::source::{
    GenericSource, LoadedZone, SqlSourceConfig, ZoneSnapshot, is_permanent_zone_error,
};
use crate::{SourceHealth, ZoneMetadata, ZoneStats};
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use retry::BuildRetries;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Every configured origin, whether or not its handler is loaded yet: the
    /// suffix walk routes on config, not on the handlers that happen to exist.
    /// Ordered so a refresh round visits the zones in a stable order.
    configured: BTreeSet<LowerName>,
    /// `configured` as the names a backend's change probe asks for: PostgreSQL
    /// reads these `zones` rows and compares them, a SQLite poll ignores them.
    configured_names: Vec<String>,
    zones: RwLock<HashMap<LowerName, Arc<ZoneHandler>>>,
    /// The plugin-level budgets already divided across the zones served
    /// lazily at startup; a zone whose mode startup could not read counts as
    /// lazy, and a later flip to lazy reuses this per-zone share.
    zone_config: LazyZoneConfig,
    /// The process-wide view policy, shared with every lazy handler so a
    /// lookup's view id names the rows its answer merges.
    views: Arc<ViewCatalog>,
    /// Live availability flag shared with every zone handler. `mark_source_down`
    /// and `mark_source_up` are its only writers; `SqlSnapshot::source_down` is
    /// a point-in-time read of this flag, not a second mutable field.
    source_health: Arc<SourceHealth>,
    /// The mode a configured origin answers with while its metadata is not
    /// loaded. Once a zone loads, its own `zones.authoritative` column decides;
    /// this is only the pre-metadata default (`[[plugins]].authoritative`).
    default_authoritative: bool,
    /// Failed refresh rounds (a read that errored or timed out), for `/readyz`
    /// and the `sql.refresh.failures` counter.
    refresh_failures: AtomicU64,
    /// When the change probe last answered; `None` while it never has. Its age
    /// is the poller's liveness signal, independent of writes.
    last_poll: RwLock<Option<Instant>>,
    /// Snapshot builds that failed for one target serial. The next attempt is
    /// delayed, so a zone that cannot build (over its budget, or a busy
    /// connection) does not rebuild every poll and starve the zones after it.
    build_retries: BuildRetries,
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
    /// Load every configured zone's metadata. A zone row that is missing is a
    /// configuration error; an unreadable database is not — the zones load
    /// empty and answer SERVFAIL until the refresh task reaches them.
    pub(crate) async fn build(
        source: Arc<GenericSource<DB>>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
        views: Arc<ViewCatalog>,
        source_health: Arc<SourceHealth>,
        default_authoritative: bool,
    ) -> anyhow::Result<Self> {
        let configured: BTreeSet<LowerName> = origins.iter().cloned().collect();
        let configured_names: Vec<String> = origins.iter().map(ToString::to_string).collect();
        let mut loaded = Vec::with_capacity(origins.len());
        let mut unavailable = false;
        // Startup shares the management runtime with the control plane, so a
        // database that accepts the connection but never answers must not park
        // it: metadata gets its own budget and a whole snapshot the build one.
        let metadata_timeout = METADATA_READ_TIMEOUT;
        for origin in &origins {
            match source
                .load(origin, metadata_timeout, SNAPSHOT_BUILD_TIMEOUT)
                .await
            {
                Ok(Some(zone)) => loaded.push((origin.clone(), zone)),
                Ok(None) => {
                    anyhow::bail!("configured zone {origin} is missing from the database")
                }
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
        // lazy, so the per-zone share stays a true slice of the total.
        let lazy_zones = loaded
            .iter()
            .filter(|(_, zone)| matches!(zone, LoadedZone::Lazy(_)))
            .count()
            + (origins.len() - loaded.len());
        let authority = Self {
            source,
            configured,
            configured_names,
            zones: RwLock::new(HashMap::with_capacity(origins.len())),
            zone_config: config.split(lazy_zones),
            views,
            source_health,
            default_authoritative,
            refresh_failures: AtomicU64::new(0),
            last_poll: RwLock::new(None),
            build_retries: BuildRetries::new(),
        };
        for (origin, zone) in loaded {
            match zone {
                LoadedZone::Lazy(metadata) => authority.install_lazy(&origin, *metadata),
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
        if unavailable {
            authority.mark_source_down();
            info!("configured SQL zones answer SERVFAIL until the database returns");
        }
        Ok(authority)
    }

    /// Build a lazy handler under the plugin-level budgets and install it. The one
    /// construction site, so startup and the refresh round cannot drift apart.
    fn install_lazy(&self, origin: &LowerName, metadata: ZoneMetadata) {
        let handler = LazyZoneHandler::new(
            origin.clone(),
            self.source.clone(),
            metadata,
            self.zone_config.clone(),
            Arc::clone(&self.source_health),
            Arc::clone(&self.views),
        );
        self.zones
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                origin.clone(),
                Arc::new(ZoneHandler::Lazy(Arc::new(handler))),
            );
    }
}

/// The rest needs no read-layer bounds: it routes on config and the handlers
/// already installed.
impl<DB: SqlBackend> Inner<DB> {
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
    }

    /// The configured zone that owns `name`: the longest configured suffix.
    fn owner(&self, name: &LowerName) -> Option<LowerName> {
        let mut probe = name.clone();
        loop {
            if self.configured.contains(&probe) {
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
            configured: self.configured.len(),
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
            None => classify(
                self.default_authoritative,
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
        self.owner(name)
            .and_then(|origin| self.handler(&origin))
            .map(|handler| handler.authoritative())
            .unwrap_or(self.default_authoritative)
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
        let Some(origin) = self.owner(&lower) else {
            return;
        };
        if let Some(handler) = self.handler(&origin) {
            CachePurge::clear_name(handler.as_ref(), name, record_types);
        }
    }
}
