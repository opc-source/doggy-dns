//! Lightweight doggy-dns configuration types.
//!
//! This crate holds every TOML config struct and validation rule, with no
//! transitive dependency on hickory, tokio, rustls, or the DNS runtime itself.
//! Consumers (observability, xdp, the control plane, tests) can depend on it
//! alone.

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
pub mod time;
pub mod validate;
pub mod view;
pub mod walk;
pub mod xdp;
pub mod zone;

use serde::Deserialize;

pub use acl::{AclAction, AclConfig, AclDecision, AclDefault, Cidr, CompiledAcl};
pub use control::{CONTROL_ENDPOINTS, ControlConfig};
pub use load::load_config;
pub use middleware::MiddlewareConfig;
pub use observability::{
    BasicAuthConfig, LogsConfig, MetricsConfig, MetricsTemporality, OTLP_SIGNAL_PATHS,
    ObservabilityBackend, ObservabilityConfig, ObservabilityProtocol, ProfilesConfig, TracesConfig,
    validate_otlp_base_url,
};
pub use plugin::{
    AnyPolicy, MINIMAL_ANY_TTL, NACOS_DEFAULT_GROUP, NACOS_DEFAULT_NAMESPACE,
    NACOS_DEFAULT_SERVER_ADDR, PLUGIN_DEFAULT_CACHE_SIZE, PLUGIN_DEFAULT_MAX_TTL,
    PLUGIN_DEFAULT_MIN_TTL, PLUGIN_DEFAULT_NACOS_TTL, PluginConfig, PluginKind,
    RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS, SQL_DEFAULT_MAX_CACHE_BYTES,
    SQL_DEFAULT_MAX_CONNECTIONS, SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS, SQL_DEFAULT_MAX_STALE_SECS,
    SQL_DEFAULT_METADATA_REFRESH_SECS, SQL_DEFAULT_MIN_CACHE_TTL_SECS,
    SQL_DEFAULT_QUERY_TIMEOUT_SECS, SqlTuning,
};
pub use remote::RemoteConfig;
pub use rrl::{CompiledRrl, MAX_RATE_PER_SECOND, RrlConfig};
pub use server::{HttpsConfig, ServerConfig, TlsConfig};
pub use validate::validate_config;
pub use view::{DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME, ViewCatalog, ViewConfig};
pub use xdp::{XdpAttachMode, XdpConfig, XdpRefreshMode};
pub use zone::normalize_zone_name;

#[derive(Debug, Clone, Deserialize)]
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
    #[serde(default)]
    pub remote_config: RemoteConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub xdp: XdpConfig,
    #[serde(default)]
    pub control: ControlConfig,
}
