//! Node-side service control plane: one HTTP listener whose endpoints are
//! selected by configuration — the MCP introspection protocol at `/mcp`, with
//! runtime controls (`set_log_level`, `flush_cache`, `set_acl`, `set_rrl`), plus
//! unauthenticated `healthz`/`readyz` probes backed by live runtime signals.

pub mod acl_control;
mod admin;
pub mod cache_control;
pub mod explain_control;
pub mod live;
pub mod log_control;
pub mod redact;
pub mod reload_control;
pub mod rrl_control;
pub mod server;
pub mod state;
pub mod transport;

pub use acl_control::{AclAction, AclAdmin, AclAdminError, AclDefault, AclPolicy, AclState};
pub use admin::OverrideCancel;
pub use cache_control::{
    AnswerRecord, CacheAdmin, CacheAdminError, CacheFlushOutcome, DEFAULT_FLUSH_RECORD_TYPES,
    FlushStrategy, RefreshedName,
};
pub use explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    NacosOutcome, QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome,
    SqlOutcome, UnsupportedExplain, UnsupportedOutcome, XdpOutcome,
};
pub use log_control::{LogLevelAdmin, LogLevelAdminError, LogLevelState};
pub use reload_control::{
    LoadedFrom, PlannedChange, ReloadAdmin, ReloadAdminError, ReloadOutcome, ReloadStatus,
    UnsupportedReload,
};
pub use rrl_control::{RrlAdmin, RrlAdminError, RrlPolicy, RrlState};
pub use transport::{BIND_RETRY_INTERVAL, ControlPlaneHandle, start, start_retrying};

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use doggy_dns_basic::{PluginConfig, normalize_zone_name};

pub use doggy_dns_basic::ControlConfig;

/// Snapshot of a single plugin for the MCP `list_plugins` tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSnapshot {
    pub name: String,
    pub order: usize,
    pub kind: String,
    pub enabled: bool,
    pub details: serde_json::Value,
}

/// Redacted config for one published snapshot, or the error that prevented it.
#[derive(Debug, Clone)]
pub enum ConfigSnapshot {
    Redacted {
        content: String,
        redacted_keys: Vec<String>,
    },
    Error {
        code: &'static str,
        message: String,
    },
}

impl ConfigSnapshot {
    /// Redact raw TOML content once. Never touches the filesystem: the
    /// content comes from `doggy_dns_basic::load_config`. Parser errors can
    /// echo an offending line, so their message is sanitized before it is
    /// exposed through `get_config`.
    pub fn capture(raw: &str) -> Self {
        match redact::redact_toml(raw) {
            Ok((content, redacted_keys)) => Self::Redacted {
                content,
                redacted_keys,
            },
            Err(e) => {
                // `message()` omits the echoed source line, which can contain
                // values under arbitrary keys (for example custom headers).
                let detail = match &e {
                    redact::RedactError::ParseError(error) => error.message().to_string(),
                    redact::RedactError::SerializeError(_) => "invalid configuration".to_string(),
                };
                Self::Error {
                    code: "config_parse_error",
                    message: redact::sanitize_error_message(&format!(
                        "failed to parse config: {detail}"
                    )),
                }
            }
        }
    }
}

/// Build tool-ready snapshots from the configured plugin chain, preserving
/// evaluation order and applying per-kind display defaults.
pub fn snapshots_from(plugins: &[PluginConfig]) -> Vec<PluginSnapshot> {
    plugins
        .iter()
        .enumerate()
        .map(|(order, p)| PluginSnapshot::from_config(order, p))
        .collect()
}

