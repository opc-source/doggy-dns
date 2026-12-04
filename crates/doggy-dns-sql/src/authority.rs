//! Plugin-level handler over one or more lazy SQLite zones.
//!
//! Every configured zone is its own [`LazyZoneHandler`] with its own cache and
//! singleflight group; this handler only routes a query to the owner of the
//! longest configured suffix, refreshes the zones' metadata together and fans
//! cache purges out to them.

use crate::lazy::{
    LazyZoneConfig, LazyZoneHandler, LazyZoneStats, SourceHealth, ZoneMetadata, ZoneSource,
};
use crate::source::{SqlZoneSource, is_invalid_zone, is_permanent_zone_error, is_signed_zone};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

pub struct SqlAuthority {
    source: Arc<SqlZoneSource>,
    /// Every configured origin, whether or not its handler is loaded yet: the
    /// suffix walk routes on config, not on the handlers that happen to exist.
    /// Ordered so a refresh round visits the zones in a stable order.
    configured: BTreeSet<LowerName>,
    zones: RwLock<HashMap<LowerName, Arc<LazyZoneHandler>>>,
    /// The plugin-level budgets already divided across the zones.
    zone_config: LazyZoneConfig,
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
    /// When the `PRAGMA data_version` poll last answered; `None` while it never
    /// has. Its age is the poller's liveness signal, independent of writes.
    last_poll: RwLock<Option<Instant>>,
}

/// One loaded zone's stats plus how long since its metadata was read.
#[derive(Clone, Debug)]
pub struct SqlZoneSnapshot {
    pub origin: LowerName,
    pub stats: LazyZoneStats,
    pub metadata_age: Duration,
}

/// A plugin's point-in-time view: every loaded zone, the configured count (so a
/// zone that never loaded is visible), the failed-round count and how long ago
/// the `data_version` poll last answered.
#[derive(Clone, Debug)]
pub struct SqlSnapshot {
    pub configured: usize,
    pub refresh_failures: u64,
    pub poll_age: Option<Duration>,
    /// Whether the source was down when `snapshot()` captured this view. The live
    /// flag lives in `SqlAuthority::source_health`; this field is never updated
    /// in place.
    pub source_down: bool,
    pub zones: Vec<SqlZoneSnapshot>,
}

