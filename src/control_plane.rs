//! Control plane wiring: the live signals it reports and the listener itself.

use crate::plugins::NacosWatcher;
use crate::reload_admin::ReloadState;
use crate::sql_metrics::SqlSnapshotStore;
use crate::sql_metrics::project_zones;
use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_control::acl_control::{AclAdmin, AclAdminError, AclPolicy, AclState};
use doggy_dns_control::live::{
    LazyZoneSignal, LiveState, SnapshotZoneSignal, SqlSignal, SqlZoneSignal,
};
use doggy_dns_control::log_control::{LogLevelAdmin, LogLevelState};
use doggy_dns_control::rrl_control::{RrlAdmin, RrlAdminError, RrlPolicy, RrlState};
use doggy_dns_core::security::{Acl, AclStatus, Rrl, RrlStatus};
use doggy_dns_observability::SqlZoneMode;
use doggy_dns_observability::{LogLevelHandle, LogLevels};
use doggy_dns_sql::SqlSnapshot;
use std::sync::Arc;

/// Register the live runtime signals the control plane reports: one per
/// Nacos plugin (its watcher's plugin-wide subscription count, keyed by the
/// plugin label `nacos[<name>]`), one per `sql` plugin (its collector-held
/// snapshot), plus the XDP attach state. Forward/native upstream health is
/// deliberately not probed here — active upstream checks are a separate
/// concern.
///
/// The recursive plugins' signals are registered by the caller: their probe
/// handles are started only after the DNS port is bound, so the two halves are
/// wired together there.
pub(crate) fn build_live_state(
    watchers: &[(String, Arc<NacosWatcher>)],
    sql: Option<&Arc<SqlSnapshotStore>>,
    xdp_attached: bool,
) -> LiveState {
    let mut live = LiveState::new();
    for (label, watcher) in watchers {
        let watcher = Arc::clone(watcher);
        live.register_nacos(label.clone(), move || watcher.subscribed_count() as u64);
    }
    if let Some(store) = sql {
        for label in store.labels() {
            let store = Arc::clone(store);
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
    live
}

/// Render one collector snapshot. The zone list is already sorted by origin.
fn sql_signal(snapshot: &SqlSnapshot) -> SqlSignal {
    let zones = project_zones(snapshot)
        .into_iter()
        .map(|zone| {
            let (lazy, snapshot) = match zone.mode {
                SqlZoneMode::Lazy => (
                    Some(LazyZoneSignal {
                        entries: zone.gauges.lazy_entries as usize,
                        bytes: zone.gauges.lazy_bytes as usize,
                        retired_entries: zone.gauges.lazy_retired_entries as usize,
                        retired_bytes: zone.gauges.lazy_retired_bytes as usize,
                        hits: zone.counters.lazy_hits,
                        misses: zone.counters.lazy_misses,
                        stale_hits: zone.counters.lazy_stale_hits,
                        outage_stale_hits: zone.counters.lazy_outage_stale_hits,
                        retired_hits: zone.counters.lazy_retired_hits,
                        refreshes: zone.counters.lazy_refreshes,
                        failures: zone.counters.lazy_failures,
                        rejected_stale: zone.counters.lazy_rejected_stale,
                        rejected_inflight: zone.counters.lazy_rejected_inflight,
                        in_flight: zone.gauges.lazy_in_flight as usize,
                    }),
                    None,
                ),
                SqlZoneMode::Snapshot => (
                    None,
                    Some(SnapshotZoneSignal {
                        records: zone.gauges.snapshot_records as usize,
                        bytes: zone.gauges.snapshot_bytes as usize,
                        builds: zone.counters.snapshot_builds,
                        build_failures: zone.counters.snapshot_build_failures,
                        lookups: zone.counters.snapshot_lookups,
                        lookup_failures: zone.counters.snapshot_lookup_failures,
                    }),
                ),
            };
            SqlZoneSignal {
                origin: zone.origin,
                serial: zone.serial,
                authoritative: zone.authoritative,
                mode: zone.mode.as_str().to_string(),
                epoch: zone.epoch,
                metadata_age_secs: zone.metadata_age_secs,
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

pub(crate) fn acl_admin(acl: Arc<Acl>, reload: Arc<ReloadState>) -> Arc<dyn AclAdmin> {
    Arc::new(CoreAcl { acl, reload })
}

/// Serialize one runtime policy change with reload commits and record its
/// generation impact from the effective-policy difference.
fn with_override<T, E>(
    reload: &ReloadState,
    field: &'static str,
    active: bool,
    apply: impl FnOnce() -> Result<(T, bool), E>,
) -> Result<T, E> {
    let guard = reload.lock_mutation();
    let (value, changed) = apply()?;
    reload.set_override_locked(&guard, field, active, changed);
    Ok(value)
}

/// The control plane's view of the query path's policy. Both hold the same
/// `Arc<Acl>`, so a `set_acl` call takes effect on the next query.
struct CoreAcl {
    acl: Arc<Acl>,
    reload: Arc<ReloadState>,
}

impl AclAdmin for CoreAcl {
    fn current(&self) -> AclState {
        to_acl_state(self.acl.status())
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError> {
        // Same lock order as a reload commit: mutation writer, then policy
        // writer. A policy that does not compile is the caller's mistake, not
        // a server failure, so it maps to `invalid_params` on the MCP side.
        with_override(&self.reload, "acl", true, || {
            let before = self.acl.status().config;
            self.acl.set(policy).map_err(AclAdminError::Invalid)?;
            let changed = self.acl.status().config != before;
            Ok((self.current(), changed))
        })
    }

    fn reset(&self) -> Result<AclState, AclAdminError> {
        with_override(&self.reload, "acl", false, || {
            let before = self.acl.status().config;
            self.acl.reset();
            let changed = self.acl.status().config != before;
            Ok((self.current(), changed))
        })
    }
}

pub(crate) fn rrl_admin(rrl: Arc<Rrl>, reload: Arc<ReloadState>) -> Arc<dyn RrlAdmin> {
    Arc::new(CoreRrl { rrl, reload })
}

/// The control plane's view of the query path's limiter. Both hold the same
/// `Arc<Rrl>`, so a `set_rrl` call takes effect on the next response.
struct CoreRrl {
    rrl: Arc<Rrl>,
    reload: Arc<ReloadState>,
}

impl RrlAdmin for CoreRrl {
    fn current(&self) -> RrlState {
        to_rrl_state(self.rrl.status())
    }

    fn set(&self, policy: RrlPolicy) -> Result<RrlState, RrlAdminError> {
        with_override(&self.reload, "rrl", true, || {
            let before = self.rrl.status().config;
            self.rrl.set(policy).map_err(RrlAdminError::Invalid)?;
            let changed = self.rrl.status().config != before;
            Ok((self.current(), changed))
        })
    }

    fn reset(&self) -> Result<RrlState, RrlAdminError> {
        with_override(&self.reload, "rrl", false, || {
            let before = self.rrl.status().config;
            self.rrl.reset();
            let changed = self.rrl.status().config != before;
            Ok((self.current(), changed))
        })
    }
}

fn to_rrl_state(status: RrlStatus) -> RrlState {
    let RrlStatus {
        config,
        candidates,
        exempt,
        over_limit,
        dropped,
        truncated,
        logged,
    } = status;
    RrlState {
        policy: config,
        candidates,
        exempt,
        over_limit,
        dropped,
        truncated,
        logged,
    }
}

fn to_acl_state(status: AclStatus) -> AclState {
    let AclStatus {
        config,
        denied,
        dropped,
    } = status;
    AclState {
        policy: config,
        denied,
        dropped,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_control_plane(
    config: &DoggyDnsConfig,
    current: doggy_dns_control::state::CurrentTools,
    live: Arc<LiveState>,
    log_level: LogLevelHandle,
    reload: Arc<dyn doggy_dns_control::ReloadAdmin>,
    reload_state: Arc<ReloadState>,
    acl_admin: Arc<dyn AclAdmin>,
    rrl_admin: Arc<dyn RrlAdmin>,
) -> Option<doggy_dns_control::ControlPlaneHandle> {
    if !config.control.enabled {
        return None;
    }

    // The token is the only guard `/mcp` has, and every mutating tool is
    // reachable through it: `set_acl` can switch filtering off outright,
    // `explain_query` with `resolve = true` bypasses ACL/RRL, and
    // `get_runtime_status`/`get_config` read the policy and the redacted
    // configuration. A token-less listener is a supported (local-only) setup, so
    // this warns rather than refusing to start.
    if config.control.token.is_none()
        && config
            .control
            .endpoints
            .iter()
            .any(|endpoint| endpoint == "mcp")
    {
        tracing::warn!(
            listen_addr = %config.control.listen_addr,
            port = config.control.port,
            "control plane serves /mcp without [control].token: any client that can reach \
             this port can call set_acl or set_rrl, disable the listener ACL/RRL, call \
             explain_query with resolve=true to bypass ACL/RRL, and read the policies and \
             configuration; set a token unless the port is reachable only by trusted \
             operators"
        );
    }

    let state = Arc::new(
        doggy_dns_control::build_state(
            // The control plane reports this hostname as its identity; the OTel
            // resource derives the same value for `host.name`.
            doggy_dns_observability::detect_hostname(),
            env!("CARGO_PKG_VERSION").to_string(),
            doggy_dns_basic::net::socket_addr(&config.server.listen_addr, config.server.port)
                .map(|addr| addr.to_string())
                .unwrap_or_else(|_| {
                    format!("{}:{}", config.server.listen_addr, config.server.port)
                }),
            doggy_dns_control::state::McpState::enabled_protocols(config),
            current,
            Arc::new(ObservabilityLogs {
                handle: log_level,
                reload: reload_state,
            }),
            acl_admin,
            rrl_admin,
        )
        .with_reload_control(reload),
    );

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
struct ObservabilityLogs {
    handle: LogLevelHandle,
    reload: Arc<ReloadState>,
}

impl LogLevelAdmin for ObservabilityLogs {
    fn current(&self) -> LogLevelState {
        to_control(self.handle.current())
    }

    fn set(&self, directives: &str) -> Result<LogLevelState, String> {
        let current = self.handle.current();
        if current.stdout.is_none() && current.otlp.is_none() {
            return Err(
                "no log output is enabled; check the observability.logs settings".to_string(),
            );
        }
        with_override(&self.reload, "log_level", true, || {
            let before = to_control(self.handle.current());
            let state = self.handle.set(directives).map(to_control)?;
            let changed = before.stdout != state.stdout || before.otlp != state.otlp;
            Ok((state, changed))
        })
    }

    fn reset(&self) -> Result<LogLevelState, String> {
        let current = self.handle.current();
        if current.stdout.is_none() && current.otlp.is_none() {
            return Err(
                "no log output is enabled; check the observability.logs settings".to_string(),
            );
        }
        with_override(&self.reload, "log_level", false, || {
            let before = to_control(self.handle.current());
            let state = self.handle.reset().map(to_control)?;
            let changed = before.stdout != state.stdout || before.otlp != state.otlp;
            Ok((state, changed))
        })
    }
}

fn to_control(levels: LogLevels) -> LogLevelState {
    LogLevelState {
        stdout: levels.stdout,
        otlp: levels.otlp,
    }
}
