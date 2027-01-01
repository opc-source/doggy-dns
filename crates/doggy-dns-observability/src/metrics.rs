use doggy_dns_plugin::naming::{protocol_name, record_type_name, response_code_name};
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::RecordType;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::Request;
#[cfg(feature = "otlp")]
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::{BoundCounter, BoundHistogram, Counter, Histogram, UpDownCounter};
use opentelemetry::{KeyValue, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

// Attribute combinations are bounded by the query dimensions, but a reload can
// add authority names, so keep the bound-instrument cache capped and fall back
// to unbound recording beyond it.
const MAX_BOUND_OUTCOME_ATTRIBUTES: usize = 1024;

/// The low-cardinality dimensions of one query outcome, normalized so numeric
/// `Unknown` variants that collapse to the same metric label share one entry.
#[derive(Clone, PartialEq, Eq, Hash)]
struct OutcomeKey {
    question: Option<(RecordType, Protocol)>,
    response_code: ResponseCode,
    authority: Option<Arc<str>>,
}

impl OutcomeKey {
    fn new(request: &Request, outcome: &RequestOutcome) -> Self {
        let question = request.request_info().ok().map(|info| {
            (
                normalize_record_type(info.query.query_type()),
                info.protocol,
            )
        });
        Self {
            question,
            response_code: normalize_response_code(outcome.response_code),
            authority: outcome.authority.clone(),
        }
    }

    fn attributes(&self) -> [KeyValue; 4] {
        let (question_type, protocol) = match self.question {
            Some((record_type, protocol)) => (
                metric_record_type_name(record_type),
                protocol_name(protocol),
            ),
            None => (Cow::Borrowed("unknown"), Cow::Borrowed("unknown")),
        };

        [
            KeyValue::new("dns.question.type", question_type),
            KeyValue::new("network.protocol.name", protocol),
            KeyValue::new(
                "dns.response.code",
                metric_response_code_name(self.response_code),
            ),
            KeyValue::new(
                "dns.authority",
                self.authority
                    .clone()
                    .map_or(Value::from("none"), Value::from),
            ),
        ]
    }
}

struct BoundOutcome {
    queries: BoundCounter<u64>,
    duration: BoundHistogram<f64>,
}

/// DNS-aware metric instruments shared by the observability middleware.
pub struct DnsMetrics {
    queries: Counter<u64>,
    duration: Histogram<f64>,
    in_flight: UpDownCounter<i64>,
    rrl_limited: Counter<u64>,
    bound_outcomes: RwLock<HashMap<OutcomeKey, BoundOutcome>>,
}

impl DnsMetrics {
    #[cfg(feature = "otlp")]
    pub(crate) fn new(meter: &Meter) -> Self {
        let queries = meter
            .u64_counter("dns.queries")
            .with_description("Total DNS queries processed")
            .with_unit("1")
            .build();

        // OTel's default histogram buckets are second-oriented; DNS latency is
        // mostly sub-second, so use millisecond boundaries instead.
        let duration = meter
            .f64_histogram("dns.query.duration")
            .with_description("DNS query processing duration")
            .with_unit("ms")
            .with_boundaries(vec![
                0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0,
                2500.0, 5000.0,
            ])
            .build();

        let in_flight = meter
            .i64_up_down_counter("dns.queries.in_flight")
            .with_description("DNS queries currently being processed")
            .with_unit("1")
            .build();

        let rrl_limited = meter
            .u64_counter("dns.rrl.limited")
            .with_description("Client UDP responses over a Response Rate Limiting bucket")
            .with_unit("1")
            .build();

        Self {
            queries,
            duration,
            in_flight,
            rrl_limited,
            bound_outcomes: RwLock::new(HashMap::new()),
        }
    }

    /// Wrap these instruments into a middleware instance.
    pub fn middleware(self: Arc<Self>) -> Arc<dyn Middleware> {
        Arc::new(DnsMetricsMiddleware { metrics: self })
    }

    fn record(&self, request: &Request, duration_ms: u64, outcome: &RequestOutcome) {
        let key = OutcomeKey::new(request, outcome);
        if let Ok(bounds) = self.bound_outcomes.read() {
            if let Some(bound) = bounds.get(&key) {
                bound.queries.add(1);
                bound.duration.record(duration_ms as f64);
                drop(bounds);
                return self.record_rrl_limited(outcome);
            }
            if bounds.len() >= MAX_BOUND_OUTCOME_ATTRIBUTES {
                drop(bounds);
                let attributes = key.attributes();
                self.queries.add(1, &attributes);
                self.duration.record(duration_ms as f64, &attributes);
                return self.record_rrl_limited(outcome);
            }
        }
        let attributes = key.attributes();
        let mut bounds = self
            .bound_outcomes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bound) = bounds.get(&key) {
            bound.queries.add(1);
            bound.duration.record(duration_ms as f64);
        } else if bounds.len() >= MAX_BOUND_OUTCOME_ATTRIBUTES {
            drop(bounds);
            self.queries.add(1, &attributes);
            self.duration.record(duration_ms as f64, &attributes);
            return self.record_rrl_limited(outcome);
        } else {
            let queries = self.queries.bind(&attributes);
            let duration = self.duration.bind(&attributes);
            queries.add(1);
            duration.record(duration_ms as f64);
            bounds.insert(key, BoundOutcome { queries, duration });
        }
        drop(bounds);
        self.record_rrl_limited(outcome);
    }

    fn record_rrl_limited(&self, outcome: &RequestOutcome) {
        if let Some(limited) = outcome.rrl {
            self.rrl_limited.add(
                1,
                &[
                    KeyValue::new("dns.rrl.category", limited.category.as_str()),
                    KeyValue::new("dns.rrl.action", limited.action.as_str()),
                    KeyValue::new(
                        "dns.rrl.log_only",
                        if limited.log_only { "true" } else { "false" },
                    ),
                ],
            );
        }
    }
}

