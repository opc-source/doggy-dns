//! One SQL snapshot per interval, shared by `/readyz` and the OTLP recorder.

use doggy_dns_observability::{SqlCounters, SqlGauges, SqlMetrics, SqlZoneMode, SqlZoneSample};
use doggy_dns_sql::{
    LazyZoneStats, SnapshotZoneStats, SqlAuthority, SqlSnapshot, SqlZoneSnapshot, ZoneStats,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The last collected snapshots, keyed by the plugin's chain label. `/readyz`
/// reads the pre-rendered signal instead of walking every zone per probe.
pub(crate) struct SqlSnapshotStore {
    signals: RwLock<BTreeMap<String, Arc<Value>>>,
    empty: Arc<Value>,
}

impl SqlSnapshotStore {
    fn new() -> Self {
        Self {
            signals: RwLock::new(BTreeMap::new()),
            empty: Arc::new(sql_signal(None)),
        }
    }

    pub(crate) fn signal(&self, label: &str) -> Arc<Value> {
        self.signals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.empty))
    }

    pub(crate) fn labels(&self) -> Vec<String> {
        self.signals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    fn store(&self, signals: BTreeMap<String, Arc<Value>>) {
        *self
            .signals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = signals;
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
    let store = Arc::new(SqlSnapshotStore::new());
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
    let mut signals = BTreeMap::new();
    for (label, authority) in authorities {
        let snapshot = authority.snapshot();
        if let Some(metrics) = metrics {
            record_plugin(metrics, label, &snapshot, per_zone);
        }
        // Rendering happens on the collection task, not on each `/readyz` probe.
        signals.insert(label.clone(), Arc::new(sql_signal(Some(&snapshot))));
    }
    store.store(signals);
}

/// One zone's neutral projection, shared by OTLP metrics and `/readyz`.
struct ProjectedZone {
    origin: String,
    serial: u32,
    authoritative: bool,
    mode: SqlZoneMode,
    epoch: u64,
    metadata_age_secs: u64,
    counters: SqlCounters,
    gauges: SqlGauges,
}

fn project_zones(snapshot: &SqlSnapshot) -> Vec<ProjectedZone> {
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

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct SqlSignal {
    configured: usize,
    loaded: usize,
    refresh_failures: u64,
    poll_age_secs: Option<u64>,
    source_down: bool,
    zones: Vec<SqlZoneSignal>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SqlZoneSignal {
    origin: String,
    serial: u32,
    authoritative: bool,
    mode: &'static str,
    epoch: u64,
    metadata_age_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lazy: Option<LazyZoneSignal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<SnapshotZoneSignal>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LazyZoneSignal {
    entries: u64,
    bytes: u64,
    retired_entries: u64,
    retired_bytes: u64,
    hits: u64,
    misses: u64,
    stale_hits: u64,
    outage_stale_hits: u64,
    retired_hits: u64,
    refreshes: u64,
    failures: u64,
    rejected_stale: u64,
    rejected_inflight: u64,
    in_flight: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotZoneSignal {
    records: u64,
    bytes: u64,
    builds: u64,
    build_failures: u64,
    lookups: u64,
    lookup_failures: u64,
}

/// Render one plugin's live signal from the collector's last snapshot. `None`
/// is a plugin before its first collection: no configured count, no loaded
/// zones and a `null` poll age.
pub(crate) fn sql_signal(snapshot: Option<&SqlSnapshot>) -> Value {
    let signal = match snapshot {
        Some(snapshot) => SqlSignal {
            configured: snapshot.configured,
            loaded: snapshot.zones.len(),
            refresh_failures: snapshot.refresh_failures,
            poll_age_secs: snapshot.poll_age.map(|age| age.as_secs()),
            source_down: snapshot.source_down,
            zones: project_zones(snapshot)
                .into_iter()
                .map(zone_signal)
                .collect(),
        },
        None => SqlSignal::default(),
    };
    serde_json::to_value(signal).expect("sql signal is serializable")
}

fn zone_signal(zone: ProjectedZone) -> SqlZoneSignal {
    let ProjectedZone {
        origin,
        serial,
        authoritative,
        mode,
        epoch,
        metadata_age_secs,
        counters,
        gauges,
    } = zone;
    // Destructured like `project_zone`, so a counter or gauge added there
    // cannot be mapped and then silently dropped from this payload.
    let SqlCounters {
        lazy_hits,
        lazy_misses,
        lazy_stale_hits,
        lazy_outage_stale_hits,
        lazy_retired_hits,
        lazy_refreshes,
        lazy_failures,
        lazy_rejected_stale,
        lazy_rejected_inflight,
        snapshot_builds,
        snapshot_build_failures,
        snapshot_lookups,
        snapshot_lookup_failures,
    } = counters;
    let SqlGauges {
        metadata_age_secs: _,
        lazy_entries,
        lazy_bytes,
        lazy_retired_entries,
        lazy_retired_bytes,
        lazy_in_flight,
        snapshot_records,
        snapshot_bytes,
    } = gauges;
    let (lazy, snapshot) = match mode {
        SqlZoneMode::Lazy => (
            Some(LazyZoneSignal {
                entries: lazy_entries,
                bytes: lazy_bytes,
                retired_entries: lazy_retired_entries,
                retired_bytes: lazy_retired_bytes,
                hits: lazy_hits,
                misses: lazy_misses,
                stale_hits: lazy_stale_hits,
                outage_stale_hits: lazy_outage_stale_hits,
                retired_hits: lazy_retired_hits,
                refreshes: lazy_refreshes,
                failures: lazy_failures,
                rejected_stale: lazy_rejected_stale,
                rejected_inflight: lazy_rejected_inflight,
                in_flight: lazy_in_flight,
            }),
            None,
        ),
        SqlZoneMode::Snapshot => (
            None,
            Some(SnapshotZoneSignal {
                records: snapshot_records,
                bytes: snapshot_bytes,
                builds: snapshot_builds,
                build_failures: snapshot_build_failures,
                lookups: snapshot_lookups,
                lookup_failures: snapshot_lookup_failures,
            }),
        ),
    };
    SqlZoneSignal {
        origin,
        serial,
        authoritative,
        mode: mode.as_str(),
        epoch,
        metadata_age_secs,
        lazy,
        snapshot,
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

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use hickory_proto::rr::{LowerName, Name};
    use std::str::FromStr;

    fn origin(name: &str) -> LowerName {
        LowerName::from(Name::from_str(name).expect("test origin"))
    }

    /// Every stat has a distinct value, so a swapped or dropped field fails the
    /// whole-document comparison. This pins the `/readyz` and `get_runtime_status`
    /// SQL shape while the projection and metrics share the same sample.
    #[test]
    fn sql_signal_renders_every_zone_field() {
        let snapshot = SqlSnapshot {
            configured: 3,
            refresh_failures: 41,
            poll_age: Some(Duration::from_secs(42)),
            source_down: true,
            zones: vec![
                SqlZoneSnapshot {
                    origin: origin("lazy.example."),
                    stats: ZoneStats::Lazy(LazyZoneStats {
                        serial: 7,
                        authoritative: true,
                        epoch: 2,
                        entries: 11,
                        bytes: 12,
                        retired_entries: 13,
                        retired_bytes: 14,
                        hits: 15,
                        misses: 16,
                        stale_hits: 17,
                        outage_stale_hits: 18,
                        retired_hits: 19,
                        refreshes: 20,
                        failures: 21,
                        rejected_stale: 22,
                        rejected_inflight: 23,
                        in_flight: 24,
                    }),
                    metadata_age: Duration::from_secs(4),
                },
                SqlZoneSnapshot {
                    origin: origin("fast.example."),
                    stats: ZoneStats::Snapshot(SnapshotZoneStats {
                        serial: 8,
                        authoritative: false,
                        epoch: 3,
                        records: 31,
                        bytes: 32,
                        builds: 33,
                        build_failures: 34,
                        lookups: 35,
                        lookup_failures: 36,
                    }),
                    metadata_age: Duration::from_secs(5),
                },
            ],
        };
        let expected = serde_json::json!({
            "configured": 3,
            "loaded": 2,
            "refreshFailures": 41,
            "pollAgeSecs": 42,
            "sourceDown": true,
            "zones": [
                {
                    "origin": "lazy.example.",
                    "serial": 7,
                    "authoritative": true,
                    "mode": "lazy",
                    "epoch": 2,
                    "metadataAgeSecs": 4,
                    "lazy": {
                        "entries": 11,
                        "bytes": 12,
                        "retiredEntries": 13,
                        "retiredBytes": 14,
                        "hits": 15,
                        "misses": 16,
                        "staleHits": 17,
                        "outageStaleHits": 18,
                        "retiredHits": 19,
                        "refreshes": 20,
                        "failures": 21,
                        "rejectedStale": 22,
                        "rejectedInflight": 23,
                        "inFlight": 24
                    }
                },
                {
                    "origin": "fast.example.",
                    "serial": 8,
                    "authoritative": false,
                    "mode": "snapshot",
                    "epoch": 3,
                    "metadataAgeSecs": 5,
                    "snapshot": {
                        "records": 31,
                        "bytes": 32,
                        "builds": 33,
                        "buildFailures": 34,
                        "lookups": 35,
                        "lookupFailures": 36
                    }
                }
            ]
        });
        assert_eq!(sql_signal(Some(&snapshot)), expected);
    }

    #[test]
    fn store_reuses_the_rendered_signal_until_the_next_collection() {
        let store = SqlSnapshotStore::new();
        let empty = store.signal("missing");
        let snapshot = SqlSnapshot {
            configured: 1,
            refresh_failures: 0,
            poll_age: None,
            source_down: false,
            zones: Vec::new(),
        };
        let rendered = Arc::new(sql_signal(Some(&snapshot)));
        store.store(BTreeMap::from([(
            "sql[0][example.com.]".to_string(),
            Arc::clone(&rendered),
        )]));

        assert!(Arc::ptr_eq(
            &store.signal("sql[0][example.com.]"),
            &rendered
        ));
        assert!(Arc::ptr_eq(&store.signal("missing"), &empty));
    }

    #[test]
    fn sql_signal_before_the_first_snapshot_is_empty() {
        assert_eq!(
            sql_signal(None),
            serde_json::json!({
                "configured": 0,
                "loaded": 0,
                "refreshFailures": 0,
                "pollAgeSecs": null,
                "sourceDown": false,
                "zones": []
            })
        );
    }
}
