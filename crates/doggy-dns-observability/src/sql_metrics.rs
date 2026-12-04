//! Metrics for `kind = "sql"` zones.
//!
//! The collector samples each plugin once per export interval and records here.
//! Per-zone series carry `dns.zone`; with per-zone output off the collector sums
//! the zones and passes `None`, so the same instruments serve both shapes.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Meter};
use std::collections::HashMap;
use std::sync::Mutex;

/// Cumulative counters read from one zone (or summed across a plugin's zones).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqlCounters {
    pub hits: u64,
    pub misses: u64,
    pub stale_hits: u64,
    pub outage_stale_hits: u64,
    pub retired_hits: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub rejected_stale: u64,
    pub rejected_inflight: u64,
}

/// Current values read from one zone (or summed/maxed across a plugin's zones).
/// `metadata_age_secs` is `None` for a plugin with no loaded zone, so a
/// dashboard does not read "0 seconds" as fresh.
#[derive(Clone, Copy, Debug, Default)]
pub struct SqlGauges {
    pub entries: u64,
    pub bytes: u64,
    pub retired_entries: u64,
    pub retired_bytes: u64,
    pub in_flight: u64,
    pub metadata_age_secs: Option<f64>,
}

/// One zone's totals for one sample.
pub struct SqlZoneSample {
    pub zone: String,
    pub counters: SqlCounters,
    pub gauges: SqlGauges,
}

/// Instruments plus the last totals, so a cumulative value becomes the
/// increment an OTel counter expects. A total that goes backwards means the
/// zone handler was rebuilt (a decommissioned zone came back): the new total is
/// that interval's increment, so the restarted counter does not stall.
pub struct SqlMetrics {
    zones: Gauge<u64>,
    entries: Gauge<u64>,
    cache_bytes: Gauge<u64>,
    retired_entries: Gauge<u64>,
    retired_bytes: Gauge<u64>,
    source_down: Gauge<u64>,
    in_flight: Gauge<u64>,
    metadata_age: Gauge<f64>,
    poll_age: Gauge<f64>,
    hits: Counter<u64>,
    misses: Counter<u64>,
    stale_hits: Counter<u64>,
    outage_stale_hits: Counter<u64>,
    retired_hits: Counter<u64>,
    refreshes: Counter<u64>,
    failures: Counter<u64>,
    rejected_stale: Counter<u64>,
    rejected_inflight: Counter<u64>,
    refresh_failures: Counter<u64>,
    previous: Mutex<HashMap<String, SqlCounters>>,
    previous_refresh: Mutex<HashMap<String, u64>>,
}

impl SqlMetrics {
    pub(crate) fn new(meter: &Meter) -> Self {
        let gauge = |name: &'static str, description: &'static str, unit: &'static str| {
            meter
                .u64_gauge(name)
                .with_description(description)
                .with_unit(unit)
                .build()
        };
        let counter = |name: &'static str, description: &'static str| {
            meter
                .u64_counter(name)
                .with_description(description)
                .with_unit("1")
                .build()
        };