impl SqlAuthority {
    /// Load every configured zone's metadata. A zone row that is missing is a
    /// configuration error; an unreadable database is not — the zones load
    /// empty and answer SERVFAIL until the refresh task reaches them.
    pub async fn build(
        source: Arc<SqlZoneSource>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
        source_health: Arc<SourceHealth>,
        default_authoritative: bool,
    ) -> anyhow::Result<Self> {
        let configured: BTreeSet<LowerName> = origins.iter().cloned().collect();
        let authority = Self {
            source,
            configured,
            zones: RwLock::new(HashMap::with_capacity(origins.len())),
            zone_config: config.split(origins.len()),
            source_health,
            default_authoritative,
            refresh_failures: AtomicU64::new(0),
            last_poll: RwLock::new(None),
        };
        let mut unavailable = false;
        // Startup shares the management runtime with the control plane, so a
        // database that accepts the connection but never answers must not park
        // it: each zone's metadata read is bounded like a lookup.
        let metadata_timeout = config.query_timeout;
        for origin in &origins {
            let metadata =
                match tokio::time::timeout(metadata_timeout, authority.source.metadata(origin))
                    .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        warn!(zone = %origin, "zone metadata timed out at startup");
                        unavailable = true;
                        break;
                    }
                };
            match metadata {
                Ok(Some(metadata)) => {
                    authority.install(origin, metadata);
                }
                Ok(None) => {
                    anyhow::bail!("configured zone {origin} is missing from the database")
                }
                // A data condition — DNSSEC RRsets, or a value the columns
                // cannot represent — is a configuration error, not an
                // availability one: it cannot clear by waiting for the database,
                // so startup fails instead of leaving the zone unloaded.
                Err(error) if is_permanent_zone_error(&error) => return Err(error),
                Err(error) => {
                    warn!(zone = %origin, error = %error, "zone metadata unavailable at startup");
                    unavailable = true;
                    break;
                }
            }
        }
        if unavailable {
            authority.mark_source_down();
            info!("configured SQL zones answer SERVFAIL until the database returns");
        }
        Ok(authority)
    }

    /// Build the handler for `origin` under the plugin-level budgets and install
    /// it, replacing whatever handler was there. The one construction site, so
    /// startup and the refresh round cannot drift apart.
    fn install(&self, origin: &LowerName, metadata: ZoneMetadata) {
        let handler = LazyZoneHandler::new(
            origin.clone(),
            self.source.clone(),
            metadata,
            self.zone_config.clone(),
            Arc::clone(&self.source_health),
        );
        self.zones
            .write()
            .expect("zones lock poisoned")
            .insert(origin.clone(), Arc::new(handler));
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

    fn handler(&self, origin: &LowerName) -> Option<Arc<LazyZoneHandler>> {
        self.zones
            .read()
            .expect("zones lock poisoned")
            .get(origin)
            .cloned()
    }

    /// Re-read every configured zone's metadata on `conn`. One read transaction
    /// spans every zone, so one round of refresh sees a single database
    /// snapshot: a writer committing between two zones cannot leave half the
    /// zones on the old serial.
    ///
    /// A round that failed for any zone returns `Err`, even though the other
    /// zones were applied and the transaction committed: the caller keeps its
    /// `data_version` baseline and retries the round, and a zone that has not
    /// been refreshed yet must not look like it has. A configured zone whose row
    /// is gone (`Ok(None)`) is a configuration problem, not a read failure, so it
    /// stays a warning.
    pub async fn refresh_metadata(&self, conn: &mut SqliteConnection) -> anyhow::Result<()> {
        let mut tx = match conn.begin().await {
            Ok(tx) => tx,
            Err(error) => {
                // A transaction cannot start: the source itself is unavailable,
                // not one zone's metadata.
                self.mark_source_down();
                return Err(error.into());
            }
        };
        let mut failure: Option<anyhow::Error> = None;
        for origin in self.configured.iter() {
            match self.source.metadata_on(&mut tx, origin).await {
                Ok(Some(metadata)) => match self.handler(origin) {
                    Some(handler) => {
                        if let Some((old, new)) = handler.apply_metadata(metadata) {
                            info!(zone = %origin, old, new, "zone epoch advanced");
                        }
                    }
                    None => {
                        self.install(origin, metadata);
                        info!(zone = %origin, "zone metadata loaded");
                    }
                },
                Ok(None) => {
                    // A decommissioned zone must stop answering: drop the
                    // handler so every query inside it answers SERVFAIL until
                    // the row returns.
                    warn!(zone = %origin, "configured zone disappeared from the database");
                    self.zones
                        .write()
                        .expect("zones lock poisoned")
                        .remove(origin);
                }
                // A signed zone is refused, not retried: the condition is in the
                // data, so the round would fail on every poll. The zone is
                // skipped — a handler loaded before the signatures appeared is
                // dropped, so the refusal is effective — and the other zones
                // still refresh.
                Err(error) if is_signed_zone(&error) => {
                    warn!(zone = %origin, error = %error, "skipping a signed zone");
                    self.zones
                        .write()
                        .expect("zones lock poisoned")
                        .remove(origin);
                }
                // Other unrepresentable data keeps the metadata that was loaded
                // last: a rollback or a typo is the writer's to fix, and the
                // previous answer is still the best one this process has.
                Err(error) if is_invalid_zone(&error) => {
                    warn!(zone = %origin, error = %error, "invalid zone data; keeping the previous metadata");
                }
                Err(error) => {
                    warn!(zone = %origin, error = %error, "metadata refresh failed");
                    let error = error.context(format!("refreshing zone {origin}"));
                    failure.get_or_insert(error);
                }
            }
        }
        // A failed commit is a failed round too: the caller must not consume the
        // polled version, so the state it read is retried on the next poll.
        if let Err(error) = tx.commit().await {
            self.mark_source_down();
            return Err(error.into());
        }
        match failure {
            Some(error) => Err(error),
            None => {
                // A successful metadata read is direct evidence that the
                // source is reachable, including when a caller drives this
                // method without going through `refresh_round`.
                self.mark_source_up();
                Ok(())
            }
        }
    }

    pub fn stats(&self) -> Vec<(LowerName, LazyZoneStats)> {
        // Read-only and reachable from the unauthenticated readiness probe: a
        // poisoned lock must yield a snapshot, not a panic.
        self.zones
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(origin, handler)| (origin.clone(), handler.stats()))
            .collect()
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

    /// Poll `PRAGMA data_version` on one dedicated connection and refresh every
    /// configured zone when it moves. The task holds only a `Weak`, so dropping
    /// the authority ends it.
    ///
    /// `data_version` is a per-connection counter: it is only meaningful against
    /// the connection it was read on, so a new connection drops the baseline and
    /// its first round refreshes unconditionally. The baseline advances only
    /// after a round *succeeded*; a failed or timed-out round leaves it behind,
    /// so the next poll sees the unconsumed version and retries the same state
    /// instead of waiting for an unrelated write.
    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(options) = weak
                .upgrade()
                .map(|authority| authority.source.options().clone())
            else {
                return;
            };
            loop {
                let mut data_version: Option<i64> = None;
                match SqliteConnection::connect_with(&options).await {
                    Ok(mut conn) => loop {
                        let version = tokio::time::timeout(
                            Duration::from_secs(30),
                            sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                                .fetch_one(&mut conn),
                        )
                        .await;
                        let mut redial = false;
                        match version {
                            Err(_) => {
                                // A stalled read would otherwise park the
                                // management runtime the control plane shares.
                                if let Some(authority) = weak.upgrade() {
                                    authority.mark_source_down();
                                }
                                warn!("data_version poll timed out");
                                redial = true;
                            }
                            Ok(Ok(version)) => {
                                let Some(authority) = weak.upgrade() else {
                                    return;
                                };
                                // Stamp before the round: the poll answered, so
                                // the poller is alive even if the round fails.
                                *authority
                                    .last_poll
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(Instant::now());
                                if Some(version) != data_version {
                                    if authority.refresh_round(&mut conn).await {
                                        data_version = Some(version);
                                    } else {
                                        // A failed round can leave its read
                                        // transaction open, so the retry starts
                                        // on a fresh connection.
                                        redial = true;
                                    }
                                } else {
                                    // The poll answered and no round is due: the
                                    // source is reachable. Marking up before a
                                    // round would flap the health flag whenever
                                    // that round keeps failing.
                                    authority.mark_source_up();
                                }
                            }
                            Ok(Err(error)) => {
                                if let Some(authority) = weak.upgrade() {
                                    authority.mark_source_down();
                                }
                                warn!(error = %error, "data_version poll failed");
                                redial = true;
                            }
                        }
                        if redial {
                            break;
                        }
                        tokio::time::sleep(interval).await;
                        if weak.upgrade().is_none() {
                            return;
                        }
                    },
                    Err(error) => {
                        if let Some(authority) = weak.upgrade() {
                            authority.mark_source_down();
                        }
                        warn!(error = %error, "metadata connection failed");
                    }
                }
                // One pause per redial, so a persistent failure cannot spin the
                // loop as fast as it can open connections.
                tokio::time::sleep(interval).await;
                if weak.upgrade().is_none() {
                    return;
                }
            }
        })
    }

    /// Move the live flag shared with the zone handlers. The snapshot field is
    /// derived from it on the next `snapshot()` call.
    fn mark_source_down(&self) {
        if self.source_health.mark_down() {
            warn!("sql source unavailable; serving cached data");
        }
    }

    fn mark_source_up(&self) {
        if self.source_health.mark_up() {
            info!("sql source available");
        }
    }

    /// One refresh round bounded by the zone budgets, so a read that stalls
    /// cannot park the only refresh loop. Returns whether the round completed;
    /// a timeout is a failed round like any other and is not consumed.
    async fn refresh_round(&self, conn: &mut SqliteConnection) -> bool {
        let timeout = self.zone_config.query_timeout;
        match tokio::time::timeout(timeout, self.refresh_metadata(conn)).await {
            Ok(Ok(())) => {
                self.mark_source_up();
                true
            }
            Ok(Err(error)) => {
                // The round failed for at least one zone, but a zone-local
                // metadata/schema error must not stop every other zone from
                // reading the source. Only a broken connection/commit marks the
                // whole source down.
                self.refresh_failures.fetch_add(1, Ordering::Relaxed);
                warn!(error = %error, "metadata refresh failed; retrying on the next poll");
                false
            }
            Err(_) => {
                self.mark_source_down();
                self.refresh_failures.fetch_add(1, Ordering::Relaxed);
                warn!(
                    timeout = ?timeout,
                    "metadata refresh timed out; retrying on the next poll"
                );
                false
            }
        }
    }
}

#[async_trait::async_trait]
impl AuthorityHandler for SqlAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        let Some(origin) = self.owner(name) else {
            return LookupControlFlow::Skip;
        };
        match self.handler(&origin) {
            Some(handler) => {
                handler
                    .lookup(name, record_type, request_info, options)
                    .await
            }
            // Configured but not loaded: the database has not answered yet, so
            // neither an answer nor NXDOMAIN would be truthful. The zone's own
            // mode is not known either, so the plugin-level default decides:
            // an overlay keeps the failure provisional, so a later resolver
            // can answer.
            None => {
                let error = LookupError::ResponseCode(ResponseCode::ServFail);
                if self.default_authoritative {
                    LookupControlFlow::Break(Err(error))
                } else {
                    LookupControlFlow::Continue(Err(error))
                }
            }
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

impl CachePurge for SqlAuthority {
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
