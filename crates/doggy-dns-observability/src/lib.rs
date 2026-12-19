mod auth;
mod config_metrics;
mod endpoint;
mod error_events;
mod exporter;
mod exposure;
mod log_control;
mod logs;
mod metrics;
mod profiles;
mod resource;
mod sampler;
mod sql_metrics;
#[cfg(test)]
mod test_util;
mod traces;

use anyhow::Result;
use doggy_dns_basic::{DoggyDnsConfig, ObservabilityBackend, ObservabilityConfig};
use doggy_dns_plugin::Middleware;
use opentelemetry::metrics::Meter;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{Level, metadata::Metadata};
use tracing_subscriber::filter::{EnvFilter, FilterFn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry, fmt};

pub use config_metrics::ConfigMetrics;
pub use exposure::detect_hostname;
pub use log_control::{LogLevelHandle, LogLevels};
pub use metrics::{DnsMetrics, XdpMetrics};
pub use sql_metrics::{SqlCounters, SqlGauges, SqlMetrics, SqlZoneMode, SqlZoneSample};

/// Holds the OTel providers and the profile task. Drop (or call
/// [`Observability::shutdown`]) flushes pending telemetry.
pub struct Observability {
    config: ObservabilityConfig,
    logger_provider: Option<SdkLoggerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    meter: Option<Meter>,
    tracer_provider: Option<SdkTracerProvider>,
    metrics: Option<Arc<DnsMetrics>>,
    xdp: Option<Arc<XdpMetrics>>,
    sql: Option<Arc<SqlMetrics>>,
    config_metrics: Option<Arc<ConfigMetrics>>,
    profile_exporter: Option<profiles::ProfileExporter>,
    profile_task: Option<JoinHandle<()>>,
    profile_stopper: Option<Arc<profiles::ProfileStopper>>,
    log_level: LogLevelHandle,
}

impl Observability {
    /// Build OTLP providers, install the tracing subscriber and return the
    /// telemetry guard. `log_format` comes from `observability.log_format`
    /// (`json` or anything else for plain text).
    pub fn init(config: &DoggyDnsConfig) -> Result<Self> {
        let exposure = exposure::node_attributes(&config.server, &config.control);
        let config = &config.observability;
        let mut observability = Self {
            config: config.clone(),
            logger_provider: None,
            meter_provider: None,
            meter: None,
            tracer_provider: None,
            metrics: None,
            xdp: None,
            sql: None,
            config_metrics: None,
            profile_exporter: None,
            profile_task: None,
            profile_stopper: None,
            log_level: LogLevelHandle::default(),
        };

        let mut resource = None;

        if config.enabled {
            let built_resource = resource::build_resource(config, &exposure);
            resource = Some(built_resource.clone());

            // Every signal sends the same headers, so resolve them once. A
            // config whose signals are all disabled never reaches an exporter
            // and so never validates them, as when each builder resolved its
            // own.
            //
            // This guard and the four `if config.*.enabled` blocks below must
            // stay in sync: adding a signal means a term here and a block there.
            let any_signal_enabled = config.logs.enabled
                || config.metrics.enabled
                || config.traces.enabled
                || config.profiles.enabled;
            let headers = if any_signal_enabled {
                auth::resolve_headers(config)?
            } else {
                HashMap::new()
            };

            if config.logs.enabled {
                let provider =
                    logs::build_logger_provider(config, built_resource.clone(), headers.clone())?;
                observability.logger_provider = Some(provider);
            }

            if config.metrics.enabled {
                let (provider, meter, metrics, xdp_metrics, sql_metrics, config_metrics) =
                    metrics::build_meter_provider(config, built_resource.clone(), headers.clone())?;
                observability.metrics = Some(Arc::new(metrics));
                observability.xdp = Some(Arc::new(xdp_metrics));
                observability.sql = Some(Arc::new(sql_metrics));
                observability.config_metrics = Some(Arc::new(config_metrics));
                observability.meter_provider = Some(provider);
                observability.meter = Some(meter);
            }

            if config.traces.enabled {
                let provider =
                    traces::build_tracer_provider(config, built_resource.clone(), headers.clone())?;
                observability.tracer_provider = Some(provider);
            }

            if config.profiles.enabled {
                observability.profile_exporter = Some(profiles::ProfileExporter::new(
                    config,
                    &built_resource,
                    headers,
                )?);
            }
        }

        observability.log_level = install_subscriber(
            config,
            config.log_format.as_deref(),
            observability.logger_provider.as_ref(),
            observability.tracer_provider.as_ref(),
        )?;

        if config.enabled {
            log_startup(config, resource.as_ref());
        }

        Ok(observability)
    }

