use crate::acl_control::AclState;
use crate::log_control::LogLevelState;
use crate::rrl_control::RrlState;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

type Probe = dyn Fn() -> Arc<Value> + Send + Sync;

/// Standard signal shape for one Nacos plugin. One watcher is shared by all
/// zones of that plugin, so the count is plugin-wide and the signal is keyed
/// once per plugin (`nacos[<name>]`), not once per zone.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NacosSignal {
    subscribed_services: u64,
}

/// Fast-path signal shape for the XDP program.
#[derive(Serialize)]
struct XdpSignal {
    attached: bool,
}

/// Runtime configuration delivery signal.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSignal {
    pub source: String,
    pub available: bool,
    pub lkg_active: bool,
    pub rejected: bool,
    pub persisted: bool,
}

/// Root-reachability signal for one `recursive` plugin. Neutral shape: the
/// binary fills it from `PrimeState`, the control crate never depends on the
/// plugin.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RecursiveSignal {
    /// `shared` (DNS worker runtime) or `dedicated` (own pool).
    pub pool: String,
    pub worker_threads: Option<usize>,
    pub primed: bool,
    pub last_error: Option<String>,
    pub last_success_age_secs: Option<u64>,
}

/// Whole-snapshot envelope. The signals are keyed by registered name, so this
/// is the one object whose keys are not statically known; a `BTreeMap` keeps
/// the emitted order stable (sorted by name, as the hand-built map was — that
/// map sorted only because serde_json's default map is a `BTreeMap`, i.e. no
/// `preserve_order` feature in this workspace).
#[derive(Serialize)]
struct RuntimeSnapshot {
    signals: BTreeMap<String, Arc<Value>>,
    /// Only the MCP `get_runtime_status` payload carries it; `/readyz` does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    logs: Option<LogLevelState>,
    /// The runtime ACL policy and its counters, likewise MCP-only: `/readyz`
    /// reports whether this instance serves, not what it refuses.
    #[serde(skip_serializing_if = "Option::is_none")]
    acl: Option<AclState>,
    /// The runtime RRL policy and counters, likewise MCP-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    rrl: Option<RrlState>,
}

/// Registry of live runtime signals behind the control plane's `/readyz`
/// endpoint and the MCP `get_runtime_status` tool.
///
/// Probes are cheap closures over shared atomics or lock-protected maps;
/// they run per request and must never block. Each registered probe returns
/// one JSON value under its name in the snapshot's `signals` object.
#[derive(Default)]
pub struct LiveState {
    probes: Vec<(String, Arc<Probe>)>,
}

impl LiveState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a named live signal. Names should be stable and unique per
    /// plugin or subsystem (e.g. `nacos[<name>]`, `sql[<name>]`, `xdp`).
    pub fn register(
        &mut self,
        name: impl Into<String>,
        probe: impl Fn() -> Value + Send + Sync + 'static,
    ) {
        self.register_shared(name, move || Arc::new(probe()));
    }

    /// Register a probe that already holds its rendered JSON value, so a
    /// snapshot signal built off the request path is not rebuilt per request.
    pub fn register_shared(
        &mut self,
        name: impl Into<String>,
        probe: impl Fn() -> Arc<Value> + Send + Sync + 'static,
    ) {
        self.probes.push((name.into(), Arc::new(probe)));
    }

    /// Signal for one Nacos plugin, keyed by its chain label
    /// (`nacos[<name>]`): `{"subscribedServices": n}`.
    ///
    /// The instance data lives in the Nacos client's cache, so this is the only
    /// thing doggy-dns knows about a plugin: how many names it subscribed. The
    /// watcher is shared by every configured zone, so the name is the plugin's
    /// label rather than a zone suffix.
    pub fn register_nacos(
        &mut self,
        name: impl Into<String>,
        subscribed_services: impl Fn() -> u64 + Send + Sync + 'static,
    ) {
        self.register(name, move || {
            serde_json::to_value(NacosSignal {
                subscribed_services: subscribed_services(),
            })
            .expect("nacos signal is serializable")
        });
    }

    /// Fast-path signal: `{"attached": bool}` for the XDP program.
    pub fn register_xdp(&mut self, attached: impl Fn() -> bool + Send + Sync + 'static) {
        self.register("xdp", move || {
            serde_json::to_value(XdpSignal {
                attached: attached(),
            })
            .expect("xdp signal is serializable")
        });
    }

    /// Runtime configuration delivery signal under `config`.
    pub fn register_config(&mut self, probe: impl Fn() -> ConfigSignal + Send + Sync + 'static) {
        self.register("config", move || {
            serde_json::to_value(probe()).expect("config signal is serializable")
        });
    }

    /// Signal for one `recursive` plugin, keyed by its chain label
    /// (`recursive[<name>]`).
    pub fn register_recursive(
        &mut self,
        name: impl Into<String>,
        probe: impl Fn() -> RecursiveSignal + Send + Sync + 'static,
    ) {
        self.register(name, move || {
            serde_json::to_value(probe()).expect("recursive signal is serializable")
        });
    }

    /// Evaluate every probe once. Shape: `{"signals": {name: value, ...}}`.
    pub fn snapshot(&self) -> Value {
        self.snapshot_with(None, None, None)
    }

    /// Like [`snapshot`](Self::snapshot), off the async worker. Probes take
    /// shared-state locks; the management runtime is single-threaded and also
    /// serves `/readyz`, so a slow probe must not stall it.
    pub async fn snapshot_async(self: &Arc<Self>) -> Value {
        let live = Arc::clone(self);
        tokio::task::spawn_blocking(move || live.snapshot())
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "live state snapshot task failed");
                serde_json::json!({"signals": {}})
            })
    }

    /// Like [`snapshot_with_controls`](Self::snapshot_with_controls), off the
    /// async worker.
    pub async fn snapshot_with_controls_async(
        self: &Arc<Self>,
        logs: LogLevelState,
        acl: AclState,
        rrl: RrlState,
    ) -> Value {
        let live = Arc::clone(self);
        tokio::task::spawn_blocking(move || live.snapshot_with_controls(logs, acl, rrl))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "runtime status snapshot task failed");
                serde_json::json!({"signals": {}})
            })
    }

    /// Like [`snapshot`](Self::snapshot), with the log filter state under
    /// `logs` and the runtime ACL/RRL policies under `acl`/`rrl`. Only the MCP
    /// `get_runtime_status` payload carries them; `/readyz` calls
    /// [`snapshot`](Self::snapshot).
    pub fn snapshot_with_controls(
        &self,
        logs: LogLevelState,
        acl: AclState,
        rrl: RrlState,
    ) -> Value {
        self.snapshot_with(Some(logs), Some(acl), Some(rrl))
    }

    fn snapshot_with(
        &self,
        logs: Option<LogLevelState>,
        acl: Option<AclState>,
        rrl: Option<RrlState>,
    ) -> Value {
        let signals = self
            .probes
            .iter()
            .map(|(name, probe)| (name.clone(), probe()))
            .collect();
        serde_json::to_value(RuntimeSnapshot {
            signals,
            logs,
            acl,
            rrl,
        })
        .expect("runtime snapshot is serializable")
    }
}
