use chrono::{DateTime, Utc};
use std::sync::Arc;

use doggy_dns_basic::DoggyDnsConfig;

use crate::acl_control::AclAdmin;
use crate::explain_control::{ExplainAdmin, UnsupportedExplain};
use crate::reload_control::{ReloadAdmin, UnsupportedReload};
use crate::rrl_control::RrlAdmin;
use crate::{CacheAdmin, ConfigSnapshot, LogLevelAdmin, PluginSnapshot};

/// A single MCP call pins its plugin list, redacted file and query adapters
/// to the same version that the DNS listener can select.
#[derive(Clone)]
pub struct RuntimeTools {
    pub plugins: Vec<PluginSnapshot>,
    pub config: ConfigSnapshot,
    pub cache_control: Arc<dyn CacheAdmin>,
    pub explain_control: Arc<dyn ExplainAdmin>,
}

pub type CurrentTools = Arc<dyn Fn() -> Arc<RuntimeTools> + Send + Sync>;

#[derive(Clone)]
pub struct McpState {
    pub instance_id: String,
    pub host: String,
    pub pid: u32,
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub listen_addr: String,
    pub protocols: Vec<String>,
    pub current: CurrentTools,
    pub log_control: Arc<dyn LogLevelAdmin>,
    pub acl_control: Arc<dyn AclAdmin>,
    pub rrl_control: Arc<dyn RrlAdmin>,
    pub reload_control: Arc<dyn ReloadAdmin>,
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
        let tools = Arc::new(RuntimeTools {
            plugins,
            config: ConfigSnapshot::capture(config_content),
            cache_control,
            explain_control: Arc::new(UnsupportedExplain),
        });
        Self {
            instance_id: format!("{host}-{pid}"),
            host,
            pid,
            version,
            started_at,
            listen_addr,
            protocols,
            current: Arc::new(move || tools.clone()),
            log_control,
            acl_control,
            rrl_control,
            reload_control: Arc::new(UnsupportedReload),
        }
    }

    pub fn with_reload_control(mut self, reload_control: Arc<dyn ReloadAdmin>) -> Self {
        self.reload_control = reload_control;
        self
    }

    pub fn with_explain_control(mut self, explain_control: Arc<dyn ExplainAdmin>) -> Self {
        let current = self.current;
        self.current = Arc::new(move || {
            Arc::new(RuntimeTools {
                explain_control: explain_control.clone(),
                ..(*current()).clone()
            })
        });
        self
    }
}
