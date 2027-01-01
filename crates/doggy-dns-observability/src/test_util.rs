//! Test-only helpers shared by this crate's inline test modules.

use std::collections::HashMap;

pub(crate) fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

#[cfg(feature = "otlp")]
use opentelemetry_sdk::metrics::data::ResourceMetrics;
#[cfg(feature = "otlp")]
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

#[cfg(feature = "otlp")]
pub(crate) fn metric_provider() -> (InMemoryMetricExporter, SdkMeterProvider) {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    (exporter, provider)
}

#[cfg(feature = "otlp")]
pub(crate) fn exported_metrics(exporter: &InMemoryMetricExporter) -> Vec<ResourceMetrics> {
    exporter
        .get_finished_metrics()
        .expect("metrics should be exported")
}
