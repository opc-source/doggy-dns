//! One SQL snapshot per interval, shared by `/readyz` and the OTLP recorder.

use doggy_dns_observability::{SqlCounters, SqlGauges, SqlMetrics, SqlZoneMode, SqlZoneSample};
use doggy_dns_sql::{SqlAuthority, SqlSnapshot, ZoneStats};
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
    snapshot
        .zones
        .iter()
        .map(|zone| {
            let metadata_age_secs = zone.metadata_age.as_secs();
            let metadata_age_secs_f64 = zone.metadata_age.as_secs_f64();
            match &zone.stats {
                ZoneStats::Lazy(stats) => ProjectedZone {
                    origin: zone.origin.to_string(),
                    serial: stats.serial,
                    authoritative: stats.authoritative,
                    mode: SqlZoneMode::Lazy,
                    epoch: stats.epoch,
                    metadata_age_secs,
                    counters: SqlCounters {
                        lazy_hits: stats.hits,
                        lazy_misses: stats.misses,
                        lazy_stale_hits: stats.stale_hits,
                        lazy_outage_stale_hits: stats.outage_stale_hits,
                        lazy_retired_hits: stats.retired_hits,
                        lazy_refreshes: stats.refreshes,
                        lazy_failures: stats.failures,
                        lazy_rejected_stale: stats.rejected_stale,
                        lazy_rejected_inflight: stats.rejected_inflight,
                        ..SqlCounters::default()
                    },
                    gauges: SqlGauges {
                        lazy_entries: stats.entries as u64,
                        lazy_bytes: stats.bytes as u64,
                        lazy_retired_entries: stats.retired_entries as u64,
                        lazy_retired_bytes: stats.retired_bytes as u64,
                        lazy_in_flight: stats.in_flight as u64,
                        metadata_age_secs: Some(metadata_age_secs_f64),
                        ..SqlGauges::default()
                    },
                },
                ZoneStats::Snapshot(stats) => ProjectedZone {
                    origin: zone.origin.to_string(),
                    serial: stats.serial,
                    authoritative: stats.authoritative,
                    mode: SqlZoneMode::Snapshot,
                    epoch: stats.epoch,
                    metadata_age_secs,
                    counters: SqlCounters {
                        snapshot_builds: stats.builds,
                        snapshot_build_failures: stats.build_failures,
                        snapshot_lookups: stats.lookups,
                        snapshot_lookup_failures: stats.lookup_failures,
                        ..SqlCounters::default()
                    },
                    gauges: SqlGauges {
                        snapshot_records: stats.records as u64,
                        snapshot_bytes: stats.bytes as u64,
                        metadata_age_secs: Some(metadata_age_secs_f64),
                        ..SqlGauges::default()
                    },
                },
            }
        })
        .collect()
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
