//! Control plane wiring: the live signals it reports and the listener itself.

use crate::sql_metrics::SqlSnapshotStore;
use doggy_dns_control::cache_control::CacheAdmin;
use doggy_dns_control::live::{
    LazyZoneSignal, LiveState, SnapshotZoneSignal, SqlSignal, SqlZoneSignal,
};
use doggy_dns_control::log_control::{LogLevelAdmin, LogLevelState};
use doggy_dns_core::config::DoggyDnsConfig;
use doggy_dns_nacos::watcher::NacosServiceWatcher;
use doggy_dns_observability::{LogLevelHandle, LogLevels};
use doggy_dns_sql::{SqlSnapshot, ZoneStats};
use std::sync::Arc;

/// Register the live runtime signals the control plane reports: one per
/// Nacos zone (subscription count), one per `sql` plugin (its collector-held
/// snapshot), plus the XDP attach state. Forward/native upstream health is
/// deliberately not probed here — active upstream checks are a separate
/// concern.
pub(crate) fn build_live_state(
    watchers: &[(String, Arc<NacosServiceWatcher>)],
    sql: Option<&Arc<SqlSnapshotStore>>,
    xdp_attached: bool,
) -> Arc<LiveState> {
    let mut live = LiveState::new();
    for (zone, watcher) in watchers {
        let watcher = Arc::clone(watcher);
        live.register_nacos_zone(zone, move || watcher.subscribed_count() as u64);
    }
    if let Some(store) = sql {
        for label in store.labels() {
            let store = Arc::clone(store);
            // The label is the plugin's chain name, `sql[<index>][<origins>]`;
            // it is registered as-is because it is already unique per plugin.
            live.register_sql(label.clone(), move || {
                store
                    .get(&label)
                    .as_deref()
                    .map(sql_signal)
                    .unwrap_or_default()
            });
        }
    }
    live.register_xdp(move || xdp_attached);
    Arc::new(live)
}

/// Render one collector snapshot. The zone list is already sorted by origin.
fn sql_signal(snapshot: &SqlSnapshot) -> SqlSignal {
    let zones = snapshot
        .zones
        .iter()
        .map(|zone| {
            let (lazy, snapshot) = match &zone.stats {
                ZoneStats::Lazy(stats) => (
                    Some(LazyZoneSignal {
                        entries: stats.entries,
                        bytes: stats.bytes,
                        retired_entries: stats.retired_entries,
                        retired_bytes: stats.retired_bytes,
                        hits: stats.hits,
                        misses: stats.misses,
                        stale_hits: stats.stale_hits,
                        outage_stale_hits: stats.outage_stale_hits,
                        retired_hits: stats.retired_hits,
                        refreshes: stats.refreshes,
                        failures: stats.failures,
                        rejected_stale: stats.rejected_stale,
                        rejected_inflight: stats.rejected_inflight,
                        in_flight: stats.in_flight,
                    }),
                    None,
                ),
                ZoneStats::Snapshot(stats) => (
                    None,
                    Some(SnapshotZoneSignal {
                        records: stats.records,
                        bytes: stats.bytes,
                        builds: stats.builds,
                        build_failures: stats.build_failures,
                        lookups: stats.lookups,
                        lookup_failures: stats.lookup_failures,
                    }),
                ),
            };
            SqlZoneSignal {
                origin: zone.origin.to_string(),
                serial: zone.stats.serial(),
                authoritative: zone.stats.authoritative(),
                mode: zone.stats.mode().as_str().to_string(),
                epoch: zone.stats.epoch(),
                metadata_age_secs: zone.metadata_age.as_secs(),
                lazy,
                snapshot,
            }
        })
        .collect();
    SqlSignal {
        configured: snapshot.configured,
        loaded: snapshot.zones.len(),
        refresh_failures: snapshot.refresh_failures,
        poll_age_secs: snapshot.poll_age.map(|age| age.as_secs()),
        source_down: snapshot.source_down,
        zones,
    }
}

pub(crate) fn start_control_plane(
    config: &DoggyDnsConfig,
    config_content: &str,
    live: Arc<LiveState>,
    log_level: LogLevelHandle,
    cache_admin: Arc<dyn CacheAdmin>,
) -> Option<doggy_dns_control::ControlPlaneHandle> {
    if !config.control.enabled {
        return None;
    }

    let state = Arc::new(doggy_dns_control::build_state(
        // The control plane reports this hostname as its identity; the OTel
        // resource derives the same value for `host.name`.
        doggy_dns_observability::detect_hostname(),
        env!("CARGO_PKG_VERSION").to_string(),
        doggy_dns_core::config::net::socket_addr(&config.server.listen_addr, config.server.port)
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| format!("{}:{}", config.server.listen_addr, config.server.port)),
        doggy_dns_control::state::McpState::enabled_protocols(config),
        doggy_dns_control::snapshots_from(&config.plugins),
        config_content,
        Arc::new(ObservabilityLogs(log_level)),
        cache_admin,
    ));

    let control_config = config.control.clone();

    // A control port the previous process still holds is the expected case
    // during a restart — the DNS sockets overlap, the control port does not —
    // so the bind is retried rather than given up on. The only error left here
    // is an unusable listen address, which still must not stop DNS.
    match doggy_dns_control::start_retrying(
        state,
        live,
        control_config,
        doggy_dns_control::BIND_RETRY_INTERVAL,
        doggy_dns_core::reuseport::DNS_PORT_OVERLAP_SUPPORTED,
    ) {
        Ok(handle) => {
            tracing::info!(addr = %handle.addr, "control plane starting");
            Some(handle)
        }
        Err(error) => {
            tracing::error!(%error, "failed to start control plane; continuing with dns only");
            None
        }
    }
}

/// The control plane's log-filter contract over the observability subscriber.
struct ObservabilityLogs(LogLevelHandle);

impl LogLevelAdmin for ObservabilityLogs {
    fn current(&self) -> LogLevelState {
        to_control(self.0.current())
    }

    fn set(&self, directives: &str) -> Result<LogLevelState, String> {
        self.0.set(directives).map(to_control)
    }

    fn reset(&self) -> Result<LogLevelState, String> {
        self.0.reset().map(to_control)
    }
}

fn to_control(levels: LogLevels) -> LogLevelState {
    LogLevelState {
        stdout: levels.stdout,
        otlp: levels.otlp,
    }
}
