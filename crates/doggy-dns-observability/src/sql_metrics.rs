//! Metrics for `kind = "sql"` zones.
//!
//! The collector samples each plugin once per export interval and records here.
//! Per-zone series carry `dns.zone`; with per-zone output off the collector sums
//! the zones and records only the plugin total, so the same instruments serve
//! both shapes.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Meter};
use std::collections::HashMap;
use std::sync::Mutex;

/// Cumulative counters read from one zone (or summed across a plugin's zones).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqlCounters {
    // Lazy-zone counters.
    pub lazy_hits: u64,
    pub lazy_misses: u64,
    pub lazy_stale_hits: u64,
    pub lazy_outage_stale_hits: u64,
    pub lazy_retired_hits: u64,
    pub lazy_refreshes: u64,
    pub lazy_failures: u64,
    pub lazy_rejected_stale: u64,
    pub lazy_rejected_inflight: u64,
    // Snapshot-zone counters.
    pub snapshot_builds: u64,
    pub snapshot_build_failures: u64,
    pub snapshot_lookups: u64,
    pub snapshot_lookup_failures: u64,
}

/// Current values read from one zone (or summed/maxed across a plugin's zones).
/// `metadata_age_secs` is `None` for a plugin with no loaded zone, so a
/// dashboard does not read "0 seconds" as fresh.
#[derive(Clone, Copy, Debug, Default)]
pub struct SqlGauges {
    /// Seconds since metadata was read, or the snapshot was built.
    pub metadata_age_secs: Option<f64>,

    // Lazy-zone gauges.
    pub lazy_entries: u64,
    pub lazy_bytes: u64,
    pub lazy_retired_entries: u64,
    pub lazy_retired_bytes: u64,
    pub lazy_in_flight: u64,

    // Snapshot-zone gauges.
    pub snapshot_records: u64,
    pub snapshot_bytes: u64,
}

/// Which instrument family a zone sample belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlZoneMode {
    Lazy,
    Snapshot,
}

impl SqlZoneMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lazy => "lazy",
            Self::Snapshot => "snapshot",
        }
    }
}

/// One zone's totals for one sample. The collector fills only the fields of the
/// zone's own mode; the other family's fields stay at their defaults.
pub struct SqlZoneSample {
    pub zone: String,
    pub mode: SqlZoneMode,
    pub counters: SqlCounters,
    pub gauges: SqlGauges,
}

/// Instruments plus the last totals, so a cumulative value becomes the
/// increment an OTel counter expects. A total that goes backwards means the
/// zone handler was rebuilt (a decommissioned zone came back): the new total is
/// that interval's increment, so the restarted counter does not stall.
pub struct SqlMetrics {
    // Shared plugin instruments.
    zones: Gauge<u64>,
    source_down: Gauge<u64>,
    poll_age: Gauge<f64>,
    zone_age: Gauge<f64>,
    refresh_failures: Counter<u64>,

    // Lazy-zone instruments.
    lazy_entries: Gauge<u64>,
    lazy_bytes: Gauge<u64>,
    lazy_retired_entries: Gauge<u64>,
    lazy_retired_bytes: Gauge<u64>,
    lazy_in_flight: Gauge<u64>,
    lazy_hits: Counter<u64>,
    lazy_misses: Counter<u64>,
    lazy_stale_hits: Counter<u64>,
    lazy_outage_stale_hits: Counter<u64>,
    lazy_retired_hits: Counter<u64>,
    lazy_refreshes: Counter<u64>,
    lazy_failures: Counter<u64>,
    lazy_rejected_stale: Counter<u64>,
    lazy_rejected_inflight: Counter<u64>,

    // Snapshot-zone instruments.
    snapshot_records: Gauge<u64>,
    snapshot_bytes: Gauge<u64>,
    snapshot_builds: Counter<u64>,
    snapshot_build_failures: Counter<u64>,
    snapshot_lookups: Counter<u64>,
    snapshot_lookup_failures: Counter<u64>,

    previous: Mutex<HashMap<String, SqlCounters>>,
    previous_refresh: Mutex<HashMap<String, u64>>,
    /// Per plugin, the zones and modes in the last per-zone sample. A zone that
    /// flips mode or disappears gets its abandoned family's gauges zeroed, so
    /// the last value cannot be mistaken for a live footprint.
    last_zones: Mutex<HashMap<String, HashMap<String, SqlZoneMode>>>,
}

