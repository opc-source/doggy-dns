//! Control plane wiring: the live signals it reports and the listener itself.

use crate::reload_admin::ReloadState;
use crate::sql_metrics::SqlSnapshotStore;
use doggy_dns_control::acl_control::{
    AclAction, AclAdmin, AclAdminError, AclDefault, AclPolicy, AclState,
};
use doggy_dns_control::live::{
    LazyZoneSignal, LiveState, SnapshotZoneSignal, SqlSignal, SqlZoneSignal,
};
use doggy_dns_control::log_control::{LogLevelAdmin, LogLevelState};
use doggy_dns_control::rrl_control::{RrlAdmin, RrlAdminError, RrlPolicy, RrlState};
use doggy_dns_core::config::DoggyDnsConfig;
// The binary does not depend on `doggy-dns-basic` directly; `doggy-dns-core`
// re-exports the whole crate as `config`.
use doggy_dns_core::config::acl::{
    AclAction as BasicAction, AclConfig, AclDefault as BasicDefault,
};
use doggy_dns_core::security::{Acl, AclStatus, Rrl, RrlStatus};
use doggy_dns_nacos::watcher::NacosServiceWatcher;
use doggy_dns_observability::{LogLevelHandle, LogLevels};
use doggy_dns_sql::{SqlSnapshot, ZoneStats};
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
    watchers: &[(String, Arc<NacosServiceWatcher>)],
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

pub(crate) fn acl_admin(acl: Arc<Acl>, reload: Arc<ReloadState>) -> Arc<dyn AclAdmin> {
    Arc::new(CoreAcl { acl, reload })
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
        // A policy that does not compile is the caller's mistake, not a server
        // failure, so it maps to `invalid_params` on the MCP side.
        self.acl
            .set(to_acl_config(policy))
            .map_err(AclAdminError::Invalid)?;
        self.reload.set_override("acl", true);
        Ok(self.current())
    }

    fn reset(&self) -> Result<AclState, AclAdminError> {
        self.acl.reset();
        self.reload.set_override("acl", false);
        Ok(self.current())
    }
}

fn to_acl_config(policy: AclPolicy) -> AclConfig {
    AclConfig {
        enabled: policy.enabled,
        default: match policy.default {
            AclDefault::Allow => BasicDefault::Allow,
            AclDefault::Deny => BasicDefault::Deny,
        },
        allow: policy.allow,
        deny: policy.deny,
        action: match policy.action {
            AclAction::Refuse => BasicAction::Refuse,
            AclAction::Drop => BasicAction::Drop,
        },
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
        self.rrl
            .set(to_rrl_config(policy))
            .map_err(RrlAdminError::Invalid)?;
        self.reload.set_override("rrl", true);
        Ok(self.current())
    }

    fn reset(&self) -> Result<RrlState, RrlAdminError> {
        self.rrl.reset();
        self.reload.set_override("rrl", false);
        Ok(self.current())
    }
}

fn to_rrl_config(policy: RrlPolicy) -> doggy_dns_core::config::rrl::RrlConfig {
    doggy_dns_core::config::rrl::RrlConfig {
        enabled: policy.enabled,
        positive_per_second: policy.positive_per_second,
        nodata_per_second: policy.nodata_per_second,
        nxdomain_per_second: policy.nxdomain_per_second,
        referral_per_second: policy.referral_per_second,
        errors_per_second: policy.errors_per_second,
        all_per_second: policy.all_per_second,
        bytes_per_second: policy.bytes_per_second,
        window_secs: policy.window_secs,
        slip: policy.slip,
        ipv4_prefix_len: policy.ipv4_prefix_len,
        ipv6_prefix_len: policy.ipv6_prefix_len,
        log_only: policy.log_only,
        exempt_clients: policy.exempt_clients,
        max_table_size: policy.max_table_size,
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
        policy: RrlPolicy {
            enabled: config.enabled,
            positive_per_second: config.positive_per_second,
            nodata_per_second: config.nodata_per_second,
            nxdomain_per_second: config.nxdomain_per_second,
            referral_per_second: config.referral_per_second,
            errors_per_second: config.errors_per_second,
            all_per_second: config.all_per_second,
            bytes_per_second: config.bytes_per_second,
            window_secs: config.window_secs,
            slip: config.slip,
            ipv4_prefix_len: config.ipv4_prefix_len,
            ipv6_prefix_len: config.ipv6_prefix_len,
            log_only: config.log_only,
            exempt_clients: config.exempt_clients,
            max_table_size: config.max_table_size,
        },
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
        policy: AclPolicy {
            enabled: config.enabled,
            default: match config.default {
                BasicDefault::Allow => AclDefault::Allow,
                BasicDefault::Deny => AclDefault::Deny,
            },
            allow: config.allow,
            deny: config.deny,
            action: match config.action {
                BasicAction::Refuse => AclAction::Refuse,
                BasicAction::Drop => AclAction::Drop,
            },
        },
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
            doggy_dns_core::config::net::socket_addr(
                &config.server.listen_addr,
                config.server.port,
            )
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| format!("{}:{}", config.server.listen_addr, config.server.port)),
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
        let state = self.handle.set(directives).map(to_control)?;
        self.reload.set_override("log_level", true);
        Ok(state)
    }

    fn reset(&self) -> Result<LogLevelState, String> {
        let state = self.handle.reset().map(to_control)?;
        self.reload.set_override("log_level", false);
        Ok(state)
    }
}

fn to_control(levels: LogLevels) -> LogLevelState {
    LogLevelState {
        stdout: levels.stdout,
        otlp: levels.otlp,
    }
}