        Self {
            zones: gauge("sql.zones", "Configured SQL zones by load state", "1"),
            entries: gauge("sql.cache.entries", "Cached entries per SQL zone", "1"),
            cache_bytes: gauge("sql.cache.bytes", "Cache size per SQL zone", "By"),
            retired_entries: gauge(
                "sql.cache.retired_entries",
                "Entries kept in the retired SQL zone generation",
                "1",
            ),
            retired_bytes: gauge(
                "sql.cache.retired_bytes",
                "Bytes kept in the retired SQL zone generation",
                "By",
            ),
            source_down: gauge(
                "sql.source.down",
                "Whether the SQL source is currently considered unavailable",
                "1",
            ),
            in_flight: gauge(
                "sql.in_flight",
                "SQL lookups holding an in-flight permit",
                "1",
            ),
            metadata_age: meter
                .f64_gauge("sql.metadata.age")
                .with_description("Seconds since the zone's metadata was read")
                .with_unit("s")
                .build(),
            poll_age: meter
                .f64_gauge("sql.poll.age")
                .with_description("Seconds since the data_version poll last answered")
                .with_unit("s")
                .build(),
            hits: counter("sql.cache.hits", "SQL zone cache hits"),
            misses: counter("sql.cache.misses", "SQL zone cache misses"),
            stale_hits: counter(
                "sql.cache.stale_hits",
                "SQL answers served from a stale entry",
            ),
            outage_stale_hits: counter(
                "sql.cache.outage_stale_hits",
                "SQL answers served while the source was unavailable",
            ),
            retired_hits: counter(
                "sql.cache.retired_hits",
                "SQL answers served from the retired generation",
            ),
            refreshes: counter("sql.refreshes", "Successful background cache refreshes"),
            failures: counter("sql.lookups.failures", "Failed SQL source lookups"),
            rejected_stale: counter(
                "sql.lookups.rejected_stale",
                "Lookups refused because the stale entry was too old",
            ),
            rejected_inflight: counter(
                "sql.lookups.rejected_inflight",
                "Lookups refused because the in-flight limit was reached",
            ),
            refresh_failures: counter(
                "sql.refresh.failures",
                "Metadata refresh rounds that failed",
            ),
            previous: Mutex::new(HashMap::new()),
            previous_refresh: Mutex::new(HashMap::new()),
        }
    }

    /// Record a plugin's zones. Each zone's counters are deltas against its own
    /// previous sample, and the plugin total is the sum of those deltas — a zone
    /// that disappears therefore does not turn the total into a false spike.
    pub fn record_plugin(&self, plugin: &str, zones: &[SqlZoneSample], per_zone: bool) {
        let mut total = SqlCounters::default();
        let mut gauges = SqlGauges::default();
        for zone in zones {
            let key = format!("{plugin}\u{1}{}", zone.zone);
            let delta = self.take_delta(key, &zone.counters);
            total.hits += delta.hits;
            total.misses += delta.misses;
            total.stale_hits += delta.stale_hits;
            total.outage_stale_hits += delta.outage_stale_hits;
            total.retired_hits += delta.retired_hits;
            total.refreshes += delta.refreshes;
            total.failures += delta.failures;
            total.rejected_stale += delta.rejected_stale;
            total.rejected_inflight += delta.rejected_inflight;
            gauges.entries += zone.gauges.entries;
            gauges.bytes += zone.gauges.bytes;
            gauges.retired_entries += zone.gauges.retired_entries;
            gauges.retired_bytes += zone.gauges.retired_bytes;
            gauges.in_flight += zone.gauges.in_flight;
            if let Some(age) = zone.gauges.metadata_age_secs {
                gauges.metadata_age_secs = Some(
                    gauges
                        .metadata_age_secs
                        .map_or(age, |current| current.max(age)),
                );
            }
            if per_zone {
                let attributes = vec![
                    KeyValue::new("dns.authority", plugin.to_owned()),
                    KeyValue::new("dns.zone", zone.zone.clone()),
                ];
                self.emit(&attributes, &delta, &zone.gauges);
            }
        }
        let attributes = vec![KeyValue::new("dns.authority", plugin.to_owned())];
        self.emit(&attributes, &total, &gauges);
    }

    /// The increment since this zone's previous sample. A first sighting
    /// reports the totals so far, and a smaller total is a rebuilt handler
    /// whose whole value is the increment.
    fn take_delta(&self, key: String, current: &SqlCounters) -> SqlCounters {
        let previous = self
            .previous
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, *current)
            .unwrap_or_default();
        let delta = |current: u64, previous: u64| {
            if current >= previous {
                current - previous
            } else {
                current
            }
        };
        SqlCounters {
            hits: delta(current.hits, previous.hits),
            misses: delta(current.misses, previous.misses),
            stale_hits: delta(current.stale_hits, previous.stale_hits),
            outage_stale_hits: delta(current.outage_stale_hits, previous.outage_stale_hits),
            retired_hits: delta(current.retired_hits, previous.retired_hits),
            refreshes: delta(current.refreshes, previous.refreshes),
            failures: delta(current.failures, previous.failures),
            rejected_stale: delta(current.rejected_stale, previous.rejected_stale),
            rejected_inflight: delta(current.rejected_inflight, previous.rejected_inflight),
        }
    }

    fn emit(&self, attributes: &[KeyValue], delta: &SqlCounters, gauges: &SqlGauges) {
        // Zero increments are skipped so an idle zone does not create an empty
        // point.
        let add = |counter: &Counter<u64>, value: u64| {
            if value > 0 {
                counter.add(value, attributes);
            }
        };
        add(&self.hits, delta.hits);
        add(&self.misses, delta.misses);
        add(&self.stale_hits, delta.stale_hits);
        add(&self.outage_stale_hits, delta.outage_stale_hits);
        add(&self.retired_hits, delta.retired_hits);
        add(&self.refreshes, delta.refreshes);
        add(&self.failures, delta.failures);
        add(&self.rejected_stale, delta.rejected_stale);
        add(&self.rejected_inflight, delta.rejected_inflight);

        self.entries.record(gauges.entries, attributes);
        self.cache_bytes.record(gauges.bytes, attributes);
        self.retired_entries
            .record(gauges.retired_entries, attributes);
        self.retired_bytes.record(gauges.retired_bytes, attributes);
        self.in_flight.record(gauges.in_flight, attributes);
        if let Some(age) = gauges.metadata_age_secs {
            self.metadata_age.record(age, attributes);
        }
    }

    /// Record the plugin's poll heartbeat. Skipped until the poll first answers, so
    /// a never-answered poll shows as a missing series rather than a fresh zero.
    pub fn record_poll_age(&self, plugin: &str, age_secs: f64) {
        self.poll_age.record(
            age_secs,
            &[KeyValue::new("dns.authority", plugin.to_owned())],
        );
    }

    /// Record whether the plugin's database is currently unavailable.
    pub fn record_source_down(&self, plugin: &str, down: bool) {
        self.source_down.record(
            if down { 1 } else { 0 },
            &[KeyValue::new("dns.authority", plugin.to_owned())],
        );
    }

    /// Record the configured/loaded split for one plugin.
    pub fn record_zones(&self, plugin: &str, configured: usize, loaded: usize) {
        let authority = KeyValue::new("dns.authority", plugin.to_owned());
        self.zones.record(
            loaded as u64,
            &[authority.clone(), KeyValue::new("sql.state", "loaded")],
        );
        self.zones.record(
            configured.saturating_sub(loaded) as u64,
            &[authority, KeyValue::new("sql.state", "unloaded")],
        );
    }

    /// Record the plugin's failed refresh rounds. The caller passes the running
    /// total; the increment is computed here like the zone counters.
    pub fn record_refresh_failures(&self, plugin: &str, total: u64) {
        let previous = self
            .previous_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(plugin.to_owned(), total)
            .unwrap_or_default();
        let delta = if total >= previous {
            total - previous
        } else {
            total
        };
        if delta > 0 {
            self.refresh_failures
                .add(delta, &[KeyValue::new("dns.authority", plugin.to_owned())]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, Metric, MetricData, ResourceMetrics,
    };
    use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};

    const PLUGIN: &str = "sql[0][a.]";

    fn attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
        attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match &kv.value {
                opentelemetry::Value::String(value) => Some(value.as_str()),
                _ => None,
            })
    }

    fn exported(exporter: &InMemoryMetricExporter) -> Vec<ResourceMetrics> {
        exporter.get_finished_metrics().expect("metrics exported")
    }

    fn metric<'a>(exported: &'a [ResourceMetrics], name: &str) -> &'a Metric {
        exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == name)
            .unwrap_or_else(|| panic!("{name} must be exported"))
    }

    fn points(metric: &Metric) -> Vec<(u64, Vec<KeyValue>)> {
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("{} must be a u64 sum", metric.name());
        };
        sum.data_points()
            .map(|point| (point.value(), point.attributes().cloned().collect()))
            .collect()
    }

    fn gauge_points(metric: &Metric) -> Vec<(u64, Vec<KeyValue>)> {
        let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data() else {
            panic!("{} must be a u64 gauge", metric.name());
        };
        gauge
            .data_points()
            .map(|point| (point.value(), point.attributes().cloned().collect()))
            .collect()
    }

    fn age_points(metric: &Metric) -> Vec<(f64, Vec<KeyValue>)> {
        let AggregatedMetrics::F64(MetricData::Gauge(gauge)) = metric.data() else {
            panic!("{} must be an f64 gauge", metric.name());
        };
        gauge
            .data_points()
            .map(|point| (point.value(), point.attributes().cloned().collect()))
            .collect()
    }

    fn sample(zone: &str, hits: u64, misses: u64, age: f64) -> SqlZoneSample {
        SqlZoneSample {
            zone: zone.to_owned(),
            counters: SqlCounters {
                hits,
                misses,
                ..SqlCounters::default()
            },
            gauges: SqlGauges {
                entries: 1,
                bytes: 10,
                in_flight: 0,
                metadata_age_secs: Some(age),
                ..SqlGauges::default()
            },
        }
    }

    fn point_with_zone<'a>(
        points: &'a [(u64, Vec<KeyValue>)],
        zone: Option<&str>,
    ) -> &'a (u64, Vec<KeyValue>) {
        points
            .iter()
            .find(|(_, attributes)| attribute(attributes, "dns.zone") == zone)
            .unwrap_or_else(|| panic!("no point for zone {zone:?}"))
    }

    #[test]
    fn zone_and_plugin_series_count_only_new_totals() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(PLUGIN, &[sample("a.", 10, 2, 2.5)], true);
        // Repeating the same total must not double-count.
        metrics.record_plugin(PLUGIN, &[sample("a.", 10, 2, 2.5)], true);
        metrics.record_plugin(PLUGIN, &[sample("a.", 15, 4, 2.5)], true);
        // A rebuilt handler starts at zero again: its new total is the increment.
        metrics.record_plugin(PLUGIN, &[sample("a.", 4, 4, 2.5)], true);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let hits = points(metric(&exported, "sql.cache.hits"));
        let zone = point_with_zone(&hits, Some("a."));
        let total = point_with_zone(&hits, None);
        assert_eq!(zone.0, 19, "10 then +5 then a restart at 4");
        assert_eq!(total.0, 19, "the plugin total mirrors the single zone");
        let zone_attributes = &zone.1;
        assert_eq!(attribute(zone_attributes, "dns.authority"), Some(PLUGIN));
        assert_eq!(attribute(total.1.as_slice(), "dns.zone"), None);

        let misses = points(metric(&exported, "sql.cache.misses"));
        assert_eq!(point_with_zone(&misses, Some("a.")).0, 4);

        let entries = gauge_points(metric(&exported, "sql.cache.entries"));
        assert_eq!(point_with_zone(&entries, Some("a.")).0, 1);
        assert_eq!(point_with_zone(&entries, None).0, 1);

        let age = age_points(metric(&exported, "sql.metadata.age"));
        assert_eq!(point_with_zone_f64(&age, Some("a.")).0, 2.5);
    }

    #[test]
    fn outage_and_retired_metrics_are_exported() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        let mut a = sample("a.", 0, 0, 1.0);
        a.counters.outage_stale_hits = 2;
        a.counters.retired_hits = 3;
        a.gauges.retired_entries = 4;
        a.gauges.retired_bytes = 500;
        let mut b = sample("b.", 0, 0, 1.0);
        b.counters.outage_stale_hits = 1;
        b.counters.retired_hits = 1;
        b.gauges.retired_entries = 1;
        b.gauges.retired_bytes = 100;
        metrics.record_plugin(PLUGIN, &[a, b], false);
        metrics.record_source_down(PLUGIN, false);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        assert_eq!(
            points(metric(&exported, "sql.cache.outage_stale_hits"))[0].0,
            3,
            "the plugin total sums both zones"
        );
        assert_eq!(points(metric(&exported, "sql.cache.retired_hits"))[0].0, 4);
        assert_eq!(
            gauge_points(metric(&exported, "sql.cache.retired_entries"))[0].0,
            5
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.cache.retired_bytes"))[0].0,
            600
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.source.down"))[0].0,
            0,
            "a healthy source is recorded as zero, not omitted"
        );
    }

    fn point_with_zone_f64<'a>(
        points: &'a [(f64, Vec<KeyValue>)],
        zone: Option<&str>,
    ) -> &'a (f64, Vec<KeyValue>) {
        points
            .iter()
            .find(|(_, attributes)| attribute(attributes, "dns.zone") == zone)
            .unwrap_or_else(|| panic!("no point for zone {zone:?}"))
    }

    #[test]
    fn a_vanished_zone_does_not_inflate_the_plugin_total() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(
            PLUGIN,
            &[sample("a.", 100, 0, 1.0), sample("b.", 50, 0, 2.0)],
            false,
        );
        // b's row was deleted: the remaining sum is smaller, not a new burst.
        metrics.record_plugin(PLUGIN, &[sample("a.", 100, 0, 1.0)], false);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let hits = points(metric(&exported, "sql.cache.hits"));
        assert_eq!(hits.len(), 1, "no per-zone series when per_zone is off");
        assert_eq!(hits[0].0, 150, "a removal must not add the remaining total");
        assert_eq!(attribute(&hits[0].1, "dns.zone"), None);

        let age = age_points(metric(&exported, "sql.metadata.age"));
        assert_eq!(age[0].0, 1.0, "the stalest zone wins on the first sample");
    }

    #[test]
    fn gauges_sum_zones_and_skip_the_age_of_an_empty_plugin() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(
            PLUGIN,
            &[sample("a.", 0, 0, 1.0), sample("b.", 0, 0, 3.0)],
            false,
        );
        metrics.record_plugin(PLUGIN, &[], false);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let entries = gauge_points(metric(&exported, "sql.cache.entries"));
        assert_eq!(
            entries.last().expect("a point").0,
            0,
            "an empty plugin reports zero entries"
        );
        // The age was recorded once (max 3.0) and not re-recorded as 0 by the
        // empty sample.
        let age = age_points(metric(&exported, "sql.metadata.age"));
        assert_eq!(age.len(), 1);
        assert_eq!(age[0].0, 3.0);
        assert!(
            exported
                .iter()
                .flat_map(|resource| resource.scope_metrics())
                .flat_map(|scope| scope.metrics())
                .all(|metric| metric.name() != "sql.poll.age"),
            "a poll that never answered must not export a fresh zero"
        );
    }

    #[test]
    fn the_poll_heartbeat_is_exported_once_it_answers() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_poll_age(PLUGIN, 2.0);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let age = age_points(metric(&exported, "sql.poll.age"));
        assert_eq!(age.len(), 1);
        assert_eq!(age[0].0, 2.0);
        assert_eq!(attribute(&age[0].1, "dns.authority"), Some(PLUGIN));
    }
}
