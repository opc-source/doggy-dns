mod auth;
mod endpoint;
mod error_events;
#[cfg(feature = "profiles")]
mod profiles;
mod resource;
mod sampler;

use crate::config_metrics::ConfigMetrics;
use crate::log_control::{self, LogLevelHandle, startup_directives, stdout_layer};
use crate::metrics::{DnsMetrics, XdpMetrics};
use crate::sql_metrics::SqlMetrics;
use anyhow::{Context, Result};
use doggy_dns_basic::{
    DoggyDnsConfig, MetricsTemporality, ObservabilityBackend, ObservabilityConfig,
};
use doggy_dns_plugin::Middleware;
use opentelemetry::metrics::{Meter, MeterProvider as _};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, Protocol, SpanExporter, WithExportConfig, WithHttpConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "profiles")]
use tokio::task::JoinHandle;
use tracing::{Level, metadata::Metadata};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::FilterFn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub(super) struct Backend {
    timeout: Duration,
    logger_provider: Option<SdkLoggerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    meter: Option<Meter>,
    tracer_provider: Option<SdkTracerProvider>,
    metrics: Option<Arc<DnsMetrics>>,
    xdp: Option<Arc<XdpMetrics>>,
    sql: Option<Arc<SqlMetrics>>,
    config_metrics: Option<Arc<ConfigMetrics>>,
    #[cfg(feature = "profiles")]
    profile_exporter: Option<profiles::ProfileExporter>,
    #[cfg(feature = "profiles")]
    profile_task: Option<JoinHandle<()>>,
    #[cfg(feature = "profiles")]
    profile_stopper: Option<Arc<profiles::ProfileStopper>>,
}