fn add_lazy_counters(total: &mut SqlCounters, delta: &SqlCounters) {
    total.lazy_hits += delta.lazy_hits;
    total.lazy_misses += delta.lazy_misses;
    total.lazy_stale_hits += delta.lazy_stale_hits;
    total.lazy_outage_stale_hits += delta.lazy_outage_stale_hits;
    total.lazy_retired_hits += delta.lazy_retired_hits;
    total.lazy_refreshes += delta.lazy_refreshes;
    total.lazy_failures += delta.lazy_failures;
    total.lazy_rejected_stale += delta.lazy_rejected_stale;
    total.lazy_rejected_inflight += delta.lazy_rejected_inflight;
}

fn add_lazy_gauges(total: &mut SqlGauges, gauges: &SqlGauges) {
    total.lazy_entries += gauges.lazy_entries;
    total.lazy_bytes += gauges.lazy_bytes;
    total.lazy_retired_entries += gauges.lazy_retired_entries;
    total.lazy_retired_bytes += gauges.lazy_retired_bytes;
    total.lazy_in_flight += gauges.lazy_in_flight;
    if let Some(age) = gauges.metadata_age_secs {
        total.metadata_age_secs = Some(
            total
                .metadata_age_secs
                .map_or(age, |current| current.max(age)),
        );
    }
}

fn add_snapshot_counters(total: &mut SqlCounters, delta: &SqlCounters) {
    total.snapshot_builds += delta.snapshot_builds;
    total.snapshot_build_failures += delta.snapshot_build_failures;
    total.snapshot_lookups += delta.snapshot_lookups;
    total.snapshot_lookup_failures += delta.snapshot_lookup_failures;
}

