//! Control plane wiring: the live signals it reports and the listener itself.

use doggy_dns_control::cache_control::CacheAdmin;
use doggy_dns_control::live::{LiveState, SqlSignal, SqlZoneSignal};
use doggy_dns_control::log_control::{LogLevelAdmin, LogLevelState};
use doggy_dns_core::config::DoggyDnsConfig;
use doggy_dns_nacos::watcher::NacosServiceWatcher;
use doggy_dns_observability::{LogLevelHandle, LogLevels};
use doggy_dns_sql::authority::SqlAuthority;
use std::sync::Arc;

/// Register the live runtime signals the control plane reports: one per
/// Nacos zone (subscription count), one per `sql` plugin (its zones' cache and
/// refresh stats), plus the XDP attach state. Forward/native upstream health
/// is deliberately not probed here — active upstream checks are a separate
/// concern.
pub(crate) fn build_live_state(
    watchers: &[(String, Arc<NacosServiceWatcher>)],
    sql: &[(String, Arc<SqlAuthority>)],
    xdp_attached: bool,
) -> Arc<LiveState> {
    let mut live = LiveState::new();
    for (zone, watcher) in watchers {
        let watcher = Arc::clone(watcher);
        live.register_nacos_zone(zone, move || watcher.subscribed_count() as u64);
    }
    for (label, authority) in sql {
        let authority = Arc::clone(authority);
        // The label is the plugin's chain name, `sql[<index>][<origins>]`, and
        // it is registered as-is: it is already unique per plugin.
        live.register_sql(label.clone(), move || sql_signal(&authority));
    }
    live.register_xdp(move || xdp_attached);
    Arc::new(live)
}

/// One `sql` plugin's signal: every loaded zone's stats, sorted by origin so
/// the render is stable.
fn sql_signal(authority: &SqlAuthority) -> SqlSignal {
    let mut zones = authority.stats();
    zones.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let zones = zones
        .into_iter()
        .map(|(origin, stats)| SqlZoneSignal {
            origin: origin.to_string(),
            serial: stats.serial,
            authoritative: stats.authoritative,
            epoch: stats.epoch,
            entries: stats.entries,
            bytes: stats.bytes,
            hits: stats.hits,
            misses: stats.misses,
            stale_hits: stats.stale_hits,
            refreshes: stats.refreshes,
            failures: stats.failures,
            rejected_stale: stats.rejected_stale,
            rejected_inflight: stats.rejected_inflight,
            in_flight: stats.in_flight,
        })
        .collect();
    SqlSignal { zones }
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
