#[cfg(feature = "otlp")]
#[path = "otlp/mod.rs"]
mod backend;
#[cfg(not(feature = "otlp"))]
#[path = "stdout.rs"]
mod backend;
mod config_metrics;
mod exposure;
mod log_control;
mod metrics;
mod sql_metrics;
#[cfg(test)]
mod test_util;

use anyhow::Result;
use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_plugin::Middleware;
use std::sync::Arc;

pub use config_metrics::{ConfigMetrics, ConfigState, ConfigStateSource};
pub use exposure::detect_hostname;
pub use log_control::{LogLevelHandle, LogLevels};
pub use metrics::{DnsMetrics, XdpMetrics};
pub use sql_metrics::{SqlCounters, SqlGauges, SqlMetrics, SqlZoneMode, SqlZoneSample};

/// Holds the active telemetry backend. Drop (or call
/// [`Observability::shutdown`]) flushes pending telemetry.
pub struct Observability {
    backend: backend::Backend,
    log_level: LogLevelHandle,
}

impl Observability {
    /// Build the telemetry backend, install the tracing subscriber and return
    /// the guard. `log_format` comes from `observability.log_format`
    /// (`json` or anything else for plain text).
    pub fn init(config: &DoggyDnsConfig) -> Result<Self> {
        if config.observability.enabled
            && config.observability.profiles.enabled
            && !cfg!(feature = "profiles")
        {
            anyhow::bail!(
                "observability.profiles.enabled requires a binary built with the `profiles` cargo feature"
            );
        }
        let (backend, log_level) = backend::Backend::init(config)?;
        Ok(Self { backend, log_level })
    }

    pub fn log_level(&self) -> LogLevelHandle {
        self.log_level.clone()
    }

    pub fn metrics_middleware(&self) -> Option<Arc<dyn Middleware>> {
        self.backend.metrics_middleware()
    }

    pub fn xdp_metrics(&self) -> Option<Arc<XdpMetrics>> {
        self.backend.xdp_metrics()
    }

    pub fn config_metrics(&self) -> Option<Arc<ConfigMetrics>> {
        self.backend.config_metrics()
    }

    pub fn sql_metrics(&self) -> Option<Arc<SqlMetrics>> {
        self.backend.sql_metrics()
    }

    pub fn register_tokio_runtimes(&self, runtimes: &[(&tokio::runtime::Handle, &'static str)]) {
        self.backend.register_tokio_runtimes(runtimes);
    }

    pub fn spawn_profiles(&mut self) {
        self.backend.spawn_profiles();
    }

    pub fn force_flush(&self) -> Result<()> {
        self.backend.force_flush()
    }

    pub fn shutdown(&mut self) {
        self.backend.shutdown();
    }
}

impl Drop for Observability {
    fn drop(&mut self) {
        self.shutdown();
    }
}