/// Kernel-side fast-path counters produced by the XDP program.
///
/// One counter with a low-cardinality `dns.xdp.result` attribute; kernel-served
/// hits never reach [`DnsMetrics`], so keeping the instruments separate avoids a
/// sparse attribute set.
pub struct XdpMetrics {
    queries: Counter<u64>,
}

impl XdpMetrics {
    #[cfg(feature = "otlp")]
    pub(crate) fn new(meter: &Meter) -> Self {
        let queries = meter
            .u64_counter("dns.xdp.queries")
            .with_description("DNS queries classified by the XDP fast path")
            .with_unit("1")
            .build();
        Self { queries }
    }

    /// Record a per-result delta. Zero counts are skipped so an idle interval
    /// does not create an empty time series.
    pub fn record(&self, result: &'static str, count: u64) {
        if count == 0 {
            return;
        }
        self.queries
            .add(count, &[KeyValue::new("dns.xdp.result", result)]);
    }
}

/// Register the three stable Tokio runtime metrics; each export reads a fresh snapshot.
#[cfg(feature = "otlp")]
pub(crate) fn register_tokio_runtimes(
    meter: &Meter,
    runtimes: &[(&tokio::runtime::Handle, &'static str)],
) {
    let sources: Arc<[(KeyValue, tokio::runtime::RuntimeMetrics)]> = runtimes
        .iter()
        .map(|(handle, name)| (KeyValue::new("tokio.runtime.name", *name), handle.metrics()))
        .collect();

    runtime_gauge(
        meter,
        "tokio.runtime.workers",
        "Number of worker threads used by the runtime",
        Arc::clone(&sources),
        |metrics| metrics.num_workers() as u64,
    );
    runtime_gauge(
        meter,
        "tokio.runtime.alive_tasks",
        "Number of currently alive tasks in the runtime",
        Arc::clone(&sources),
        |metrics| metrics.num_alive_tasks() as u64,
    );
    runtime_gauge(
        meter,
        "tokio.runtime.global_queue_depth",
        "Number of tasks currently scheduled in the runtime's global queue",
        sources,
        |metrics| metrics.global_queue_depth() as u64,
    );
}

/// One instrument with one data point per runtime; a new runtime adds a series, not a name.
#[cfg(feature = "otlp")]
fn runtime_gauge(
    meter: &Meter,
    name: &'static str,
    description: &'static str,
    sources: Arc<[(KeyValue, tokio::runtime::RuntimeMetrics)]>,
    read: fn(&tokio::runtime::RuntimeMetrics) -> u64,
) {
    meter
        .u64_observable_gauge(name)
        .with_description(description)
        .with_unit("1")
        .with_callback(move |observer| {
            for (attribute, metrics) in sources.iter() {
                observer.observe(read(metrics), std::slice::from_ref(attribute));
            }
        })
        .build();
}

struct DnsMetricsMiddleware {
    metrics: Arc<DnsMetrics>,
}

impl Middleware for DnsMetricsMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        self.metrics.in_flight.add(1, &[]);
        MiddlewareAction::Continue
    }

    fn after_request(&self, request: &Request, duration_ms: u64, outcome: &RequestOutcome) {
        self.metrics.in_flight.add(-1, &[]);
        self.metrics.record(request, duration_ms, outcome);
    }
}