fn add_snapshot_gauges(total: &mut SqlGauges, gauges: &SqlGauges) {
    total.snapshot_records += gauges.snapshot_records;
    total.snapshot_bytes += gauges.snapshot_bytes;
    if let Some(age) = gauges.metadata_age_secs {
        total.metadata_age_secs = Some(
            total
                .metadata_age_secs
                .map_or(age, |current| current.max(age)),
        );
    }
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
            // Shared plugin instruments.
            zones: gauge("sql.zones", "Configured SQL zones by load state", "1"),
            source_down: gauge(
                "sql.source.down",
                "Whether the SQL source is currently considered unavailable",
                "1",
            ),
            poll_age: meter
                .f64_gauge("sql.poll.age")
                .with_description("Seconds since the data_version poll last answered")
                .with_unit("s")
                .build(),
            zone_age: meter
                .f64_gauge("sql.zone.age")
                .with_description(
                    "Seconds since metadata was read or the snapshot was built; sql.zone.load_mode labels the mode",
                )
                .with_unit("s")
                .build(),
            refresh_failures: counter(
                "sql.refresh.failures",
                "Metadata refresh rounds that failed, including one that failed only because a snapshot build did",
            ),

            // Lazy-zone instruments.
            lazy_entries: gauge("sql.lazy.entries", "Cached entries per lazy SQL zone", "1"),
            lazy_bytes: gauge("sql.lazy.bytes", "Cache size per lazy SQL zone", "By"),
            lazy_retired_entries: gauge(
                "sql.lazy.retired_entries",
                "Entries kept in the retired lazy SQL zone generation",
                "1",
            ),
            lazy_retired_bytes: gauge(
                "sql.lazy.retired_bytes",
                "Bytes kept in the retired lazy SQL zone generation",
                "By",
            ),
            lazy_in_flight: gauge(
                "sql.lazy.in_flight",
                "Lazy SQL lookups holding an in-flight permit",
                "1",
            ),
            lazy_hits: counter("sql.lazy.hits", "Lazy SQL zone cache hits"),
            lazy_misses: counter("sql.lazy.misses", "Lazy SQL zone cache misses"),
            lazy_stale_hits: counter(
                "sql.lazy.stale_hits",
                "Lazy SQL answers served from a stale entry",
            ),
            lazy_outage_stale_hits: counter(
                "sql.lazy.outage_stale_hits",
                "Lazy SQL answers served while the source was unavailable",
            ),
            lazy_retired_hits: counter(
                "sql.lazy.retired_hits",
                "Lazy SQL answers served from the retired generation",
            ),
            lazy_refreshes: counter(
                "sql.lazy.refreshes",
                "Successful background lazy cache refreshes",
            ),
            lazy_failures: counter("sql.lazy.lookup_failures", "Failed lazy SQL source lookups"),
            lazy_rejected_stale: counter(
                "sql.lazy.rejected_stale",
                "Lazy lookups refused because the stale entry was too old",
            ),
            lazy_rejected_inflight: counter(
                "sql.lazy.rejected_inflight",
                "Lazy lookups refused because the in-flight limit was reached",
            ),

            // Snapshot-zone instruments.
            snapshot_records: gauge(
                "sql.snapshot.records",
                "Records held by an in-memory SQL zone snapshot",
                "1",
            ),
            snapshot_bytes: gauge(
                "sql.snapshot.bytes",
                "Estimated bytes held by an in-memory SQL zone snapshot",
                "By",
            ),
            snapshot_builds: counter(
                "sql.snapshot.builds",
                "Successful in-memory SQL zone snapshot builds",
            ),
            snapshot_build_failures: counter(
                "sql.snapshot.build_failures",
                "Snapshot builds that failed and kept the previous data",
            ),
            snapshot_lookups: counter(
                "sql.snapshot.lookups",
                "Lookups served by an in-memory SQL zone snapshot, including an overlay negative that fell through and a failed one",
            ),
            snapshot_lookup_failures: counter(
                "sql.snapshot.lookup_failures",
                "Snapshot lookups that failed with SERVFAIL",
            ),

            previous: Mutex::new(HashMap::new()),
            previous_refresh: Mutex::new(HashMap::new()),
            last_zones: Mutex::new(HashMap::new()),
        }
    }

    /// Record a plugin's zones. Each zone's counters are deltas against its own
    /// previous sample, and the plugin total is the sum of those deltas — a zone
    /// that disappears therefore does not turn the total into a false spike.
    pub fn record_plugin(&self, plugin: &str, zones: &[SqlZoneSample], per_zone: bool) {
        let mut lazy_total = SqlCounters::default();
        let mut lazy_gauges = SqlGauges::default();
        let mut snapshot_total = SqlCounters::default();
        let mut snapshot_gauges = SqlGauges::default();
        let mut seen = HashMap::with_capacity(zones.len());
        for zone in zones {
            let key = format!("{}\u{2}{plugin}\u{1}{}", zone.mode.as_str(), zone.zone);
            let delta = self.take_delta(key, &zone.counters);
            seen.insert(zone.zone.clone(), zone.mode);
            if per_zone {
                let attributes = vec![
                    KeyValue::new("dns.authority", plugin.to_owned()),
                    KeyValue::new("dns.zone", zone.zone.clone()),
                ];
                match zone.mode {
                    SqlZoneMode::Lazy => self.emit_lazy(&attributes, &delta, &zone.gauges),
                    SqlZoneMode::Snapshot => self.emit_snapshot(&attributes, &delta, &zone.gauges),
                }
                self.record_zone_age(plugin, &zone.zone, zone.mode, zone.gauges.metadata_age_secs);
            }
            match zone.mode {
                SqlZoneMode::Lazy => {
                    add_lazy_counters(&mut lazy_total, &delta);
                    add_lazy_gauges(&mut lazy_gauges, &zone.gauges);
                }
                SqlZoneMode::Snapshot => {
                    add_snapshot_counters(&mut snapshot_total, &delta);
                    add_snapshot_gauges(&mut snapshot_gauges, &zone.gauges);
                }
            }
        }
        self.clear_departed_zones(plugin, &seen, per_zone);
        // Both plugin totals are recorded every sample: a family with no zone
        // reports zero instead of freezing at the last value it held.
        let attributes = vec![KeyValue::new("dns.authority", plugin.to_owned())];
        self.emit_lazy(&attributes, &lazy_total, &lazy_gauges);
        self.emit_snapshot(&attributes, &snapshot_total, &snapshot_gauges);
        let age = match (
            lazy_gauges.metadata_age_secs,
            snapshot_gauges.metadata_age_secs,
        ) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (left, right) => left.or(right),
        };
        if let Some(age) = age {
            self.zone_age.record(age, &attributes);
        }
    }

    /// Zero the memory gauges of a zone that left its family, and drop its
    /// counter baseline so a later flip back starts from its new totals.
    ///
    /// The baseline is dropped even with per-zone output off: it is what keeps
    /// a plugin total honest across a flip. Only the per-zone gauge zeroing
    /// depends on per-zone output, because those series do not exist without
    /// it. The age series keeps its last value on purpose: a mode flip is
    /// visible through the `sql.zone.load_mode` label, and a deleted zone
    /// through `/readyz`, not through a fabricated fresh age.
    fn clear_departed_zones(
        &self,
        plugin: &str,
        seen: &HashMap<String, SqlZoneMode>,
        per_zone: bool,
    ) {
        let previous = self
            .last_zones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(plugin.to_owned(), seen.clone())
            .unwrap_or_default();
        let mut counters = self
            .previous
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (zone, mode) in previous {
            if seen.get(&zone) == Some(&mode) {
                continue;
            }
            let name = mode.as_str();
            counters.remove(&format!("{name}\u{2}{plugin}\u{1}{zone}"));
            if !per_zone {
                continue;
            }
            let attributes = vec![
                KeyValue::new("dns.authority", plugin.to_owned()),
                KeyValue::new("dns.zone", zone.clone()),
            ];
            match mode {
                SqlZoneMode::Lazy => self.zero_lazy_gauges(&attributes),
                SqlZoneMode::Snapshot => self.zero_snapshot_gauges(&attributes),
            }
        }
    }

    fn zero_lazy_gauges(&self, attributes: &[KeyValue]) {
        self.lazy_entries.record(0, attributes);
        self.lazy_bytes.record(0, attributes);
        self.lazy_retired_entries.record(0, attributes);
        self.lazy_retired_bytes.record(0, attributes);
        self.lazy_in_flight.record(0, attributes);
    }

    fn zero_snapshot_gauges(&self, attributes: &[KeyValue]) {
        self.snapshot_records.record(0, attributes);
        self.snapshot_bytes.record(0, attributes);
    }

    fn record_zone_age(&self, plugin: &str, zone: &str, mode: SqlZoneMode, age: Option<f64>) {
        let Some(age) = age else {
            return;
        };
        self.zone_age.record(
            age,
            &[
                KeyValue::new("dns.authority", plugin.to_owned()),
                KeyValue::new("dns.zone", zone.to_owned()),
                KeyValue::new("sql.zone.load_mode", mode.as_str()),
            ],
        );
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
            lazy_hits: delta(current.lazy_hits, previous.lazy_hits),
            lazy_misses: delta(current.lazy_misses, previous.lazy_misses),
            lazy_stale_hits: delta(current.lazy_stale_hits, previous.lazy_stale_hits),
            lazy_outage_stale_hits: delta(
                current.lazy_outage_stale_hits,
                previous.lazy_outage_stale_hits,
            ),
            lazy_retired_hits: delta(current.lazy_retired_hits, previous.lazy_retired_hits),
            lazy_refreshes: delta(current.lazy_refreshes, previous.lazy_refreshes),
            lazy_failures: delta(current.lazy_failures, previous.lazy_failures),
            lazy_rejected_stale: delta(current.lazy_rejected_stale, previous.lazy_rejected_stale),
            lazy_rejected_inflight: delta(
                current.lazy_rejected_inflight,
                previous.lazy_rejected_inflight,
            ),
            snapshot_builds: delta(current.snapshot_builds, previous.snapshot_builds),
            snapshot_build_failures: delta(
                current.snapshot_build_failures,
                previous.snapshot_build_failures,
            ),
            snapshot_lookups: delta(current.snapshot_lookups, previous.snapshot_lookups),
            snapshot_lookup_failures: delta(
                current.snapshot_lookup_failures,
                previous.snapshot_lookup_failures,
            ),
        }
    }

    fn emit_lazy(&self, attributes: &[KeyValue], delta: &SqlCounters, gauges: &SqlGauges) {
        let add = |counter: &Counter<u64>, value: u64| {
            if value > 0 {
                counter.add(value, attributes);
            }
        };
        add(&self.lazy_hits, delta.lazy_hits);
        add(&self.lazy_misses, delta.lazy_misses);
        add(&self.lazy_stale_hits, delta.lazy_stale_hits);
        add(&self.lazy_outage_stale_hits, delta.lazy_outage_stale_hits);
        add(&self.lazy_retired_hits, delta.lazy_retired_hits);
        add(&self.lazy_refreshes, delta.lazy_refreshes);
        add(&self.lazy_failures, delta.lazy_failures);
        add(&self.lazy_rejected_stale, delta.lazy_rejected_stale);
        add(&self.lazy_rejected_inflight, delta.lazy_rejected_inflight);

        self.lazy_entries.record(gauges.lazy_entries, attributes);
        self.lazy_bytes.record(gauges.lazy_bytes, attributes);
        self.lazy_retired_entries
            .record(gauges.lazy_retired_entries, attributes);
        self.lazy_retired_bytes
            .record(gauges.lazy_retired_bytes, attributes);
        self.lazy_in_flight
            .record(gauges.lazy_in_flight, attributes);
    }

    fn emit_snapshot(&self, attributes: &[KeyValue], delta: &SqlCounters, gauges: &SqlGauges) {
        let add = |counter: &Counter<u64>, value: u64| {
            if value > 0 {
                counter.add(value, attributes);
            }
        };
        add(&self.snapshot_builds, delta.snapshot_builds);
        add(&self.snapshot_build_failures, delta.snapshot_build_failures);
        add(&self.snapshot_lookups, delta.snapshot_lookups);
        add(
            &self.snapshot_lookup_failures,
            delta.snapshot_lookup_failures,
        );

        self.snapshot_records
            .record(gauges.snapshot_records, attributes);
        self.snapshot_bytes
            .record(gauges.snapshot_bytes, attributes);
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
            mode: SqlZoneMode::Lazy,
            counters: SqlCounters {
                lazy_hits: hits,
                lazy_misses: misses,
                ..SqlCounters::default()
            },
            gauges: SqlGauges {
                lazy_entries: 1,
                lazy_bytes: 10,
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
        let hits = points(metric(&exported, "sql.lazy.hits"));
        let zone = point_with_zone(&hits, Some("a."));
        let total = point_with_zone(&hits, None);
        assert_eq!(zone.0, 19, "10 then +5 then a restart at 4");
        assert_eq!(total.0, 19, "the plugin total mirrors the single zone");
        let zone_attributes = &zone.1;
        assert_eq!(attribute(zone_attributes, "dns.authority"), Some(PLUGIN));
        assert_eq!(attribute(total.1.as_slice(), "dns.zone"), None);

        let misses = points(metric(&exported, "sql.lazy.misses"));
        assert_eq!(point_with_zone(&misses, Some("a.")).0, 4);

        let entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(point_with_zone(&entries, Some("a.")).0, 1);
        assert_eq!(point_with_zone(&entries, None).0, 1);

        let age = age_points(metric(&exported, "sql.zone.age"));
        let zone_age = point_with_zone_f64(&age, Some("a."));
        assert_eq!(zone_age.0, 2.5);
        assert_eq!(attribute(&zone_age.1, "sql.zone.load_mode"), Some("lazy"));
    }

    #[test]
    fn outage_and_retired_metrics_are_exported() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        let mut a = sample("a.", 0, 0, 1.0);
        a.counters.lazy_outage_stale_hits = 2;
        a.counters.lazy_retired_hits = 3;
        a.gauges.lazy_retired_entries = 4;
        a.gauges.lazy_retired_bytes = 500;
        let mut b = sample("b.", 0, 0, 1.0);
        b.counters.lazy_outage_stale_hits = 1;
        b.counters.lazy_retired_hits = 1;
        b.gauges.lazy_retired_entries = 1;
        b.gauges.lazy_retired_bytes = 100;
        metrics.record_plugin(PLUGIN, &[a, b], false);
        metrics.record_source_down(PLUGIN, false);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        assert_eq!(
            points(metric(&exported, "sql.lazy.outage_stale_hits"))[0].0,
            3,
            "the plugin total sums both zones"
        );
        assert_eq!(points(metric(&exported, "sql.lazy.retired_hits"))[0].0, 4);
        assert_eq!(
            gauge_points(metric(&exported, "sql.lazy.retired_entries"))[0].0,
            5
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.lazy.retired_bytes"))[0].0,
            600
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.source.down"))[0].0,
            0,
            "a healthy source is recorded as zero, not omitted"
        );
    }

    #[test]
    fn snapshot_metrics_are_exported() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        let zone = SqlZoneSample {
            zone: "a.".to_owned(),
            mode: SqlZoneMode::Snapshot,
            counters: SqlCounters {
                snapshot_builds: 2,
                snapshot_build_failures: 1,
                snapshot_lookups: 3,
                snapshot_lookup_failures: 1,
                ..SqlCounters::default()
            },
            gauges: SqlGauges {
                snapshot_records: 10,
                snapshot_bytes: 4096,
                metadata_age_secs: Some(7.0),
                ..SqlGauges::default()
            },
        };
        metrics.record_plugin(PLUGIN, &[zone], true);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        assert_eq!(points(metric(&exported, "sql.snapshot.builds"))[0].0, 2);
        assert_eq!(
            points(metric(&exported, "sql.snapshot.build_failures"))[0].0,
            1
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.snapshot.records"))[0].0,
            10
        );
        assert_eq!(
            gauge_points(metric(&exported, "sql.snapshot.bytes"))[0].0,
            4096
        );
        assert_eq!(points(metric(&exported, "sql.snapshot.lookups"))[0].0, 3);
        assert_eq!(
            points(metric(&exported, "sql.snapshot.lookup_failures"))[0].0,
            1
        );
        let age = age_points(metric(&exported, "sql.zone.age"));
        let zone_age = point_with_zone_f64(&age, Some("a."));
        assert_eq!(zone_age.0, 7.0);
        assert_eq!(
            attribute(&zone_age.1, "sql.zone.load_mode"),
            Some("snapshot")
        );
        let lazy_entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(lazy_entries.len(), 1, "no per-zone lazy point");
        assert_eq!(
            lazy_entries[0].0, 0,
            "a family with no zone reports a zero plugin total"
        );
        assert_eq!(attribute(&lazy_entries[0].1, "dns.zone"), None);
    }

    fn snapshot_sample(zone: &str, lookups: u64, records: u64, age: f64) -> SqlZoneSample {
        SqlZoneSample {
            zone: zone.to_owned(),
            mode: SqlZoneMode::Snapshot,
            counters: SqlCounters {
                snapshot_builds: 1,
                snapshot_lookups: lookups,
                ..SqlCounters::default()
            },
            gauges: SqlGauges {
                snapshot_records: records,
                snapshot_bytes: records * 64,
                metadata_age_secs: Some(age),
                ..SqlGauges::default()
            },
        }
    }

    #[test]
    fn a_mixed_plugin_totals_each_family_and_uses_the_stalest_age() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(
            PLUGIN,
            &[
                sample("lazy.", 5, 1, 2.0),
                snapshot_sample("fast.", 3, 7, 9.0),
            ],
            true,
        );
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let lazy_entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(point_with_zone(&lazy_entries, Some("lazy.")).0, 1);
        assert_eq!(point_with_zone(&lazy_entries, None).0, 1);
        assert!(
            lazy_entries
                .iter()
                .all(|(_, attributes)| attribute(attributes, "dns.zone") != Some("fast.")),
            "a snapshot zone has no lazy cache series"
        );
        let snapshot_records = gauge_points(metric(&exported, "sql.snapshot.records"));
        assert_eq!(point_with_zone(&snapshot_records, Some("fast.")).0, 7);
        assert_eq!(point_with_zone(&snapshot_records, None).0, 7);

        let age = age_points(metric(&exported, "sql.zone.age"));
        let lazy_age = point_with_zone_f64(&age, Some("lazy."));
        let fast_age = point_with_zone_f64(&age, Some("fast."));
        assert_eq!(lazy_age.0, 2.0);
        assert_eq!(fast_age.0, 9.0);
        assert_eq!(attribute(&lazy_age.1, "sql.zone.load_mode"), Some("lazy"));
        assert_eq!(
            attribute(&fast_age.1, "sql.zone.load_mode"),
            Some("snapshot")
        );
        let total_age = point_with_zone_f64(&age, None);
        assert_eq!(total_age.0, 9.0, "the plugin total is the stalest zone");
        assert_eq!(attribute(&total_age.1, "sql.zone.load_mode"), None);
        assert_eq!(attribute(&total_age.1, "dns.zone"), None);
    }

    #[test]
    fn a_mode_flip_zeroes_the_family_it_left_and_restarts_its_counters() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(PLUGIN, &[sample("a.", 10, 1, 2.0)], true);
        // The zone flips to snapshot while the same plugin keeps other zones.
        metrics.record_plugin(
            PLUGIN,
            &[sample("b.", 1, 0, 1.0), snapshot_sample("a.", 4, 7, 3.0)],
            true,
        );
        // Flipping back installs a fresh lazy handler whose totals are already
        // above the pre-flip ones; its first increment is its whole total.
        metrics.record_plugin(
            PLUGIN,
            &[sample("a.", 15, 2, 0.5), sample("b.", 1, 0, 1.0)],
            true,
        );
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(
            point_with_zone(&entries, Some("a.")).0,
            1,
            "the zone is lazy again"
        );
        let hits = points(metric(&exported, "sql.lazy.hits"));
        assert_eq!(
            point_with_zone(&hits, Some("a.")).0,
            25,
            "10 before the flip + the fresh handler's 15, not 10 + (15 - 10)"
        );
        let snapshot_records = gauge_points(metric(&exported, "sql.snapshot.records"));
        assert_eq!(
            point_with_zone(&snapshot_records, Some("a.")).0,
            0,
            "the abandoned snapshot footprint is zeroed"
        );
        assert_eq!(
            point_with_zone(&snapshot_records, None).0,
            0,
            "and drops out of the plugin total"
        );
    }

    #[test]
    fn a_flip_without_per_zone_output_restarts_the_plugin_total() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        metrics.record_plugin(PLUGIN, &[sample("a.", 10, 1, 2.0)], false);
        metrics.record_plugin(PLUGIN, &[snapshot_sample("a.", 4, 7, 3.0)], false);
        metrics.record_plugin(PLUGIN, &[sample("a.", 15, 2, 0.5)], false);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let hits = points(metric(&exported, "sql.lazy.hits"));
        assert_eq!(hits.len(), 1, "no per-zone series with per_zone off");
        assert_eq!(
            hits[0].0, 25,
            "the fresh handler's whole total, not 15 - 10"
        );
    }

    #[test]
    fn a_vanished_zone_zeroes_its_memory_gauges() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = SqlMetrics::new(&provider.meter("test"));

        // Every gauge of both families holds a value the zone could plausibly
        // leave behind, so zeroing one of them is not the only way to pass.
        let mut lazy = sample("b.", 1, 0, 1.0);
        lazy.gauges.lazy_entries = 3;
        lazy.gauges.lazy_bytes = 30;
        lazy.gauges.lazy_retired_entries = 4;
        lazy.gauges.lazy_retired_bytes = 500;
        lazy.gauges.lazy_in_flight = 2;
        let snapshot = snapshot_sample("s.", 1, 7, 1.0);
        metrics.record_plugin(PLUGIN, &[sample("a.", 1, 0, 1.0), lazy, snapshot], true);
        metrics.record_plugin(PLUGIN, &[sample("a.", 1, 0, 1.0)], true);
        provider.force_flush().expect("flush metrics");

        let exported = exported(&exporter);
        let entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(point_with_zone(&entries, Some("a.")).0, 1);
        assert_eq!(
            point_with_zone(&entries, Some("b.")).0,
            0,
            "a deleted zone's cache size is not frozen at its last value"
        );
        assert_eq!(point_with_zone(&entries, None).0, 1);
        for (name, zone) in [
            ("sql.lazy.bytes", "b."),
            ("sql.lazy.retired_entries", "b."),
            ("sql.lazy.retired_bytes", "b."),
            ("sql.lazy.in_flight", "b."),
            ("sql.snapshot.records", "s."),
            ("sql.snapshot.bytes", "s."),
        ] {
            let points = gauge_points(metric(&exported, name));
            assert_eq!(
                point_with_zone(&points, Some(zone)).0,
                0,
                "{name} is not frozen at a vanished zone's last value"
            );
        }
        assert_eq!(
            point_with_zone(&gauge_points(metric(&exported, "sql.lazy.bytes")), None).0,
            10,
            "the surviving zone keeps its own footprint"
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
        let hits = points(metric(&exported, "sql.lazy.hits"));
        assert_eq!(hits.len(), 1, "no per-zone series when per_zone is off");
        assert_eq!(hits[0].0, 150, "a removal must not add the remaining total");
        assert_eq!(attribute(&hits[0].1, "dns.zone"), None);

        let age = age_points(metric(&exported, "sql.zone.age"));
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
        let entries = gauge_points(metric(&exported, "sql.lazy.entries"));
        assert_eq!(
            entries.last().expect("a point").0,
            0,
            "an empty plugin reports zero entries"
        );
        // The age was recorded once (max 3.0) and not re-recorded as 0 by the
        // empty sample.
        let age = age_points(metric(&exported, "sql.zone.age"));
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
