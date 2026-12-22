//! One SQL snapshot per interval, shared by `/readyz` and the OTLP recorder.

use doggy_dns_observability::{SqlCounters, SqlGauges, SqlMetrics, SqlZoneMode, SqlZoneSample};
use doggy_dns_sql::{
    LazyZoneStats, SnapshotZoneStats, SqlAuthority, SqlSnapshot, SqlZoneSnapshot, ZoneStats,
};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The last collected snapshots, keyed by the plugin's chain label. `/readyz`
/// reads this instead of walking every zone per probe.
pub(crate) struct SqlSnapshotStore {
    snapshots: RwLock<BTreeMap<String, Arc<SqlSnapshot>>>,
}

impl SqlSnapshotStore {
    pub(crate) fn get(&self, label: &str) -> Option<Arc<SqlSnapshot>> {
        self.snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .cloned()
    }

    pub(crate) fn labels(&self) -> Vec<String> {
        self.snapshots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    fn store(&self, snapshots: BTreeMap<String, Arc<SqlSnapshot>>) {
        *self
            .snapshots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshots;
    }
}

/// Collect once immediately, then every `period` until the stop switch fires.
/// Returns `None` for the task when there is nothing to poll.
pub(crate) async fn start(
    authorities: Vec<(String, Arc<SqlAuthority>)>,
    metrics: Option<Arc<SqlMetrics>>,
    per_zone: bool,
    period: Duration,
) -> (
    Arc<SqlSnapshotStore>,
    Option<(watch::Sender<bool>, JoinHandle<()>)>,
) {
    let store = Arc::new(SqlSnapshotStore {
        snapshots: RwLock::new(BTreeMap::new()),
    });
    let authorities = Arc::new(authorities);
    collect_offloaded(
        Arc::clone(&store),
        Arc::clone(&authorities),
        metrics.clone(),
        per_zone,
    )
    .await;
    if authorities.is_empty() {
        return (store, None);
    }

    let (stop, mut stop_rx) = watch::channel(false);
    let task_store = Arc::clone(&store);
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                _ = tokio::time::sleep(period) => {}
            }
            collect_offloaded(
                Arc::clone(&task_store),
                Arc::clone(&authorities),
                metrics.clone(),
                per_zone,
            )
            .await;
        }
        // One last sample so the tail between the previous tick and shutdown is
        // not lost before the exporter flushes.
        collect_offloaded(task_store, authorities, metrics, per_zone).await;
    });
    (store, Some((stop, handle)))
}

