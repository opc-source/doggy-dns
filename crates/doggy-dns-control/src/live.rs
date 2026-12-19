use crate::acl_control::AclState;
use crate::log_control::LogLevelState;
use crate::rrl_control::RrlState;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

type Probe = dyn Fn() -> Value + Send + Sync;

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

/// One loaded SQL zone's cache and refresh stats, as of the collector's last
/// tick. Neutral by design: the control plane renders whatever the binary hands
/// it and cannot depend on `doggy-dns-sql` to learn the shape.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SqlZoneSignal {
    pub origin: String,
    pub serial: u32,
    /// Whether this zone is an authoritative owner or an overlay, read from the
    /// zone's own `zones.authoritative` column.
    pub authoritative: bool,
    /// `lazy` or `snapshot`, from the zone's `zones.load_mode` column.
    pub mode: String,
    pub epoch: u64,
    /// Seconds since this zone's metadata was read successfully, or since its
    /// snapshot was built.
    pub metadata_age_secs: u64,
    /// Present only for a lazy zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lazy: Option<LazyZoneSignal>,
    /// Present only for a snapshot zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotZoneSignal>,
}

/// Cache and source counters of a lazy zone.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LazyZoneSignal {
    pub entries: usize,
    pub bytes: usize,
    pub retired_entries: usize,
    pub retired_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub stale_hits: u64,
    /// Stale answers served while the database was unavailable.
    pub outage_stale_hits: u64,
    /// Answers served from the generation retired by the latest serial move.
    pub retired_hits: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub rejected_stale: u64,
    /// Lookups refused because the zone's in-flight limit was reached.
    pub rejected_inflight: u64,
    /// Lookups currently holding an in-flight permit.
    pub in_flight: usize,
}

/// Footprint and build counters of an in-memory snapshot zone.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotZoneSignal {
    /// Records held in memory.
    pub records: usize,
    /// Estimated bytes held in memory.
    pub bytes: usize,
    /// Successful builds, startup included.
    pub builds: u64,
    /// Rebuild failures that kept the previous data.
    pub build_failures: u64,
    pub lookups: u64,
    pub lookup_failures: u64,
}

/// One SQL plugin's signal, from the collector's shared snapshot. Every loaded
/// zone is listed, sorted by origin; `configured > loaded` is how a zone that
/// never loaded stays visible, and `pollAgeSecs: null` means the
/// `data_version` poll has not answered yet. `/readyz` reports, it does not
/// judge.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SqlSignal {
    pub configured: usize,
    pub loaded: usize,
    /// Metadata refresh rounds that failed since the process started, including
    /// a round that failed only because a snapshot build did.
    pub refresh_failures: u64,
    /// Seconds since the `data_version` poll last answered; `null` when it
    /// never has.
    pub poll_age_secs: Option<u64>,
    /// Whether the refresh task currently considers the database unavailable.
    pub source_down: bool,
    pub zones: Vec<SqlZoneSignal>,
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
    signals: BTreeMap<String, Value>,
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

    /// Signal for one `sql` plugin: `{"zones": [...]}`.
    ///
    /// The caller passes the plugin's chain name (`sql[<name>]`), which is unique per plugin and deliberately
    /// not namespaced further.
    pub fn register_sql(
        &mut self,
        name: impl Into<String>,
        probe: impl Fn() -> SqlSignal + Send + Sync + 'static,
    ) {
        self.register(name, move || {
            serde_json::to_value(probe()).expect("sql signal is serializable")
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
