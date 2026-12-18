use chrono::{DateTime, Utc};
use std::sync::Arc;

use doggy_dns_basic::DoggyDnsConfig;

use crate::acl_control::AclAdmin;
use crate::explain_control::{ExplainAdmin, UnsupportedExplain};
use crate::rrl_control::RrlAdmin;
use crate::{CacheAdmin, ConfigSnapshot, LogLevelAdmin, PluginSnapshot};

/// Snapshot of a doggy-dns instance's startup state, plus the live log-filter
/// control the `set_log_level` tool operates on, the cache purge the
/// `flush_cache` tool calls, the runtime ACL/RRL policies the `set_acl`
/// and `set_rrl` tools replace, and the read-only diagnosis the
/// `explain_query` tool runs.
#[derive(Clone)]
pub struct McpState {
    pub instance_id: String,
    pub host: String,
    pub pid: u32,
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub listen_addr: String,
    pub protocols: Vec<String>,
    pub plugins: Vec<PluginSnapshot>,
    pub config: ConfigSnapshot,
    pub log_control: Arc<dyn LogLevelAdmin>,
    pub cache_control: Arc<dyn CacheAdmin>,
    pub acl_control: Arc<dyn AclAdmin>,
    pub rrl_control: Arc<dyn RrlAdmin>,
    pub explain_control: Arc<dyn ExplainAdmin>,
}

impl McpState {
    /// Protocols the server exposes for this config (udp/tcp are always on).
    pub fn enabled_protocols(config: &DoggyDnsConfig) -> Vec<String> {
        let mut protos = vec!["udp".to_string(), "tcp".to_string()];
        if config.server.tls.as_ref().is_some_and(|t| t.enabled) {
            protos.push("dot".to_string());
        }
        if config.server.https.as_ref().is_some_and(|h| h.enabled) {
            protos.push("doh".to_string());
        }
        protos
    }

    /// Build a state from the individual parts. `acl_control` is the
    /// control-plane view of the query path's policy, so `set_acl` and the
    /// handler enforce the same one; test fixtures pass a fake.
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        host: String,
        pid: u32,
        version: String,
        started_at: DateTime<Utc>,
        listen_addr: String,
        protocols: Vec<String>,
        plugins: Vec<PluginSnapshot>,
        config_content: &str,
        log_control: Arc<dyn LogLevelAdmin>,
        cache_control: Arc<dyn CacheAdmin>,
        acl_control: Arc<dyn AclAdmin>,
        rrl_control: Arc<dyn RrlAdmin>,
    ) -> Self {
        let instance_id = format!("{host}-{pid}");
        let config = ConfigSnapshot::capture(config_content);
        Self {
            instance_id,
            host,
            pid,
            version,
            started_at,
            listen_addr,
            protocols,
            plugins,
            config,
            log_control,
            cache_control,
            acl_control,
            rrl_control,
            explain_control: Arc::new(UnsupportedExplain),
        }
    }

    pub fn with_explain_control(mut self, explain_control: Arc<dyn ExplainAdmin>) -> Self {
        self.explain_control = explain_control;
        self
    }
}