async fn collect_offloaded(
    store: Arc<SqlSnapshotStore>,
    authorities: Arc<Vec<(String, Arc<SqlAuthority>)>>,
    metrics: Option<Arc<SqlMetrics>>,
    per_zone: bool,
) {
    let result = tokio::task::spawn_blocking(move || {
        collect(&store, &authorities, metrics.as_deref(), per_zone);
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(error = %error, "SQL metrics collection task failed");
    }
}

/// Snapshot every plugin, store it, and record metrics. The plugin total is
/// always recorded; per-zone points are added when `per_zone` is set.
fn collect(
    store: &SqlSnapshotStore,
    authorities: &[(String, Arc<SqlAuthority>)],
    metrics: Option<&SqlMetrics>,
    per_zone: bool,
) {
    let mut snapshots = BTreeMap::new();
    for (label, authority) in authorities {
        let snapshot = authority.snapshot();
        if let Some(metrics) = metrics {
            record_plugin(metrics, label, &snapshot, per_zone);
        }
        snapshots.insert(label.clone(), Arc::new(snapshot));
    }
    store.store(snapshots);
}

/// One zone's neutral projection, shared by OTLP metrics and `/readyz`.
pub(crate) struct ProjectedZone {
    pub(crate) origin: String,
    pub(crate) serial: u32,
    pub(crate) authoritative: bool,
    pub(crate) mode: SqlZoneMode,
    pub(crate) epoch: u64,
    pub(crate) metadata_age_secs: u64,
    pub(crate) counters: SqlCounters,
    pub(crate) gauges: SqlGauges,
}

pub(crate) fn project_zones(snapshot: &SqlSnapshot) -> Vec<ProjectedZone> {
    snapshot.zones.iter().map(project_zone).collect()
}

/// Destructures and lists every field of both sides so adding a counter, gauge
/// or SQL stat fails compilation until it is mapped here.
fn project_zone(zone: &SqlZoneSnapshot) -> ProjectedZone {
    let metadata_age_secs = zone.metadata_age.as_secs();
    let metadata_age_secs_f64 = zone.metadata_age.as_secs_f64();
    match &zone.stats {
        ZoneStats::Lazy(stats) => {
            let LazyZoneStats {
                serial,
                authoritative,
                epoch,
                entries,
                bytes,
                retired_entries,
                retired_bytes,
                hits,
                misses,
                stale_hits,
                outage_stale_hits,
                retired_hits,
                refreshes,
                failures,
                rejected_stale,
                rejected_inflight,
                in_flight,
            } = *stats;
            ProjectedZone {
                origin: zone.origin.to_string(),
                serial,
                authoritative,
                mode: SqlZoneMode::Lazy,
                epoch,
                metadata_age_secs,
                counters: SqlCounters {
                    lazy_hits: hits,
                    lazy_misses: misses,
                    lazy_stale_hits: stale_hits,
                    lazy_outage_stale_hits: outage_stale_hits,
                    lazy_retired_hits: retired_hits,
                    lazy_refreshes: refreshes,
                    lazy_failures: failures,
                    lazy_rejected_stale: rejected_stale,
                    lazy_rejected_inflight: rejected_inflight,
                    snapshot_builds: 0,
                    snapshot_build_failures: 0,
                    snapshot_lookups: 0,
                    snapshot_lookup_failures: 0,
                },
                gauges: SqlGauges {
                    metadata_age_secs: Some(metadata_age_secs_f64),
                    lazy_entries: entries as u64,
                    lazy_bytes: bytes as u64,
                    lazy_retired_entries: retired_entries as u64,
                    lazy_retired_bytes: retired_bytes as u64,
                    lazy_in_flight: in_flight as u64,
                    snapshot_records: 0,
                    snapshot_bytes: 0,
                },
            }
        }
        ZoneStats::Snapshot(stats) => {
            let SnapshotZoneStats {
                serial,
                authoritative,
                epoch,
                records,
                bytes,
                builds,
                build_failures,
                lookups,
                lookup_failures,
            } = *stats;
            ProjectedZone {
                origin: zone.origin.to_string(),
                serial,
                authoritative,
                mode: SqlZoneMode::Snapshot,
                epoch,
                metadata_age_secs,
                counters: SqlCounters {
                    lazy_hits: 0,
                    lazy_misses: 0,
                    lazy_stale_hits: 0,
                    lazy_outage_stale_hits: 0,
                    lazy_retired_hits: 0,
                    lazy_refreshes: 0,
                    lazy_failures: 0,
                    lazy_rejected_stale: 0,
                    lazy_rejected_inflight: 0,
                    snapshot_builds: builds,
                    snapshot_build_failures: build_failures,
                    snapshot_lookups: lookups,
                    snapshot_lookup_failures: lookup_failures,
                },
                gauges: SqlGauges {
                    metadata_age_secs: Some(metadata_age_secs_f64),
                    lazy_entries: 0,
                    lazy_bytes: 0,
                    lazy_retired_entries: 0,
                    lazy_retired_bytes: 0,
                    lazy_in_flight: 0,
                    snapshot_records: records as u64,
                    snapshot_bytes: bytes as u64,
                },
            }
        }
    }
}

fn record_plugin(metrics: &SqlMetrics, label: &str, snapshot: &SqlSnapshot, per_zone: bool) {
    let zones: Vec<SqlZoneSample> = project_zones(snapshot)
        .into_iter()
        .map(|zone| SqlZoneSample {
            zone: zone.origin,
            mode: zone.mode,
            counters: zone.counters,
            gauges: zone.gauges,
        })
        .collect();
    metrics.record_plugin(label, &zones, per_zone);
    if let Some(age) = snapshot.poll_age {
        metrics.record_poll_age(label, age.as_secs_f64());
    }
    metrics.record_zones(label, snapshot.configured, snapshot.zones.len());
    metrics.record_source_down(label, snapshot.source_down);
    metrics.record_refresh_failures(label, snapshot.refresh_failures);
}
