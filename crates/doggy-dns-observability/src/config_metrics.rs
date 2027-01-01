//! Reload and configuration-source metrics.
//!
//! Only the low-cardinality result kind is an attribute; generation and LKG
//! state are gauges so their values never become label values.

use opentelemetry::KeyValue;
#[cfg(feature = "otlp")]
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::{Counter, Histogram};
use std::sync::{Arc, Mutex};

/// Live configuration gauge values read at scrape time.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConfigState {
    pub generation: u64,
    pub remote_available: Option<bool>,
    pub lkg_active: bool,
    pub lkg_age_secs: Option<f64>,
}

pub type ConfigStateSource = Arc<dyn Fn() -> ConfigState + Send + Sync>;

pub struct ConfigMetrics {
    reload: Counter<u64>,
    duration: Histogram<f64>,
    persist_failures: Counter<u64>,
    state: Arc<Mutex<ConfigState>>,
    source: Arc<Mutex<Option<ConfigStateSource>>>,
}

#[cfg(feature = "otlp")]
fn current_state(
    state: &Arc<Mutex<ConfigState>>,
    source: &Arc<Mutex<Option<ConfigStateSource>>>,
) -> ConfigState {
    let reader = source
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match reader {
        Some(reader) => reader(),
        None => *state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    }
}

impl ConfigMetrics {
    #[cfg(feature = "otlp")]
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

        let state = Arc::new(Mutex::new(ConfigState::default()));
        let source = Arc::new(Mutex::new(None));
        let generation_state = Arc::clone(&state);
        let generation_source = Arc::clone(&source);
        meter
            .u64_observable_gauge("dns.config.generation")
            .with_description("Current accepted configuration generation")
            .with_unit("1")
            .with_callback(move |observer| {
                let value = current_state(&generation_state, &generation_source).generation;
                observer.observe(value, &[]);
            })
            .build();
        let remote_state = Arc::clone(&state);
        let remote_source = Arc::clone(&source);
        meter
            .u64_observable_gauge("dns.config.remote.available")
            .with_description("Whether the last remote configuration read succeeded")
            .with_unit("1")
            .with_callback(move |observer| {
                let value = current_state(&remote_state, &remote_source).remote_available;
                if let Some(available) = value {
                    observer.observe(u64::from(available), &[]);
                }
            })
            .build();
        let lkg_state = Arc::clone(&state);
        let lkg_source = Arc::clone(&source);
        meter
            .u64_observable_gauge("dns.config.lkg.active")
            .with_description("Whether the running configuration came from LKG")
            .with_unit("1")
            .with_callback(move |observer| {
                let active = current_state(&lkg_state, &lkg_source).lkg_active;
                observer.observe(u64::from(active), &[]);
            })
            .build();
        let age_state = Arc::clone(&state);
        let age_source = Arc::clone(&source);
        meter
            .f64_observable_gauge("dns.config.lkg.age")
            .with_description("Age of the active last-known-good configuration in seconds")
            .with_unit("s")
            .with_callback(move |observer| {
                if let Some(age) = current_state(&age_state, &age_source).lkg_age_secs {
                    observer.observe(age, &[]);
                }
            })
            .build();

        Self {
            reload,
            duration,
            persist_failures,
            state,
            source,
        }
    }

    /// Install a live reader for the gauge callbacks. Without one the last
    /// pushed [`Self::update_state`] snapshot is served.
    pub fn set_state_source(&self, source: ConfigStateSource) {
        *self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(source);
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

    /// Update the fallback snapshot used before a live source is installed.
    /// Once [`set_state_source`](Self::set_state_source) runs, gauge callbacks
    /// read the live source directly, so later pushes are dropped.
    pub fn update_state(
        &self,
        generation: u64,
        remote_available: Option<bool>,
        lkg_active: bool,
        lkg_age_secs: Option<f64>,
    ) {
        if self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ConfigState {
            generation,
            remote_available,
            lkg_active,
            lkg_age_secs,
        };
    }
}

#[cfg(all(test, feature = "otlp"))]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use crate::test_util::{exported_metrics, metric_provider};
    use opentelemetry::KeyValue;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

    #[test]
    fn exports_reload_result_generation_and_lkg_state() {
        let (exporter, provider) = metric_provider();
        let meter = provider.meter("test");
        let metrics = ConfigMetrics::new(&meter);
        metrics.record_reload("applied", 2.5);
        metrics.record_persist_failures(2);
        metrics.update_state(7, Some(true), true, Some(42.0));
        provider.force_flush().expect("flush metrics");

        let exported = exported_metrics(&exporter);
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

    #[test]
    fn live_source_overrides_the_cached_gauge_state() {
        let (exporter, provider) = metric_provider();
        let meter = provider.meter("test");
        let metrics = ConfigMetrics::new(&meter);
        metrics.update_state(1, Some(false), false, None);
        metrics.set_state_source(Arc::new(|| ConfigState {
            generation: 9,
            remote_available: Some(true),
            lkg_active: true,
            lkg_age_secs: Some(12.5),
        }));
        metrics.update_state(2, Some(false), false, Some(99.0));
        provider.force_flush().expect("flush metrics");

        let exported = exported_metrics(&exporter);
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
        let AggregatedMetrics::U64(MetricData::Gauge(gauge)) =
            metric("dns.config.generation").data()
        else {
            panic!("generation must be a gauge");
        };
        assert_eq!(gauge.data_points().next().expect("point").value(), 9);
        let AggregatedMetrics::F64(MetricData::Gauge(gauge)) = metric("dns.config.lkg.age").data()
        else {
            panic!("lkg age must be a f64 gauge");
        };
        assert_eq!(gauge.data_points().next().expect("point").value(), 12.5);
    }

    #[test]
    fn lkg_age_is_observed_only_while_lkg_is_active() {
        let (exporter, provider) = metric_provider();
        let meter = provider.meter("test");
        let metrics = ConfigMetrics::new(&meter);
        metrics.update_state(3, Some(true), false, None);
        provider.force_flush().expect("flush metrics");

        let exported = exported_metrics(&exporter);
        let points: Vec<f64> = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .filter(|metric| metric.name() == "dns.config.lkg.age")
            .flat_map(|metric| match metric.data() {
                AggregatedMetrics::F64(MetricData::Gauge(gauge)) => gauge
                    .data_points()
                    .map(|point| point.value())
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert!(
            points.is_empty(),
            "an inactive LKG must not export an age point: {points:?}"
        );

        metrics.set_state_source(Arc::new(|| ConfigState {
            generation: 4,
            remote_available: Some(true),
            lkg_active: true,
            lkg_age_secs: Some(30.0),
        }));
        provider.force_flush().expect("flush metrics");
        let exported = exported_metrics(&exporter);
        let point = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "dns.config.lkg.age")
            .expect("active LKG exports an age gauge");
        let AggregatedMetrics::F64(MetricData::Gauge(gauge)) = point.data() else {
            panic!("lkg age must be a f64 gauge");
        };
        assert_eq!(gauge.data_points().next().expect("point").value(), 30.0);
    }
}