impl Backend {
    pub(super) fn init(root: &DoggyDnsConfig) -> Result<(Self, LogLevelHandle)> {
        let config = &root.observability;
        let mut backend = Self {
            timeout: Duration::from_secs(config.timeout_secs.max(1)),
            logger_provider: None,
            meter_provider: None,
            meter: None,
            tracer_provider: None,
            metrics: None,
            xdp: None,
            sql: None,
            config_metrics: None,
            #[cfg(feature = "profiles")]
            profile_exporter: None,
            #[cfg(feature = "profiles")]
            profile_task: None,
            #[cfg(feature = "profiles")]
            profile_stopper: None,
        };
        let mut resource = None;
        if config.enabled {
            let exposure = crate::exposure::node_attributes(&root.server, &root.control);
            let built_resource = resource::build_resource(config, &exposure);
            resource = Some(built_resource.clone());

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
                backend.logger_provider = Some(build_logger_provider(
                    config,
                    built_resource.clone(),
                    headers.clone(),
                )?);
            }
            if config.metrics.enabled {
                let (provider, meter, metrics, xdp_metrics, sql_metrics, config_metrics) =
                    build_meter_provider(config, built_resource.clone(), headers.clone())?;
                backend.metrics = Some(Arc::new(metrics));
                backend.xdp = Some(Arc::new(xdp_metrics));
                backend.sql = Some(Arc::new(sql_metrics));
                backend.config_metrics = Some(Arc::new(config_metrics));
                backend.meter_provider = Some(provider);
                backend.meter = Some(meter);
            }
            if config.traces.enabled {
                backend.tracer_provider = Some(build_tracer_provider(
                    config,
                    built_resource.clone(),
                    headers.clone(),
                )?);
            }
            #[cfg(feature = "profiles")]
            if config.profiles.enabled {
                backend.profile_exporter = Some(profiles::ProfileExporter::new(
                    config,
                    &built_resource,
                    headers,
                )?);
            }
        }
        let log_level = install_subscriber(
            config,
            config.log_format.as_deref(),
            backend.logger_provider.as_ref(),
            backend.tracer_provider.as_ref(),
        )?;
        if config.enabled {
            log_startup(config, resource.as_ref());
        }
        Ok((backend, log_level))
    }

    pub(super) fn metrics_middleware(&self) -> Option<Arc<dyn Middleware>> {
        self.metrics.clone().map(|metrics| metrics.middleware())
    }

    pub(super) fn xdp_metrics(&self) -> Option<Arc<XdpMetrics>> {
        self.xdp.clone()
    }

    pub(super) fn config_metrics(&self) -> Option<Arc<ConfigMetrics>> {
        self.config_metrics.clone()
    }

    pub(super) fn sql_metrics(&self) -> Option<Arc<SqlMetrics>> {
        self.sql.clone()
    }

    pub(super) fn register_tokio_runtimes(
        &self,
        runtimes: &[(&tokio::runtime::Handle, &'static str)],
    ) {
        if let Some(meter) = &self.meter {
            crate::metrics::register_tokio_runtimes(meter, runtimes);
        }
    }

    pub(super) fn spawn_profiles(&mut self) {
        #[cfg(feature = "profiles")]
        if self.profile_task.is_none()
            && let Some(exporter) = self.profile_exporter.take()
        {
            let stopper = profiles::ProfileStopper::new();
            self.profile_task = Some(exporter.spawn(Arc::clone(&stopper)));
            self.profile_stopper = Some(stopper);
        }
    }

    pub(super) fn force_flush(&self) -> Result<()> {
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

    pub(super) fn shutdown(&mut self) {
        #[cfg(feature = "profiles")]
        if let Some(stopper) = self.profile_stopper.take() {
            stopper.stop();
        }
        #[cfg(feature = "profiles")]
        if let Some(task) = self.profile_task.take() {
            task.abort();
        }
        if let Some(provider) = self.logger_provider.take() {
            let _ = provider.shutdown_with_timeout(self.timeout);
        }
        if let Some(provider) = self.meter_provider.take() {
            let _ = provider.shutdown_with_timeout(self.timeout);
        }
        if let Some(provider) = self.tracer_provider.take() {
            let _ = provider.shutdown_with_timeout(self.timeout);
        }
    }
}

/// Apply the OTLP/HTTP settings every signal shares: protobuf encoding, the
/// signal's own endpoint, the once-resolved headers and the export timeout.
fn configured_http<B: WithExportConfig + WithHttpConfig>(
    builder: B,
    endpoint: String,
    headers: HashMap<String, String>,
    timeout_secs: u64,
) -> B {
    builder
        .with_protocol(Protocol::HttpBinary)
        .with_endpoint(endpoint)
        .with_headers(headers)
        .with_timeout(Duration::from_secs(timeout_secs))
}

fn build_logger_provider(
    config: &ObservabilityConfig,
    resource: Resource,
    headers: HashMap<String, String>,
) -> Result<SdkLoggerProvider> {
    let endpoint = endpoint::resolve_signal_endpoint(config, endpoint::Signal::Logs)?;

    let exporter = configured_http(
        LogExporter::builder().with_http(),
        endpoint,
        headers,
        config.timeout_secs,
    )
    .build()
    .context("failed to build OTLP log exporter")?;

    Ok(SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build())
}

fn build_tracer_provider(
    config: &ObservabilityConfig,
    resource: Resource,
    headers: HashMap<String, String>,
) -> Result<SdkTracerProvider> {
    let endpoint = endpoint::resolve_signal_endpoint(config, endpoint::Signal::Traces)?;

    let exporter = configured_http(
        SpanExporter::builder().with_http(),
        endpoint,
        headers,
        config.timeout_secs,
    )
    .build()
    .context("failed to build OTLP span exporter")?;

    let batch_config = BatchConfigBuilder::default()
        .with_max_queue_size(config.traces.max_queue_size)
        .with_max_export_batch_size(config.traces.max_export_batch_size)
        .with_scheduled_delay(Duration::from_millis(config.traces.scheduled_delay_ms))
        .build();

    let processor = BatchSpanProcessor::builder(exporter)
        .with_batch_config(batch_config)
        .build();

    // Normal traffic uses the configured ratio; every tracing::error! event
    // gets a forced-sampled `dns.error` child span.
    let sampler = sampler::ErrorBiasedSampler::new(config.traces.sample_ratio);

    Ok(SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_resource(resource)
        .with_sampler(sampler)
        .build())
}

fn install_subscriber(
    config: &ObservabilityConfig,
    log_format: Option<&str>,
    logger_provider: Option<&SdkLoggerProvider>,
    tracer_provider: Option<&SdkTracerProvider>,
) -> Result<LogLevelHandle> {
    let (stdout_inner, stdout) = stdout_layer(config, log_format);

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
    let error_layer = tracer_provider.map(|_| error_events::ErrorEventLayer::default());

    tracing_subscriber::registry()
        .with(layers.stdout)
        .with(layers.otlp)
        .with(trace_layer)
        .with(error_layer)
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to install tracing subscriber: {error}"))?;

    Ok(layers.handle)
}

pub(crate) fn build_meter_provider(
    config: &ObservabilityConfig,
    resource: Resource,
    headers: HashMap<String, String>,
) -> Result<(
    SdkMeterProvider,
    Meter,
    DnsMetrics,
    XdpMetrics,
    SqlMetrics,
    ConfigMetrics,
)> {
    let endpoint = endpoint::resolve_signal_endpoint(config, endpoint::Signal::Metrics)?;
    let temporality = match config.metrics.temporality {
        MetricsTemporality::Cumulative => Temporality::Cumulative,
        MetricsTemporality::Delta => Temporality::Delta,
    };

    let exporter = configured_http(
        MetricExporter::builder().with_http(),
        endpoint,
        headers,
        config.timeout_secs,
    )
    .with_temporality(temporality)
    .build()
    .context("failed to build OTLP metric exporter")?;

    let reader = PeriodicReader::builder(exporter)
        .with_interval(Duration::from_secs(config.metrics.interval_secs))
        .build();

    let provider = SdkMeterProvider::builder()
        .with_reader(reader)
        .with_resource(resource)
        .build();

    let meter = provider.meter(doggy_dns_plugin::APP_NAME);
    let metrics = DnsMetrics::new(&meter);
    let xdp_metrics = XdpMetrics::new(&meter);
    let sql_metrics = SqlMetrics::new(&meter);
    let config_metrics = ConfigMetrics::new(&meter);
    Ok((
        provider,
        meter,
        metrics,
        xdp_metrics,
        sql_metrics,
        config_metrics,
    ))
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