/// Details object of a [`PluginSnapshot`], one struct per plugin kind.
///
/// The structs declare each kind's emitted keys and value types once; the
/// snapshot still stores the result as a `serde_json::Value` because the
/// `details` field is public and callers construct snapshots directly. That
/// round-trip also sorts the keys: `serde_json::Value`'s map is a `BTreeMap`
/// (no `preserve_order`), so `details` stays alphabetical, unlike the typed
/// envelopes that serialize in declaration order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NacosDetails<'a> {
    server_addr: Option<&'a str>,
    namespace: Option<&'a str>,
    group: Option<&'a str>,
    zones: Vec<String>,
    nameservers: Vec<String>,
    max_ttl: u32,
    authoritative: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NativeDetails {
    zones: Vec<String>,
    cache_size: u32,
    min_ttl: u32,
    max_ttl: u32,
    /// Whether this resolver's negative answer is final (default true).
    authoritative: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForwardDetails {
    zones: Vec<String>,
    upstream: Vec<String>,
    cache_size: u32,
    min_ttl: u32,
    max_ttl: u32,
    /// Whether upstream `NXDOMAIN`/`NODATA` is final.
    authoritative: bool,
}

/// The database URL is deliberately omitted: it can carry a password.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SqlDetails {
    zones: Vec<String>,
    metadata_refresh_interval_secs: u64,
    query_timeout_secs: u64,
    max_connections: u32,
    max_inflight_lookups: usize,
    cache_size: u32,
    max_cache_bytes: u64,
    max_stale_secs: u64,
    min_cache_ttl_secs: u64,
    negative_cache_ttl_secs: Option<u32>,
    /// The plugin-level default (`[[plugins]].authoritative`), used only for a
    /// configured zone whose metadata is not loaded. A loaded zone's mode is
    /// its own `zones.authoritative` column and is reported per zone in the
    /// live signal, not here.
    authoritative: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecursiveDetails {
    /// The IANA root hints path; `None` means the plugin carries no bootstrap.
    roots: Option<String>,
    zones: Vec<String>,
    /// DNS 0x20 anti-spoofing, on by default for this kind.
    case_randomization: bool,
    /// A dedicated recursion pool size; `None` shares the DNS runtime.
    worker_threads: Option<usize>,
    max_inflight_lookups: usize,
    cache_size: u32,
    min_ttl: u32,
    max_ttl: u32,
    /// Whether this resolver's negative answer is final (default true).
    authoritative: bool,
}

/// Untagged so `details` stays a plain object with exactly the kind's keys.
#[derive(Serialize)]
#[serde(untagged)]
enum PluginDetails<'a> {
    Nacos(NacosDetails<'a>),
    Native(NativeDetails),
    Forward(ForwardDetails),
    Sql(SqlDetails),
    Recursive(RecursiveDetails),
}

impl PluginSnapshot {
    pub fn from_config(order: usize, p: &PluginConfig) -> Self {
        let kind = p.kind().as_str().to_string();
        let zones = canonical_zones(p.zones());
        let details = match p {
            PluginConfig::Nacos(config) => PluginDetails::Nacos(NacosDetails {
                server_addr: config.server_addr.as_deref(),
                namespace: config.namespace.as_deref(),
                group: config.group.as_deref(),
                zones,
                nameservers: config.nameservers.clone(),
                max_ttl: config.ttl(),
                authoritative: config.authoritative,
            }),
            PluginConfig::Native(config) => PluginDetails::Native(NativeDetails {
                zones,
                cache_size: config.cache_size(),
                min_ttl: config.min_ttl(),
                max_ttl: config.max_ttl(),
                authoritative: config.authoritative,
            }),
            PluginConfig::Forward(config) => PluginDetails::Forward(ForwardDetails {
                zones,
                upstream: config.upstream.as_deref().unwrap_or(&[]).to_vec(),
                cache_size: config.cache_size(),
                min_ttl: config.min_ttl(),
                max_ttl: config.max_ttl(),
                authoritative: config.authoritative,
            }),
            PluginConfig::Sql(config) => {
                let tuning = config.tuning();
                PluginDetails::Sql(SqlDetails {
                    zones,
                    metadata_refresh_interval_secs: tuning.metadata_refresh_interval_secs,
                    query_timeout_secs: tuning.query_timeout_secs,
                    max_connections: tuning.max_connections,
                    max_inflight_lookups: tuning.max_inflight_lookups,
                    cache_size: tuning.cache_size,
                    max_cache_bytes: tuning.max_cache_bytes,
                    max_stale_secs: tuning.max_stale_secs,
                    min_cache_ttl_secs: tuning.min_cache_ttl_secs,
                    negative_cache_ttl_secs: tuning.negative_cache_ttl_secs,
                    authoritative: config.authoritative,
                })
            }
            PluginConfig::Recursive(config) => PluginDetails::Recursive(RecursiveDetails {
                roots: config.roots.clone(),
                zones,
                case_randomization: config.case_randomization(),
                worker_threads: config.worker_threads,
                max_inflight_lookups: config.max_inflight_lookups(),
                cache_size: config.cache_size(),
                min_ttl: config.min_ttl(),
                max_ttl: config.max_ttl(),
                authoritative: config.authoritative,
            }),
        };
        Self {
            order,
            name: p.name().to_string(),
            kind,
            enabled: p.enabled(),
            details: serde_json::to_value(details).expect("plugin details are serializable"),
        }
    }
}

/// Canonical lowercase FQDN spellings for the control-plane snapshot. A
/// disabled plugin is not validated, so an invalid entry is reported as the
/// operator wrote it rather than panicking the snapshot.
fn canonical_zones(zones: &[String]) -> Vec<String> {
    zones
        .iter()
        .map(|zone| normalize_zone_name(zone).unwrap_or_else(|_| zone.clone()))
        .collect()
}

/// Build an `McpState` from the individual parts.
/// Takes `pid` and `started_at` from the current process. `acl_control` is the
/// control-plane view of the query path's policy, so `set_acl` and the handler
/// enforce the same one.
#[allow(clippy::too_many_arguments)]
pub fn build_state(
    host: String,
    version: String,
    listen_addr: String,
    protocols: Vec<String>,
    current: state::CurrentTools,
    log_control: Arc<dyn LogLevelAdmin>,
    acl_control: Arc<dyn AclAdmin>,
    rrl_control: Arc<dyn RrlAdmin>,
) -> state::McpState {
    let pid = std::process::id();
    state::McpState {
        instance_id: format!("{host}-{pid}"),
        host,
        pid,
        version,
        started_at: chrono::Utc::now(),
        listen_addr,
        protocols,
        current,
        log_control,
        acl_control,
        rrl_control,
        reload_control: Arc::new(crate::reload_control::UnsupportedReload),
    }
}