/// The four low-cardinality dimensions every query outcome is recorded under.
///
/// The common path hands OTel borrowed and ref-counted strings, so the attribute
/// set itself allocates nothing. Numeric-only `Unknown(n)` variants collapse to
/// one constant label: a client can pick any number, so keeping the number in a
/// metric attribute would make the series cardinality unbounded. Logs and spans
/// still carry the detailed spelling.
#[cfg(all(test, feature = "otlp"))]
fn outcome_attributes(request: &Request, outcome: &RequestOutcome) -> [KeyValue; 4] {
    OutcomeKey::new(request, outcome).attributes()
}

fn normalize_record_type(record_type: RecordType) -> RecordType {
    match record_type {
        RecordType::Unknown(_) => RecordType::Unknown(0),
        other => other,
    }
}

fn normalize_response_code(code: ResponseCode) -> ResponseCode {
    match code {
        ResponseCode::Unknown(_) => ResponseCode::Unknown(0),
        other => other,
    }
}

/// `dns.question.type` spelling: keep named variants, collapse numeric unknowns.
fn metric_record_type_name(record_type: RecordType) -> Cow<'static, str> {
    match record_type {
        RecordType::Unknown(_) => Cow::Borrowed("UNKNOWN"),
        _ => record_type_name(record_type),
    }
}

/// `dns.response.code` spelling: keep named variants, collapse numeric unknowns.
fn metric_response_code_name(code: ResponseCode) -> Cow<'static, str> {
    match code {
        ResponseCode::Unknown(_) => Cow::Borrowed("UNKNOWN"),
        _ => response_code_name(code),
    }
}

