//! Control plane wiring: the live signals it reports and the listener itself.

use crate::plugins::NacosWatcher;
use crate::reload_admin::ReloadState;
use crate::sql_metrics::SqlSnapshotStore;
use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_control::OverrideCancel;
use doggy_dns_control::acl_control::{AclAdmin, AclAdminError, AclPolicy, AclState};
use doggy_dns_control::live::LiveState;
use doggy_dns_control::log_control::{LogLevelAdmin, LogLevelAdminError, LogLevelState};
use doggy_dns_control::rrl_control::{RrlAdmin, RrlAdminError, RrlPolicy, RrlState};
use doggy_dns_core::security::{Acl, AclStatus, Rrl, RrlStatus};
use doggy_dns_observability::{LogLevelHandle, LogLevels};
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
            live.register_shared(label.clone(), move || store.signal(&label));
        }
    }
    live.register_xdp(move || xdp_attached);
    live
}

pub(crate) fn acl_admin(acl: Arc<Acl>, reload: Arc<ReloadState>) -> Arc<dyn AclAdmin> {
    Arc::new(CoreAcl { acl, reload })
}

/// Serialize one runtime policy change with reload commits and record its
/// generation impact from the effective-policy difference. The mutation
/// writer wait is bounded so a long reload commit cannot pin the blocking
/// thread running this override.
fn with_override<T, E>(
    reload: &ReloadState,
    field: &'static str,
    active: bool,
    cancel: Option<&OverrideCancel>,
    on_error: fn(String) -> E,
    apply: impl FnOnce() -> Result<(T, bool), E>,
) -> Result<T, E> {
    if cancel.is_some_and(OverrideCancel::is_cancelled) {
        return Err(on_error(format!(
            "the {field} override was cancelled before it applied"
        )));
    }
    let guard = reload.lock_mutation_blocking().map_err(|_| {
        on_error(format!(
            "timed out waiting for the active reload commit before applying the {field} override"
        ))
    })?;
    if let Some(cancel) = cancel
        && !cancel.begin_apply()
    {
        return Err(on_error(format!(
            "the {field} override was cancelled before it applied"
        )));
    }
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

impl CoreAcl {
    fn set_with(
        &self,
        policy: AclPolicy,
        cancel: Option<&OverrideCancel>,
    ) -> Result<AclState, AclAdminError> {
        // Same lock order as a reload commit: mutation writer, then policy
        // writer. A policy that does not compile is the caller's mistake, not
        // a server failure, so it maps to `invalid_params` on the MCP side.
        with_override(
            &self.reload,
            "acl",
            true,
            cancel,
            AclAdminError::Internal,
            || {
                let before = self.acl.status().config;
                self.acl.set(policy).map_err(AclAdminError::Invalid)?;
                let changed = self.acl.status().config != before;
                Ok((self.current(), changed))
            },
        )
    }

    fn reset_with(&self, cancel: Option<&OverrideCancel>) -> Result<AclState, AclAdminError> {
        with_override(
            &self.reload,
            "acl",
            false,
            cancel,
            AclAdminError::Internal,
            || {
                let before = self.acl.status().config;
                self.acl.reset();
                let changed = self.acl.status().config != before;
                Ok((self.current(), changed))
            },
        )
    }
}

impl AclAdmin for CoreAcl {
    fn current(&self) -> AclState {
        to_acl_state(self.acl.status())
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError> {
        self.set_with(policy, None)
    }

    fn reset(&self) -> Result<AclState, AclAdminError> {
        self.reset_with(None)
    }

    fn set_cancellable(
        &self,
        policy: AclPolicy,
        cancel: &OverrideCancel,
    ) -> Result<AclState, AclAdminError> {
        self.set_with(policy, Some(cancel))
    }

    fn reset_cancellable(&self, cancel: &OverrideCancel) -> Result<AclState, AclAdminError> {
        self.reset_with(Some(cancel))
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

impl CoreRrl {
    fn set_with(
        &self,
        policy: RrlPolicy,
        cancel: Option<&OverrideCancel>,
    ) -> Result<RrlState, RrlAdminError> {
        with_override(
            &self.reload,
            "rrl",
            true,
            cancel,
            RrlAdminError::Internal,
            || {
                let before = self.rrl.status().config;
                self.rrl.set(policy).map_err(RrlAdminError::Invalid)?;
                let changed = self.rrl.status().config != before;
                Ok((self.current(), changed))
            },
        )
    }

    fn reset_with(&self, cancel: Option<&OverrideCancel>) -> Result<RrlState, RrlAdminError> {
        with_override(
            &self.reload,
            "rrl",
            false,
            cancel,
            RrlAdminError::Internal,
            || {
                let before = self.rrl.status().config;
                self.rrl.reset();
                let changed = self.rrl.status().config != before;
                Ok((self.current(), changed))
            },
        )
    }
}

impl RrlAdmin for CoreRrl {
    fn current(&self) -> RrlState {
        to_rrl_state(self.rrl.status())
    }

    fn set(&self, policy: RrlPolicy) -> Result<RrlState, RrlAdminError> {
        self.set_with(policy, None)
    }

    fn reset(&self) -> Result<RrlState, RrlAdminError> {
        self.reset_with(None)
    }

    fn set_cancellable(
        &self,
        policy: RrlPolicy,
        cancel: &OverrideCancel,
    ) -> Result<RrlState, RrlAdminError> {
        self.set_with(policy, Some(cancel))
    }

    fn reset_cancellable(&self, cancel: &OverrideCancel) -> Result<RrlState, RrlAdminError> {
        self.reset_with(Some(cancel))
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

impl ObservabilityLogs {
    fn set_with(
        &self,
        directives: &str,
        cancel: Option<&OverrideCancel>,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        let current = self.handle.current();
        if current.stdout.is_none() && current.otlp.is_none() {
            return Err(LogLevelAdminError::Invalid(
                "no log output is enabled; check the observability.logs settings".to_string(),
            ));
        }
        with_override(
            &self.reload,
            "log_level",
            true,
            cancel,
            LogLevelAdminError::Internal,
            || {
                let before = to_control(self.handle.current());
                let state = self
                    .handle
                    .set(directives)
                    .map(to_control)
                    .map_err(LogLevelAdminError::Invalid)?;
                let changed = before.stdout != state.stdout || before.otlp != state.otlp;
                Ok((state, changed))
            },
        )
    }

    fn reset_with(
        &self,
        cancel: Option<&OverrideCancel>,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        let current = self.handle.current();
        if current.stdout.is_none() && current.otlp.is_none() {
            return Err(LogLevelAdminError::Invalid(
                "no log output is enabled; check the observability.logs settings".to_string(),
            ));
        }
        with_override(
            &self.reload,
            "log_level",
            false,
            cancel,
            LogLevelAdminError::Internal,
            || {
                let before = to_control(self.handle.current());
                let state = self
                    .handle
                    .reset()
                    .map(to_control)
                    .map_err(LogLevelAdminError::Internal)?;
                let changed = before.stdout != state.stdout || before.otlp != state.otlp;
                Ok((state, changed))
            },
        )
    }
}

impl LogLevelAdmin for ObservabilityLogs {
    fn current(&self) -> LogLevelState {
        to_control(self.handle.current())
    }

    fn set(&self, directives: &str) -> Result<LogLevelState, LogLevelAdminError> {
        self.set_with(directives, None)
    }

    fn reset(&self) -> Result<LogLevelState, LogLevelAdminError> {
        self.reset_with(None)
    }

    fn set_cancellable(
        &self,
        directives: &str,
        cancel: &OverrideCancel,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        self.set_with(directives, Some(cancel))
    }

    fn reset_cancellable(
        &self,
        cancel: &OverrideCancel,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        self.reset_with(Some(cancel))
    }
}

fn to_control(levels: LogLevels) -> LogLevelState {
    LogLevelState {
        stdout: levels.stdout,
        otlp: levels.otlp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doggy_dns_basic::Source;
    use doggy_dns_control::reload_control::LoadedFrom;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cancelled_override_is_not_applied_or_generation_bumped() {
        let reload = ReloadState::new(Source::Local, LoadedFrom::File, None, None);
        let applied = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&applied);
        let cancel = OverrideCancel::new();
        assert!(!cancel.cancel());
        let result = with_override(
            &reload,
            "acl",
            true,
            Some(&cancel),
            AclAdminError::Internal,
            || {
                flag.store(true, Ordering::Release);
                Ok(((), true))
            },
        );
        assert!(result.is_err());
        assert!(!applied.load(Ordering::Acquire));
        assert_eq!(reload.generation(), 1);
    }
}
