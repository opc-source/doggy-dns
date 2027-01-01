use super::*;

#[test]
fn parse_observability_config() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
backend = "otel-collector"
endpoint = "http://127.0.0.1:4318"
service_name = "dns-edge"
environment = "staging"
headers = { "stream-name" = "edge" }
basic_auth = { username = "user", password = "secret" }
resource_attributes = { "service.namespace" = "dns" }

[observability.logs]
enabled = true
level = "info"
stdout = false

[observability.metrics]
enabled = true
interval_secs = 30
temporality = "delta"
per_zone_sql = false

[observability.traces]
enabled = true
sample_ratio = 0.25
max_queue_size = 4096
max_export_batch_size = 256
scheduled_delay_ms = 1000

[observability.profiles]
enabled = true
interval_secs = 120
duration_secs = 15
frequency_hz = 199

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let observability = &config.observability;

    assert!(observability.enabled);
    assert_eq!(
        observability.backend,
        doggy_dns_basic::ObservabilityBackend::OtelCollector
    );
    assert_eq!(observability.endpoint, "http://127.0.0.1:4318");
    assert_eq!(observability.service_name.as_deref(), Some("dns-edge"));
    assert_eq!(observability.environment.as_deref(), Some("staging"));
    assert_eq!(observability.headers.get("stream-name").unwrap(), "edge");
    assert_eq!(observability.basic_auth.as_ref().unwrap().username, "user");
    assert_eq!(
        observability
            .resource_attributes
            .get("service.namespace")
            .unwrap(),
        "dns"
    );

    assert!(observability.logs.enabled);
    assert_eq!(observability.logs.level, "info");
    assert!(!observability.logs.stdout);

    assert_eq!(observability.metrics.interval_secs, 30);
    assert!(!observability.metrics.per_zone_sql);
    assert_eq!(
        observability.metrics.temporality,
        doggy_dns_basic::MetricsTemporality::Delta
    );

    assert!((observability.traces.sample_ratio - 0.25).abs() < f64::EPSILON);
    assert_eq!(observability.traces.max_queue_size, 4096);
    assert_eq!(observability.traces.max_export_batch_size, 256);
    assert_eq!(observability.traces.scheduled_delay_ms, 1000);

    assert!(observability.profiles.enabled);
    assert_eq!(observability.profiles.interval_secs, 120);
    assert_eq!(observability.profiles.duration_secs, 15);
    assert_eq!(observability.profiles.frequency_hz, 199);

    assert!(validate_config(&config).is_ok());
}

#[test]
fn observability_defaults_are_disabled() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let observability = &config.observability;

    assert!(!observability.enabled);
    assert_eq!(
        observability.backend,
        doggy_dns_basic::ObservabilityBackend::OpenObserve
    );
    assert_eq!(
        observability.backend.default_endpoint(),
        Some("http://127.0.0.1:5080/api/default")
    );
    assert!(observability.logs.enabled);
    assert_eq!(observability.logs.level, "info");
    assert!(observability.logs.stdout);
    assert_eq!(observability.metrics.interval_secs, 15);
    assert!(
        observability.metrics.per_zone_sql,
        "per-zone SQL series default on"
    );
    assert!((observability.traces.sample_ratio - 0.05).abs() < f64::EPSILON);
    assert_eq!(observability.traces.max_queue_size, 8192);
    assert!(!observability.profiles.enabled);
    assert_eq!(observability.profiles.frequency_hz, 99);
}

#[test]
fn observability_without_any_signal_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true

[observability.logs]
enabled = false

[observability.metrics]
enabled = false

[observability.traces]
enabled = false

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("no signal"), "unexpected error: {error}");
}

#[test]
fn observability_invalid_sample_ratio_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default"

[observability.traces]
sample_ratio = 1.5

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("sample_ratio"), "unexpected error: {error}");
}

#[test]
fn observability_base_endpoint_with_signal_path_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default/v1/logs"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(
        error.contains("must not include /v1/logs"),
        "unexpected error: {error}"
    );
}

#[test]
fn observability_invalid_log_level_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default"

[observability.logs]
level = "verbose"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("logs.level"), "unexpected error: {error}");
}

#[test]
fn observability_profiles_duration_exceeding_interval_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default"

[observability.profiles]
enabled = true
interval_secs = 10
duration_secs = 20

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("duration_secs"), "unexpected error: {error}");
}

#[test]
fn observability_trace_batch_larger_than_queue_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default"

[observability.traces]
max_queue_size = 128
max_export_batch_size = 256

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(
        error.contains("max_export_batch_size"),
        "unexpected error: {error}"
    );
}

#[test]
fn observability_debug_redacts_header_values_and_password() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default"
headers = { "stream-name" = "top-secret-stream" }
basic_auth = { username = "user", password = "top-secret-password" }
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let debug = format!("{:?}", config.observability);

    assert!(!debug.contains("top-secret-stream"));
    assert!(!debug.contains("top-secret-password"));
    assert!(debug.contains("stream-name"));
}

#[test]
fn plugin_debug_redacts_database_url() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/secret-zones.db"
zones = ["example.com."]
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let debug = format!("{:?}", config.plugins[0]);

    assert!(!debug.contains("secret-zones.db"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn observability_base_endpoint_with_query_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:5080/api/default?token=secret"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("query string"), "unexpected error: {error}");
}

#[test]
fn observability_endpoint_with_userinfo_fails_validation_without_echoing_it() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://user:secret@127.0.0.1:4318"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(error.contains("userinfo"), "unexpected error: {error}");
    assert!(
        !error.contains("secret"),
        "error echoed credentials: {error}"
    );
}

#[test]
fn observability_protocol_field_is_rejected() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
protocol = "http/protobuf"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let error = toml::from_str::<DoggyDnsConfig>(toml_str)
        .expect_err("the removed protocol field must be rejected as unknown");
    assert!(
        error.to_string().contains("protocol"),
        "unexpected error: {error}"
    );
}
