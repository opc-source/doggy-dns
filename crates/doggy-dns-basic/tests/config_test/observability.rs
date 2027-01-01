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

#[test]
fn observability_log_format_accepts_text_and_json_case_insensitively() {
    for (enabled, format) in [
        (false, None),
        (true, None),
        (true, Some("text")),
        (true, Some("json")),
        (true, Some("TEXT")),
        (true, Some("Json")),
        (false, Some("JSON")),
    ] {
        let format_line = format
            .map(|value| format!("log_format = \"{value}\"\n"))
            .unwrap_or_default();
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = {enabled}
endpoint = "http://127.0.0.1:4318"
{format_line}
[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
        validate_config(&config)
            .unwrap_or_else(|error| panic!("format {format:?} enabled={enabled}: {error}"));
    }
}

#[test]
fn observability_invalid_log_format_fails_validation() {
    for (enabled, format) in [
        (true, "yaml"),
        (true, ""),
        (true, " json "),
        (false, "jsonl"),
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = {enabled}
endpoint = "http://127.0.0.1:4318"
log_format = "{format}"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
        let error = validate_config(&config)
            .expect_err("invalid log_format must fail validation")
            .to_string();
        assert!(
            error.contains("log_format"),
            "format {format:?} enabled={enabled}: {error}"
        );
    }
}

/// The reference block in `docs/observability.md` is what operators copy.
/// Keep it free of fields that validation rejects (blank `service_name` or
/// `basic_auth`) and parseable with export enabled.
#[test]
fn observability_docs_reference_sample_validates_with_export_enabled() {
    let docs = include_str!("../../../../docs/observability.md");
    let reference = docs
        .split_once("## Configuration reference")
        .expect("observability docs have a Configuration reference")
        .1;
    let sample = reference
        .split_once("```toml")
        .expect("reference has a toml block")
        .1
        .split_once("```")
        .expect("toml block closes")
        .0;
    let toml_str = format!(
        "[server]\nlisten_addr = \"127.0.0.1\"\nport = 53\n{sample}\n\
         [[plugins]]\nname = \"system\"\nkind = \"native\"\nenabled = true\n"
    );
    let mut config: DoggyDnsConfig = toml::from_str(&toml_str).expect("docs sample parses");
    config.observability.enabled = true;
    validate_config(&config).expect("docs observability sample must pass validation when enabled");
}

#[test]
fn observability_blank_service_name_and_basic_auth_fail_validation() {
    for (field, line) in [
        ("service_name", "service_name = \"\""),
        (
            "basic_auth",
            "basic_auth = { username = \"\", password = \"\" }",
        ),
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[observability]
enabled = true
endpoint = "http://127.0.0.1:4318"
{line}

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
        let error = validate_config(&config)
            .expect_err("blank observability values must fail validation")
            .to_string();
        assert!(error.contains(field), "expected {field} error: {error}");
    }
}