    /// Handle for changing the log filters of the installed subscriber at runtime.
    pub fn log_level(&self) -> LogLevelHandle {
        self.log_level.clone()
    }

    /// Middleware that records DNS query metrics. `None` when OTLP metrics are disabled.
    pub fn metrics_middleware(&self) -> Option<Arc<dyn Middleware>> {
        self.metrics.clone().map(|metrics| metrics.middleware())
    }

    /// Recorder for kernel-side XDP counters. `None` when OTLP metrics are disabled.
    pub fn xdp_metrics(&self) -> Option<Arc<XdpMetrics>> {
        self.xdp.clone()
    }

    /// Recorder for SQL zone metrics. `None` when OTLP metrics are disabled.
    pub fn config_metrics(&self) -> Option<Arc<ConfigMetrics>> {
        self.config_metrics.clone()
    }

    pub fn sql_metrics(&self) -> Option<Arc<SqlMetrics>> {
        self.sql.clone()
    }

    /// Register Tokio runtime gauges for the given runtimes. No-op when OTLP metrics are disabled.
    pub fn register_tokio_runtimes(&self, runtimes: &[(&tokio::runtime::Handle, &'static str)]) {
        if let Some(meter) = &self.meter {
            metrics::register_tokio_runtimes(meter, runtimes);
        }
    }

    /// Start the background CPU profiler. Must be called from within a Tokio runtime.
    pub fn spawn_profiles(&mut self) {
        if self.profile_task.is_some() {
            return;
        }
        if let Some(exporter) = self.profile_exporter.take() {
            let stopper = profiles::ProfileStopper::new();
            self.profile_task = Some(exporter.spawn(Arc::clone(&stopper)));
            self.profile_stopper = Some(stopper);
        }
    }

    /// Flush all providers. Useful before shutdown and in tests.
    pub fn force_flush(&self) -> Result<()> {
        if let Some(provider) = &self.logger_provider {
            provider
                .force_flush()
                .map_err(|error| anyhow::anyhow!("failed to flush OTLP logs: {error}"))?;
        }
        if let Some(provider) = &self.meter_provider {
            provider
                .force_flush()
                .map_err(|error| anyhow::anyhow!("failed to flush OTLP metrics: {error}"))?;
        }
        if let Some(provider) = &self.tracer_provider {
            provider
                .force_flush()
                .map_err(|error| anyhow::anyhow!("failed to flush OTLP traces: {error}"))?;
        }
        Ok(())
    }

    /// Abort the profile task and shut down providers, flushing what can be flushed.
    pub fn shutdown(&mut self) {
        // Wake a blocking pprof collection thread before aborting the async task.
        if let Some(stopper) = self.profile_stopper.take() {
            stopper.stop();
        }
        if let Some(task) = self.profile_task.take() {
            task.abort();
        }

        let timeout = Duration::from_secs(self.config.timeout_secs.max(1));
        if let Some(provider) = self.logger_provider.take() {
            let _ = provider.shutdown_with_timeout(timeout);
        }
        if let Some(provider) = self.meter_provider.take() {
            let _ = provider.shutdown_with_timeout(timeout);
        }
        if let Some(provider) = self.tracer_provider.take() {
            let _ = provider.shutdown_with_timeout(timeout);
        }
    }
}

impl Drop for Observability {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn install_subscriber(
    config: &ObservabilityConfig,
    log_format: Option<&str>,
    logger_provider: Option<&SdkLoggerProvider>,
    tracer_provider: Option<&SdkTracerProvider>,
) -> Result<LogLevelHandle> {
    let stdout = config.logs.stdout;
    let json = stdout && log_format.is_some_and(|format| format.eq_ignore_ascii_case("json"));

    let stdout_inner: log_control::BoxedLayer<Registry> = if json {
        fmt::layer::<Registry>().json().boxed()
    } else {
        fmt::layer::<Registry>().boxed()
    };

    // Both outputs start from the same directives; the bridge carries the
    // SDK's own logs as exclusions on top.
    let directives = startup_directives(&config.logs.level);
    let otlp_inner: Option<log_control::BoxedLayer<log_control::WithStdout>> =
        logger_provider.map(|provider| OpenTelemetryTracingBridge::new(provider).boxed());

    let layers = log_control::build(stdout_inner, stdout, otlp_inner, &directives)?;

    let trace_layer = tracer_provider.map(|provider| {
        let tracer = provider.tracer(doggy_dns_plugin::APP_NAME);
        // Events are exported through the logs signal; the trace layer only
        // creates spans to avoid duplicating every log line as a span event.
        let filter = FilterFn::new(|metadata: &Metadata<'_>| {
            metadata.is_span() && *metadata.level() <= Level::INFO
        });
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_filter(filter)
    });

    // Only meaningful when traces are enabled; the layer creates a span for
    // every tracing::error! event.
    let error_layer = tracer_provider.map(|_| error_events::ErrorEventLayer);

    tracing_subscriber::registry()
        .with(layers.stdout)
        .with(layers.otlp)
        .with(trace_layer)
        .with(error_layer)
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to install tracing subscriber: {error}"))?;

    Ok(layers.handle)
}

/// The directives both log outputs start with: `RUST_LOG` when it parses to a
/// non-blank filter that does not name an OTel target, `logs.level` otherwise.
fn startup_directives(level: &str) -> String {
    std::env::var("RUST_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .filter(|value| !log_control::targets_otel(value))
        .filter(|value| EnvFilter::try_new(value).is_ok())
        .unwrap_or_else(|| level.to_string())
}

fn log_startup(config: &ObservabilityConfig, resource: Option<&opentelemetry_sdk::Resource>) {
    let service_name = resource
        .and_then(|resource| {
            resource
                .iter()
                .find(|(key, _)| key.as_str() == "service.name")
                .map(|(_, value)| value.to_string())
        })
        .unwrap_or_else(|| doggy_dns_plugin::APP_NAME.to_string());

    tracing::info!(
        backend = ?config.backend,
        service_name = %service_name,
        logs = config.logs.enabled,
        metrics = config.metrics.enabled,
        traces = config.traces.enabled,
        profiles = config.profiles.enabled,
        "OTLP observability enabled"
    );

    for (signal, enabled) in [
        (endpoint::Signal::Logs, config.logs.enabled),
        (endpoint::Signal::Metrics, config.metrics.enabled),
        (endpoint::Signal::Traces, config.traces.enabled),
        (endpoint::Signal::Profiles, config.profiles.enabled),
    ] {
        if enabled {
            match endpoint::resolve_signal_endpoint(config, signal) {
                Ok(url) => tracing::info!(
                    signal = signal.path_segment(),
                    endpoint = %url,
                    "OTLP signal configured"
                ),
                Err(error) => tracing::warn!(
                    signal = signal.path_segment(),
                    error = %error,
                    "OTLP signal endpoint is invalid"
                ),
            }
        }
    }

    if config.profiles.enabled && !config.backend.supports_profiles() {
        tracing::warn!(
            backend = ?config.backend,
            "the selected OTLP backend does not support profiles; profile exports will likely be dropped"
        );
    }
    if config.profiles.enabled && config.backend == ObservabilityBackend::OtelCollector {
        tracing::warn!(
            "OTel Collector profiles require --feature-gates=+service.profilesSupport and a profiles pipeline"
        );
    }
    if config.backend == ObservabilityBackend::OpenObserve && !has_authorization(config) {
        tracing::warn!(
            "OpenObserve usually requires basic_auth or an Authorization header; none is configured"
        );
    }
    if config.profiles.enabled && config.backend == ObservabilityBackend::OpenObserve {
        tracing::warn!(
            "OpenObserve profiles support is Alpha; verify your server version supports \
             /v1/profiles and that the Profiles UI shows data"
        );
    }

    for variable in [
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_PROFILES_PROTOCOL",
    ] {
        if let Ok(value) = std::env::var(variable)
            && !value.trim().is_empty()
            && !value.trim().eq_ignore_ascii_case("http/protobuf")
        {
            tracing::warn!(
                env = variable,
                value = %value,
                "doggy-dns only supports OTLP/HTTP protobuf; ignoring this protocol env var"
            );
        }
    }
}

fn has_authorization(config: &ObservabilityConfig) -> bool {
    config.basic_auth.is_some()
        || config
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
        || std::env::var("OTEL_EXPORTER_OTLP_HEADERS")
            .map(|headers| headers.to_ascii_lowercase().contains("authorization="))
            .unwrap_or(false)
}
