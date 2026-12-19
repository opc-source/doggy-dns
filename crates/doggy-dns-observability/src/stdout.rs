use crate::config_metrics::ConfigMetrics;
use crate::log_control::{self, LogLevelHandle, startup_directives, stdout_layer};
use crate::metrics::XdpMetrics;
use crate::sql_metrics::SqlMetrics;
use anyhow::Result;
use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_plugin::Middleware;
use std::sync::Arc;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub(super) struct Backend;

impl Backend {
    pub(super) fn init(root: &DoggyDnsConfig) -> Result<(Self, LogLevelHandle)> {
        let config = &root.observability;
        if config.enabled {
            anyhow::bail!(
                "observability.enabled requires a binary built with the `otlp` cargo feature"
            );
        }
        let (stdout_inner, stdout) = stdout_layer(config, config.log_format.as_deref());
        let directives = startup_directives(&config.logs.level);
        let layers = log_control::build(stdout_inner, stdout, None, &directives)?;
        tracing_subscriber::registry()
            .with(layers.stdout)
            .with(layers.otlp)
            .try_init()
            .map_err(|error| anyhow::anyhow!("failed to install tracing subscriber: {error}"))?;
        Ok((Self, layers.handle))
    }

    pub(super) fn metrics_middleware(&self) -> Option<Arc<dyn Middleware>> {
        None
    }

    pub(super) fn xdp_metrics(&self) -> Option<Arc<XdpMetrics>> {
        None
    }

    pub(super) fn sql_metrics(&self) -> Option<Arc<SqlMetrics>> {
        None
    }

    pub(super) fn config_metrics(&self) -> Option<Arc<ConfigMetrics>> {
        None
    }

    pub(super) fn register_tokio_runtimes(
        &self,
        _runtimes: &[(&tokio::runtime::Handle, &'static str)],
    ) {
    }

    pub(super) fn spawn_profiles(&mut self) {}

    pub(super) fn force_flush(&self) -> Result<()> {
        Ok(())
    }

    pub(super) fn shutdown(&mut self) {}
}
