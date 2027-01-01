//! Configuration delivery through the public Nacos ConfigService API.
use crate::client::{NACOS_CLIENT_BUILD_TIMEOUT, build_with_timeout, client_props};
use doggy_dns_basic::NacosConfig;
use nacos_sdk::api::config::{
    ConfigChangeListener, ConfigResponse, ConfigService, ConfigServiceBuilder,
};
use std::sync::Arc;

/// Watches Nacos config service for changes and triggers a callback.
pub struct NacosConfigWatcher {
    config_service: ConfigService,
    data_id: String,
    group: String,
}

struct ConfigReloadListener<F: Fn(String) + Send + Sync + 'static> {
    callback: F,
}

impl<F: Fn(String) + Send + Sync + 'static> ConfigChangeListener for ConfigReloadListener<F> {
    fn notify(&self, config_resp: Arc<ConfigResponse>) {
        let content = config_resp.content().to_owned();
        tracing::info!(
            data_id = %config_resp.data_id(),
            "received config update from nacos"
        );
        (self.callback)(content);
    }
}

impl NacosConfigWatcher {
    pub async fn new(config: &NacosConfig) -> anyhow::Result<Self> {
        let auth = config.username.as_deref().zip(config.password.as_deref());
        let (props, auth_enabled) = client_props(&config.server_addr, &config.namespace, auth);
        let props = props.config_load_cache_at_start(true);
        let builder = ConfigServiceBuilder::new(props);
        let builder = if auth_enabled {
            builder.enable_auth_plugin_http()
        } else {
            builder
        };
        let config_service = build_with_timeout(
            NACOS_CLIENT_BUILD_TIMEOUT,
            "Nacos ConfigService build",
            builder.build(),
        )
        .await?;

        Ok(Self {
            config_service,
            data_id: config.data_id.clone(),
            group: config.group.clone(),
        })
    }

    /// Register a change listener. The SDK call is infallible for validated identifiers.
    pub async fn start_watching<F>(&self, callback: F) -> anyhow::Result<()>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let listener = ConfigReloadListener { callback };

        self.config_service
            .add_listener(&self.data_id, &self.group, Arc::new(listener))
            .await?;

        tracing::info!(
            data_id = %self.data_id,
            group = %self.group,
            "watching nacos config for changes"
        );

        Ok(())
    }

    /// Both startup and subscribed reads may return SDK snapshots.
    pub async fn get_current_config(&self) -> anyhow::Result<String> {
        let resp = self
            .config_service
            .get_config(&self.data_id, &self.group)
            .await?;
        Ok(resp.content().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_forwards_notification_to_callback() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = ConfigReloadListener {
            callback: {
                let seen = Arc::clone(&seen);
                move |content| seen.lock().expect("lock").push(content)
            },
        };
        listener.notify(Arc::new(ConfigResponse::new(
            "runtime", "DNS", "", "body", "text", "digest",
        )));
        assert_eq!(*seen.lock().expect("lock"), ["body"]);
    }
}
