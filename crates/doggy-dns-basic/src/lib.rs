//! Lightweight doggy-dns configuration types and compiled policies.
//!
//! This crate holds every TOML config struct and validation rule, plus the
//! dependency-free compiled policy matchers (ACL, RRL, views) and the shared
//! `ViewPolicy` swap handle. It has no dependency on hickory, tokio, rustls or
//! the DNS runtime itself, so consumers (observability, xdp, sql, the control
//! plane, tests) can depend on it alone.

pub mod acl;
pub mod control;
pub mod env;
pub mod load;
pub mod middleware;
pub mod net;
pub mod observability;
pub mod plugin;
pub mod remote;
pub mod rrl;
pub mod server;
pub mod sql;
pub mod time;
pub mod validate;
pub mod view;
pub mod walk;
pub mod xdp;
pub mod zone;

use serde::Deserialize;

pub use acl::{AclAction, AclConfig, AclDecision, AclDefault, Cidr, CompiledAcl};
pub use control::{CONTROL_ENDPOINTS, ControlConfig};
pub use load::{
    Bootstrap, LoadedConfig, SourceChangeRequiresRestart, StartupFile, load_config, read_startup,
};
pub use middleware::MiddlewareConfig;
pub use observability::{
    BasicAuthConfig, LogsConfig, MetricsConfig, MetricsTemporality, OTLP_SIGNAL_PATHS,
    ObservabilityBackend, ObservabilityConfig, ProfilesConfig, TracesConfig,
    validate_otlp_base_url,
};
pub use plugin::{
    AnyPolicy, ForwardPluginConfig, MINIMAL_ANY_TTL, NacosPluginConfig, NativePluginConfig,
    PLUGIN_DEFAULT_CACHE_SIZE, PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS, PLUGIN_DEFAULT_MAX_TTL,
    PLUGIN_DEFAULT_MIN_TTL, PLUGIN_DEFAULT_NACOS_TTL, PluginConfig, PluginKind,
    RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS, RecursivePluginConfig, SQL_DEFAULT_MAX_CACHE_BYTES,
    SQL_DEFAULT_MAX_CONNECTIONS, SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS, SQL_DEFAULT_MAX_STALE_SECS,
    SQL_DEFAULT_METADATA_REFRESH_SECS, SQL_DEFAULT_MIN_CACHE_TTL_SECS,
    SQL_DEFAULT_QUERY_TIMEOUT_SECS, SqlPluginConfig, SqlTuning,
};
pub use remote::{NacosConfig, Source, SourceConfig};
pub use rrl::{CompiledRrl, MAX_RATE_PER_SECOND, MAX_TABLE_SIZE, RrlConfig};
pub use server::{HttpsConfig, ResponseConfig, ServerConfig, TlsConfig};
pub use sql::{SqlBackendKind, classify_sql_url};
pub use validate::validate_config;
pub use view::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME, ViewCatalog, ViewConfig, ViewPolicy};
pub use xdp::{XdpAttachMode, XdpConfig, XdpHookMode, XdpRefreshMode};
pub use zone::normalize_zone_name;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DoggyDnsConfig {
    pub server: ServerConfig,
    #[serde(default)]
    pub acl: AclConfig,
    #[serde(default)]
    pub rrl: RrlConfig,
    #[serde(default)]
    pub middleware: MiddlewareConfig,
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    #[serde(default)]
    pub views: Vec<ViewConfig>,
    #[serde(default, rename = "config")]
    pub delivery: SourceConfig,
    #[serde(default)]
    pub response: ResponseConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub xdp: XdpConfig,
    #[serde(default)]
    pub control: ControlConfig,
}
