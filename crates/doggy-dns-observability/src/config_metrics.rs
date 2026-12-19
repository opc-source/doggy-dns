//! Reload and configuration-source metrics.
//!
//! Only the low-cardinality result kind is an attribute; generation and LKG
//! state are gauges so their values never become label values.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct MetricState {
    generation: u64,
    remote_available: Option<bool>,
    lkg_active: bool,
    lkg_age_secs: Option<f64>,
}

pub struct ConfigMetrics {
    reload: Counter<u64>,
    duration: Histogram<f64>,
    persist_failures: Counter<u64>,
    state: Arc<Mutex<MetricState>>,
}

impl ConfigMetrics {
    pub(crate) fn new(meter: &Meter) -> Self {
        let reload = meter
            .u64_counter("dns.config.reload")
            .with_description("Configuration reload or dry-run outcomes")
            .with_unit("1")
            .build();
        let duration = meter
            .f64_histogram("dns.config.reload.duration")
            .with_description("Configuration reload duration")
            .with_unit("ms")
            .with_boundaries(vec![
                0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0,
            ])
            .build();
        let persist_failures = meter
            .u64_counter("dns.config.lkg.persist_failures")
            .with_description("Failed last-known-good configuration writes")
            .with_unit("1")
            .build();

        let state = Arc::new(Mutex::new(MetricState::default()));
        let generation_state = Arc::clone(&state);
        meter
            .u64_observable_gauge("dns.config.generation")
            .with_description("Current accepted configuration generation")
            .with_unit("1")
            .with_callback(move |observer| {
                let value = generation_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .generation;
                observer.observe(value, &[]);
            })
            .build();
        let remote_state = Arc::clone(&state);
        meter
            .u64_observable_gauge("dns.config.remote.available")
            .with_description("Whether the last remote configuration read succeeded")
            .with_unit("1")
            .with_callback(move |observer| {
                let value = remote_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remote_available;
                if let Some(available) = value {
                    observer.observe(u64::from(available), &[]);
                }
            })
            .build();
        let lkg_state = Arc::clone(&state);
        meter
            .u64_observable_gauge("dns.config.lkg.active")
            .with_description("Whether the running configuration came from LKG")
            .with_unit("1")
            .with_callback(move |observer| {
                let active = lkg_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .lkg_active;
                observer.observe(u64::from(active), &[]);
            })
            .build();
        let age_state = Arc::clone(&state);
        meter
            .f64_observable_gauge("dns.config.lkg.age")
            .with_description("Age of the active last-known-good configuration in seconds")
            .with_unit("s")
            .with_callback(move |observer| {
                let age = age_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .lkg_age_secs
                    .unwrap_or(0.0);
                observer.observe(age, &[]);
            })
            .build();

        Self {
            reload,
            duration,
            persist_failures,
            state,
        }
    }

    pub fn record_reload(&self, result: &'static str, duration_ms: f64) {
        self.reload
            .add(1, &[KeyValue::new("dns.config.result", result)]);
        self.duration.record(duration_ms, &[]);
    }

    pub fn record_persist_failures(&self, delta: u64) {
        if delta > 0 {
            self.persist_failures.add(delta, &[]);
        }
    }

    pub fn update_state(
        &self,
        generation: u64,
        remote_available: Option<bool>,
        lkg_active: bool,
        lkg_age_secs: Option<f64>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = generation;
        state.remote_available = remote_available;
        state.lkg_active = lkg_active;
        state.lkg_age_secs = lkg_age_secs;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use opentelemetry::KeyValue;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::PeriodicReader;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

    #[test]
    fn exports_reload_result_generation_and_lkg_state() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = provider.meter("test");
        let metrics = ConfigMetrics::new(&meter);
        metrics.record_reload("applied", 2.5);
        metrics.record_persist_failures(2);
        metrics.update_state(7, Some(true), true, Some(42.0));
        provider.force_flush().expect("flush metrics");

        let exported = exporter.get_finished_metrics().expect("metrics exported");
        let metrics: Vec<_> = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .collect();
        let metric = |name: &str| {
            metrics
                .iter()
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("{name} must be exported"))
        };
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric("dns.config.reload").data()
        else {
            panic!("reload must be a u64 sum");
        };
        let point = sum.data_points().next().expect("one reload point");
        assert_eq!(point.value(), 1);
        assert_eq!(
            point
                .attributes()
                .find(|kv| kv.key == KeyValue::new("dns.config.result", "applied").key)
                .map(|kv| kv.value.as_str()),
            Some("applied".into())
        );
        let AggregatedMetrics::U64(MetricData::Gauge(gauge)) =
            metric("dns.config.generation").data()
        else {
            panic!("generation must be a gauge");
        };
        assert_eq!(gauge.data_points().next().expect("point").value(), 7);
        let AggregatedMetrics::U64(MetricData::Sum(sum)) =
            metric("dns.config.lkg.persist_failures").data()
        else {
            panic!("persist failures must be a counter");
        };
        assert_eq!(sum.data_points().next().expect("point").value(), 2);
    }
}
