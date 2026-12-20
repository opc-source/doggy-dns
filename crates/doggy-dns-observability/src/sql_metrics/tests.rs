use super::*;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, Metric, MetricData, ResourceMetrics};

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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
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
    let (exporter, provider) = crate::test_util::metric_provider();
    let metrics = SqlMetrics::new(&provider.meter("test"));

    metrics.record_poll_age(PLUGIN, 2.0);
    provider.force_flush().expect("flush metrics");

    let exported = exported(&exporter);
    let age = age_points(metric(&exported, "sql.poll.age"));
    assert_eq!(age.len(), 1);
    assert_eq!(age[0].0, 2.0);
    assert_eq!(attribute(&age[0].1, "dns.authority"), Some(PLUGIN));
}
