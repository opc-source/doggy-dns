//! Metrics for `kind = "sql"` zones.
//!
//! The collector samples each plugin once per export interval and records here.
//! Per-zone series carry `dns.zone`; with per-zone output off the collector sums
//! the zones and records only the plugin total, so the same instruments serve
//! both shapes.

use opentelemetry::KeyValue;
#[cfg(feature = "otlp")]
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::{Counter, Gauge};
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
    pub fn as_str(self) -> &'static str {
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

macro_rules! lazy_counters {
    ($m:ident; $($args:tt)*) => {
        $m!($($args)*; lazy_hits, lazy_misses, lazy_stale_hits, lazy_outage_stale_hits,
            lazy_retired_hits, lazy_refreshes, lazy_failures, lazy_rejected_stale,
            lazy_rejected_inflight)
    };
}

macro_rules! snapshot_counters {
    ($m:ident; $($args:tt)*) => {
        $m!($($args)*; snapshot_builds, snapshot_build_failures, snapshot_lookups,
            snapshot_lookup_failures)
    };
}

macro_rules! add_counter_values {
    ($total:expr, $delta:expr; $($field:ident),*) => {
        $( $total.$field += $delta.$field; )*
    };
}

macro_rules! fill_delta {
    ($out:expr, $current:expr, $previous:expr, $delta:expr; $($field:ident),*) => {
        $( $out.$field = $delta($current.$field, $previous.$field); )*
    };
}

macro_rules! emit_counter_values {
    ($metrics:ident, $add:ident, $delta:expr; $($field:ident),*) => {
        $( $add(&$metrics.$field, $delta.$field); )*
    };
}

fn add_lazy_counters(total: &mut SqlCounters, delta: &SqlCounters) {
    lazy_counters!(add_counter_values; total, delta);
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
    snapshot_counters!(add_counter_values; total, delta);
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
    #[cfg(feature = "otlp")]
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
        let mut out = SqlCounters::default();
        lazy_counters!(fill_delta; out, current, previous, delta);
        snapshot_counters!(fill_delta; out, current, previous, delta);
        out
    }

    fn emit_lazy(&self, attributes: &[KeyValue], delta: &SqlCounters, gauges: &SqlGauges) {
        let add = |counter: &Counter<u64>, value: u64| {
            if value > 0 {
                counter.add(value, attributes);
            }
        };
        lazy_counters!(emit_counter_values; self, add, delta);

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
        snapshot_counters!(emit_counter_values; self, add, delta);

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

#[cfg(all(test, feature = "otlp"))]
mod tests;