#[cfg(all(test, feature = "otlp"))]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::{Name, RecordType};
    use hickory_server::net::xfer::Protocol;
    use opentelemetry::metrics::MeterProvider as _;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    fn make_request() -> Request {
        make_request_with(RecordType::AAAA, Protocol::Udp)
    }

    fn make_request_with(query_type: RecordType, protocol: Protocol) -> Request {
        let mut message = Message::new(1, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(Name::from_str("example.com.").unwrap());
        query.set_query_type(query_type);
        message.add_query(query);
        let bytes = message.to_vec().unwrap();
        Request::from_bytes(
            bytes,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5353)),
            protocol,
        )
        .unwrap()
    }

    fn attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
        attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match &kv.value {
                opentelemetry::Value::String(value) => Some(value.as_str()),
                _ => None,
            })
    }

    #[test]
    fn attributes_contain_low_cardinality_dns_dimensions() {
        let request = make_request();
        let outcome = RequestOutcome::success(Some("native".into()), 2, None, None);

        let attributes = outcome_attributes(&request, &outcome);
        assert_eq!(attribute(&attributes, "dns.question.type"), Some("AAAA"));
        assert_eq!(attribute(&attributes, "network.protocol.name"), Some("udp"));
        assert_eq!(attribute(&attributes, "dns.response.code"), Some("NOERROR"));
        assert_eq!(attribute(&attributes, "dns.authority"), Some("native"));
        assert!(
            attributes
                .iter()
                .all(|kv| !kv.key.as_str().contains("question.name")),
            "qname must never be a metric attribute"
        );
    }

    #[test]
    fn response_codes_are_upper_case() {
        let request = make_request();
        let outcome = RequestOutcome::error(ResponseCode::ServFail);
        let attributes = outcome_attributes(&request, &outcome);
        assert_eq!(
            attribute(&attributes, "dns.response.code"),
            Some("SERVFAIL")
        );
        assert_eq!(attribute(&attributes, "dns.authority"), Some("none"));
    }

    #[test]
    fn unparseable_requests_still_produce_attributes() {
        let request = make_request();
        let outcome = RequestOutcome::error(ResponseCode::FormErr);
        let attributes = outcome_attributes(&request, &outcome);
        assert_eq!(attribute(&attributes, "dns.response.code"), Some("FORMERR"));
    }

    /// Pins the exact strings the four attributes carry for the common
    /// question/transport/response-code combinations.
    #[test]
    fn common_attribute_values_are_pinned() {
        let cases = [
            (
                RecordType::A,
                Protocol::Udp,
                ResponseCode::NoError,
                ("A", "udp", "NOERROR"),
            ),
            (
                RecordType::AAAA,
                Protocol::Udp,
                ResponseCode::NoError,
                ("AAAA", "udp", "NOERROR"),
            ),
            (
                RecordType::A,
                Protocol::Tcp,
                ResponseCode::NXDomain,
                ("A", "tcp", "NXDOMAIN"),
            ),
            (
                RecordType::AAAA,
                Protocol::Tcp,
                ResponseCode::ServFail,
                ("AAAA", "tcp", "SERVFAIL"),
            ),
        ];

        for (
            query_type,
            protocol,
            response_code,
            (expected_type, expected_protocol, expected_code),
        ) in cases
        {
            let request = make_request_with(query_type, protocol);
            let mut outcome = RequestOutcome::success(Some("native".into()), 1, None, None);
            outcome.response_code = response_code;

            let attributes = outcome_attributes(&request, &outcome);
            assert_eq!(
                attribute(&attributes, "dns.question.type"),
                Some(expected_type)
            );
            assert_eq!(
                attribute(&attributes, "network.protocol.name"),
                Some(expected_protocol)
            );
            assert_eq!(
                attribute(&attributes, "dns.response.code"),
                Some(expected_code)
            );
            assert_eq!(attribute(&attributes, "dns.authority"), Some("native"));
        }
    }

    /// Repeated outcomes reuse one pre-bound instrument set, and numeric
    /// `Unknown(n)` variants that collapse to the same label share it while
    /// exporting the exact same series as the unbound path.
    #[test]
    fn bound_outcomes_collapse_unknown_variants_and_keep_exported_labels() {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let (exporter, provider) = crate::test_util::metric_provider();
        let meter = provider.meter("test");
        let metrics = DnsMetrics::new(&meter);
        let first = make_request_with(RecordType::Unknown(65000), Protocol::Udp);
        let second = make_request_with(RecordType::Unknown(1234), Protocol::Udp);
        let outcome = RequestOutcome::success(Some("native".into()), 1, None, None);

        metrics.record(&first, 3, &outcome);
        metrics.record(&second, 3, &outcome);
        metrics.record(&first, 4, &outcome);

        assert_eq!(
            metrics.bound_outcomes.read().unwrap().len(),
            1,
            "collapsed UNKNOWN labels must share one bound attribute set"
        );
        provider.force_flush().expect("flush metrics");

        let exported = crate::test_util::exported_metrics(&exporter);
        fn find<'a>(
            exported: &'a [opentelemetry_sdk::metrics::data::ResourceMetrics],
            name: &str,
        ) -> &'a opentelemetry_sdk::metrics::data::Metric {
            exported
                .iter()
                .flat_map(|resource| resource.scope_metrics())
                .flat_map(|scope| scope.metrics())
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("{name} must be exported"))
        }

        let queries = find(&exported, "dns.queries");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = queries.data() else {
            panic!("dns.queries must be a u64 sum");
        };
        let points: Vec<_> = sum.data_points().collect();
        assert_eq!(points.len(), 1, "one series for the collapsed UNKNOWN type");
        assert_eq!(points[0].value(), 3);
        let attributes: Vec<KeyValue> = points[0].attributes().cloned().collect();
        assert_eq!(attribute(&attributes, "dns.question.type"), Some("UNKNOWN"));
        assert_eq!(attribute(&attributes, "network.protocol.name"), Some("udp"));
        assert_eq!(attribute(&attributes, "dns.response.code"), Some("NOERROR"));
        assert_eq!(attribute(&attributes, "dns.authority"), Some("native"));

        let duration = find(&exported, "dns.query.duration");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = duration.data() else {
            panic!("dns.query.duration must be an f64 histogram");
        };
        let points: Vec<_> = histogram.data_points().collect();
        assert_eq!(points.len(), 1, "one histogram series");
        assert_eq!(points[0].count(), 3);
    }

    #[test]
    fn bound_cache_caps_entries_and_keeps_recording_unbound() {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let (exporter, provider) = crate::test_util::metric_provider();
        let meter = provider.meter("test");
        let metrics = DnsMetrics::new(&meter);
        let request = make_request();
        let total = MAX_BOUND_OUTCOME_ATTRIBUTES + 2;

        for index in 0..total {
            let authority: Arc<str> = format!("authority-{index}").into();
            let outcome = RequestOutcome::success(Some(authority), 1, None, None);
            metrics.record(&request, 1, &outcome);
        }
        assert_eq!(
            metrics.bound_outcomes.read().unwrap().len(),
            MAX_BOUND_OUTCOME_ATTRIBUTES,
            "the bound cache must stop inserting at its cap"
        );

        provider.force_flush().expect("flush metrics");
        let exported = crate::test_util::exported_metrics(&exporter);
        let queries = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "dns.queries")
            .expect("dns.queries must be exported");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = queries.data() else {
            panic!("dns.queries must be a u64 sum");
        };
        let count: u64 = sum.data_points().map(|point| point.value()).sum();
        assert_eq!(count, total as u64);
        assert_eq!(
            sum.data_points().count(),
            total,
            "overflow entries must still export their unbound series"
        );
    }

    /// Rare named question types keep the derived spelling; numeric-only
    /// `Unknown(n)` variants collapse to one bounded metric label.
    #[test]
    fn rare_question_types_keep_the_debug_spelling() {
        let cases = [
            (RecordType::ANY, "ANY"),
            (RecordType::OPT, "OPT"),
            (RecordType::Unknown(65000), "UNKNOWN"),
            (RecordType::Unknown(1234), "UNKNOWN"),
            (RecordType::ZERO, "ZERO"),
        ];

        for (query_type, expected) in cases {
            let request = make_request_with(query_type, Protocol::Udp);
            let outcome = RequestOutcome::success(Some("native".into()), 0, None, None);
            let attributes = outcome_attributes(&request, &outcome);
            assert_eq!(attribute(&attributes, "dns.question.type"), Some(expected));
        }
    }

    /// Rare named response codes keep the upper-case spelling; numeric-only
    /// `Unknown(n)` variants collapse to one bounded metric label.
    #[test]
    fn rare_response_codes_keep_the_upper_case_debug_spelling() {
        let request = make_request();
        let cases = [
            // `ResponseCode` has an inherent `from(high, low)`, so name the
            // trait conversion for the numeric spelling.
            (<ResponseCode as From<u16>>::from(23), "BADCOOKIE"),
            (ResponseCode::Unknown(99), "UNKNOWN"),
            (ResponseCode::Unknown(1234), "UNKNOWN"),
        ];

        for (response_code, expected) in cases {
            let outcome = RequestOutcome::error(response_code);
            let attributes = outcome_attributes(&request, &outcome);
            assert_eq!(attribute(&attributes, "dns.response.code"), Some(expected));
        }
    }

    /// A request that does not carry exactly one question has neither a
    /// question type nor a transport to report — `request_info()` rejects it as
    /// a unit, discarding the transport it could still see — so both fall back
    /// to `"unknown"`.
    #[test]
    fn questionless_requests_fall_back_to_unknown() {
        let message = Message::new(1, MessageType::Query, OpCode::Query);
        let bytes = message.to_vec().unwrap();
        let request = Request::from_bytes(
            bytes,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5353)),
            Protocol::Tcp,
        )
        .unwrap();
        let outcome = RequestOutcome::error(ResponseCode::FormErr);

        let attributes = outcome_attributes(&request, &outcome);
        assert_eq!(attribute(&attributes, "dns.question.type"), Some("unknown"));
        assert_eq!(
            attribute(&attributes, "network.protocol.name"),
            Some("unknown")
        );
        assert_eq!(attribute(&attributes, "dns.response.code"), Some("FORMERR"));
        assert_eq!(attribute(&attributes, "dns.authority"), Some("none"));
    }

    #[test]
    fn xdp_counter_records_result_attributes() {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let (exporter, provider) = crate::test_util::metric_provider();
        let meter = provider.meter("test");
        let metrics = XdpMetrics::new(&meter);

        metrics.record("hit", 3);
        metrics.record("miss", 0);
        provider.force_flush().expect("flush metrics");

        let exported = crate::test_util::exported_metrics(&exporter);
        let metric = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "dns.xdp.queries")
            .expect("dns.xdp.queries must be exported");

        assert_eq!(metric.unit(), "1", "dns.xdp.queries must carry unit \"1\"");

        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("dns.xdp.queries must be a u64 sum");
        };
        let points: Vec<_> = sum.data_points().collect();
        assert_eq!(points.len(), 1, "zero counts must not create a time series");
        assert_eq!(points[0].value(), 3);

        let attributes: Vec<KeyValue> = points[0].attributes().cloned().collect();
        assert_eq!(attribute(&attributes, "dns.xdp.result"), Some("hit"));
    }

    #[test]
    fn tokio_runtime_gauges_are_exported_with_runtime_attribute() {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (exporter, provider) = crate::test_util::metric_provider();
        let meter = provider.meter("test");

        register_tokio_runtimes(&meter, &[(runtime.handle(), "dns")]);
        provider.force_flush().expect("flush metrics");

        let exported = crate::test_util::exported_metrics(&exporter);
        let metrics: Vec<_> = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .collect();

        let assert_gauge = |name: &str| -> u64 {
            let metric = metrics
                .iter()
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("{name} must be exported"));
            assert_eq!(metric.unit(), "1", "{name} must carry unit \"1\"");
            let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data() else {
                panic!("{name} must be a u64 gauge");
            };
            let points: Vec<_> = gauge.data_points().collect();
            assert_eq!(points.len(), 1, "{name} must have one point per runtime");
            let attributes: Vec<KeyValue> = points[0].attributes().cloned().collect();
            assert_eq!(
                attribute(&attributes, "tokio.runtime.name"),
                Some("dns"),
                "{name} must carry the runtime attribute"
            );
            points[0].value()
        };

        let workers = assert_gauge("tokio.runtime.workers");
        assert_gauge("tokio.runtime.alive_tasks");
        assert_gauge("tokio.runtime.global_queue_depth");
        assert_eq!(
            workers, 2,
            "num_workers must report the configured worker count"
        );
    }
}
