#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::{
    AnyPolicy, DoggyDnsConfig, PluginConfig, PluginKind, XdpAttachMode, XdpHookMode,
    XdpRefreshMode, load_config, validate_config,
};

#[test]
fn parse_full_config() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
tcp_timeout = 10

[server.tls]
enabled = true
port = 853
cert_path = "/path/to/cert.pem"
key_path = "/path/to/key.pem"

[server.https]
enabled = false
port = 443
cert_path = "/path/to/cert.pem"
key_path = "/path/to/key.pem"

[middleware]
logging = true

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos.local."]
max_ttl = 6

[[plugins]]
name = "system"
kind = "native"
enabled = true
cache_size = 256
min_ttl = 10
max_ttl = 300

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53", "1.1.1.1:53"]
cache_size = 1024
min_ttl = 30
max_ttl = 600

[config]
source = "local"

[rrl]
enabled = true
positive_per_second = 3
window_secs = 10
slip = 1
ipv4_prefix_len = 20
exempt_clients = ["10.0.0.0/8"]
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();

    assert_eq!(config.server.listen_addr, "0.0.0.0");
    assert_eq!(config.server.port, 53);
    assert_eq!(config.server.tcp_timeout, 10);

    let tls = config.server.tls.as_ref().unwrap();
    assert!(tls.enabled);
    assert_eq!(tls.port, 853);

    let https = config.server.https.as_ref().unwrap();
    assert!(!https.enabled);

    assert!(config.middleware.logging);

    assert_eq!(config.plugins.len(), 3);

    let PluginConfig::Nacos(nacos) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(config.plugins[0].kind(), PluginKind::Nacos);
    assert!(nacos.enabled);
    assert_eq!(nacos.server_addr.as_deref(), Some("127.0.0.1:8848"));
    assert_eq!(nacos.ttl(), 6);

    let PluginConfig::Native(native) = &config.plugins[1] else {
        panic!("expected native plugin");
    };
    assert_eq!(config.plugins[1].kind(), PluginKind::Native);
    assert_eq!(native.cache_size(), 256);
    assert_eq!(native.min_ttl(), 10);
    assert_eq!(native.max_ttl(), 300);

    let PluginConfig::Forward(forward) = &config.plugins[2] else {
        panic!("expected forward plugin");
    };
    assert_eq!(config.plugins[2].kind(), PluginKind::Forward);
    let upstream = forward.upstream.as_ref().unwrap();
    assert_eq!(upstream.len(), 2);
    assert_eq!(upstream[0], "8.8.8.8:53");

    assert!(config.rrl.enabled);
    assert_eq!(config.rrl.positive_per_second, 3);
    assert_eq!(config.rrl.window_secs, 10);
    assert_eq!(config.rrl.slip, 1);
    assert_eq!(config.rrl.ipv4_prefix_len, 20);
    assert_eq!(config.rrl.exempt_clients, vec!["10.0.0.0/8"]);
    assert_eq!(
        config.rrl.nodata_per_second, 5,
        "an omitted RRL field keeps its default"
    );
}

#[test]
fn nacos_record_ttl_reads_max_ttl() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin("")).expect("parse failed");
    let PluginConfig::Nacos(nacos) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(
        nacos.ttl(),
        6,
        "an omitted max_ttl keeps the registry-friendly default"
    );

    let config: DoggyDnsConfig =
        toml::from_str(&nacos_plugin("max_ttl = 12")).expect("parse failed");
    let PluginConfig::Nacos(nacos) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(nacos.ttl(), 12);
    validate_config(&config).expect("nacos accepts max_ttl");

    let error = toml::from_str::<DoggyDnsConfig>(&nacos_plugin("min_ttl = 10"))
        .expect_err("a registry answer has no TTL floor field");
    assert!(error.to_string().contains("min_ttl"), "{error}");
}

#[test]
fn dns_port_must_be_nonzero_while_control_can_use_an_ephemeral_port() {
    let mut config: DoggyDnsConfig = toml::from_str(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 0

[control]
enabled = true
port = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#,
    )
    .expect("parse config");
    for enabled in [true, false] {
        config.xdp.enabled = enabled;
        let err = validate_config(&config).expect_err("zero DNS port");
        assert!(err.to_string().contains("server.port"), "{err}");
    }
    for port in [1, u16::MAX] {
        config.server.port = port;
        validate_config(&config).expect("valid DNS port");
    }
}

#[test]
fn parse_minimal_config() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.server.port, 53);
    assert!(config.plugins.is_empty());
    assert!(!config.middleware.logging);
}

#[test]
fn defaults_for_optional_fields() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 5353
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.server.tcp_timeout, 10);
    assert!(config.server.tls.is_none());
    assert!(config.server.https.is_none());
    assert_eq!(config.delivery.source, doggy_dns_basic::Source::Local);
    assert!(!config.rrl.enabled);
}

#[test]
fn invalid_plugin_kind_fails() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "unknown_plugin"
enabled = true
"#;

    let result: Result<DoggyDnsConfig, _> = toml::from_str(toml_str);
    assert!(result.is_err());
}

#[test]
fn worker_threads_parses_when_specified() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
worker_threads = 4
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.server.worker_threads, 4);
}

#[test]
fn worker_threads_defaults_to_one() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.server.worker_threads, 1);
}

#[test]
fn worker_threads_zero_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
worker_threads = 0
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("worker_threads must be greater than 0")
    );
}

#[test]
fn tls_enabled_nonexistent_cert_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[server.tls]
enabled = true
cert_path = "/nonexistent/cert.pem"
key_path = "/nonexistent/key.pem"
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("TLS cert_path does not exist")
    );
}

#[test]
fn tls_enabled_nonexistent_key_fails_validation() {
    // Use Cargo.toml as a file that actually exists for the cert
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[server.tls]
enabled = true
cert_path = "Cargo.toml"
key_path = "/nonexistent/key.pem"
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("TLS key_path does not exist")
    );
}

#[test]
fn https_enabled_nonexistent_cert_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[server.https]
enabled = true
cert_path = "/nonexistent/cert.pem"
key_path = "/nonexistent/key.pem"
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("HTTPS cert_path does not exist")
    );
}

#[test]
fn tls_disabled_nonexistent_cert_passes_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[server.tls]
enabled = false
cert_path = "/nonexistent/cert.pem"
key_path = "/nonexistent/key.pem"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_ok());
}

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
fn invalid_server_listen_addr_fails_validation_with_the_field_name() {
    let toml_str = r#"
[server]
listen_addr = "not-an-ip"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).unwrap_err().to_string();
    assert!(
        error.contains("server.listen_addr"),
        "unexpected error: {error}"
    );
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
fn parse_xdp_config_defaults() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    assert!(!config.xdp.enabled);
    assert_eq!(config.xdp.interface, "");
    assert_eq!(config.xdp.cache_size, 65536);
    assert_eq!(config.xdp.positive_ttl, 30);
    assert_eq!(config.xdp.negative_ttl, 30);
    assert_eq!(config.xdp.refresh_mode, XdpRefreshMode::Stale);
    assert_eq!(config.xdp.refresh_lease_secs, 2);
    assert_eq!(config.xdp.attach_mode, XdpAttachMode::Auto);
    assert_eq!(config.xdp.hook_mode, XdpHookMode::Auto);
    assert_eq!(config.xdp.pin_path, "/sys/fs/bpf/doggy-dns/dns_cache");
}

#[test]
fn parse_xdp_config_custom() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
interface = "eth0"
cache_size = 32768
positive_ttl = 45
negative_ttl = 60
refresh_mode = "off"
refresh_lease_secs = 9
attach_mode = "manual"
pin_path = "/sys/fs/bpf/custom/dns_cache"
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    assert!(config.xdp.enabled);
    assert_eq!(config.xdp.interface, "eth0");
    assert_eq!(config.xdp.cache_size, 32768);
    assert_eq!(config.xdp.positive_ttl, 45);
    assert_eq!(config.xdp.negative_ttl, 60);
    assert_eq!(config.xdp.refresh_mode, XdpRefreshMode::Off);
    assert_eq!(config.xdp.refresh_lease_secs, 9);
    assert_eq!(config.xdp.attach_mode, XdpAttachMode::Manual);
    assert_eq!(config.xdp.hook_mode, XdpHookMode::Auto);
    assert_eq!(config.xdp.pin_path, "/sys/fs/bpf/custom/dns_cache");
}

#[test]
fn parse_xdp_hook_mode_native() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
hook_mode = "native"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    assert_eq!(config.xdp.hook_mode, XdpHookMode::Native);
    validate_config(&config).expect("native hook with auto attach is valid");
}

#[test]
fn parse_xdp_invalid_hook_mode_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
hook_mode = "generic"
"#;
    let err = toml::from_str::<DoggyDnsConfig>(toml).unwrap_err();
    assert!(
        err.to_string().contains("unknown variant"),
        "invalid hook mode must fail at parse time: {err}"
    );
}

#[test]
fn validate_xdp_native_hook_with_manual_attach_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
attach_mode = "manual"
hook_mode = "native"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("hook_mode") && message.contains("attach_mode"),
        "error should name both fields: {message}"
    );
}

#[test]
fn validate_xdp_hook_conflict_rejected_even_when_disabled() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = false
attach_mode = "manual"
hook_mode = "native"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(
        err.to_string().contains("hook_mode"),
        "disabled xdp must still reject a manual/native conflict: {err}"
    );
}

#[test]
fn resolver_cache_size_zero_is_rejected() {
    for kind in ["native", "forward"] {
        let extra = if kind == "forward" {
            "upstream = ['127.0.0.1:9']\n"
        } else {
            ""
        };
        let toml = format!(
            "[server]\nlisten_addr = \"127.0.0.1\"\nport = 53\n\n[[plugins]]\n\
             name = \"resolver\"\nkind = \"{kind}\"\nenabled = true\n{extra}cache_size = 0\n"
        );
        let config: DoggyDnsConfig = toml::from_str(&toml).expect("parse failed");
        let error = validate_config(&config).expect_err("zero cache_size must fail");
        assert!(error.to_string().contains("cache_size"), "{kind}: {error}");
    }
}

#[test]
fn validate_xdp_cache_size_zero_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
cache_size = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("cache_size"));
}

#[test]
fn validate_xdp_positive_ttl_zero_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
positive_ttl = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("positive_ttl"));
}

#[test]
fn validate_xdp_negative_ttl_zero_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
negative_ttl = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("negative_ttl"));
}

#[test]
fn parse_xdp_invalid_attach_mode_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
attach_mode = "invalid"
"#;
    let err = toml::from_str::<DoggyDnsConfig>(toml).unwrap_err();
    assert!(
        err.to_string().contains("unknown variant"),
        "invalid attach mode must fail at parse time: {err}"
    );
}

#[test]
fn parse_xdp_invalid_refresh_mode_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
refresh_mode = "refresh"
"#;
    let err = toml::from_str::<DoggyDnsConfig>(toml).unwrap_err();
    assert!(
        err.to_string().contains("unknown variant"),
        "invalid mode must fail at parse time: {err}"
    );
}

#[test]
fn validate_xdp_stale_refresh_lease_zero_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
refresh_mode = "stale"
refresh_lease_secs = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("refresh_lease_secs"));
}

#[test]
fn validate_xdp_stale_refresh_lease_too_large_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
refresh_mode = "stale"
refresh_lease_secs = 3601

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("refresh_lease_secs"));
}

#[test]
fn validate_xdp_off_refresh_lease_zero_allowed() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
refresh_mode = "off"
refresh_lease_secs = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    validate_config(&config).expect("off mode ignores the lease");
}

#[test]
fn validate_xdp_pin_path_not_under_bpffs_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
pin_path = "/tmp/dns_cache"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(err.to_string().contains("pin_path"));
}

/// bpffs refuses to pin an object whose name contains a dot: the loader's
/// `BPF_OBJ_PIN` fails with `EPERM`, so a dotted path is a start that cannot
/// work. Catching it here turns a kernel rejection at attach time into a config
/// error that names the field.
#[test]
fn validate_xdp_pin_path_with_dot_rejected() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = true
pin_path = "/sys/fs/bpf/doggy-dns/dns_cache.v1"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    let err = validate_config(&config).unwrap_err();
    assert!(
        err.to_string().contains("pin_path"),
        "error should name the field: {err}"
    );
}

#[test]
fn validate_xdp_disabled_skips_validation() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = false
cache_size = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    validate_config(&config).expect("disabled XDP should skip validation");
}

#[test]
fn control_defaults_to_disabled_loopback_19090() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert!(!config.control.enabled);
    assert_eq!(config.control.listen_addr, "127.0.0.1");
    assert_eq!(config.control.port, 19090);
    assert!(config.control.token.is_none());
    assert_eq!(config.control.endpoints, ["mcp", "healthz", "readyz"]);
}

#[test]
fn control_config_parses_token_endpoints_and_allowed_hosts() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
listen_addr = "0.0.0.0"
port = 19091
token = "secret"
allowed_hosts = ["dns-node-1", "10.0.0.5:19091"]
endpoints = ["healthz", "readyz"]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert!(config.control.enabled);
    assert_eq!(config.control.port, 19091);
    assert_eq!(config.control.token.as_deref(), Some("secret"));
    assert_eq!(config.control.allowed_hosts.len(), 2);
    assert_eq!(config.control.endpoints, ["healthz", "readyz"]);
}

#[test]
fn validate_accepts_ipv6_control_address() {
    for listen_addr in ["::1", "[::1]"] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
listen_addr = "{listen_addr}"
port = 19090

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
        validate_config(&config).expect("IPv6 control.listen_addr should validate");
    }
}

/// A control port bound to loopback is reachable from the local browser, so an
/// operator who does not name the hosts gets the narrow loopback set rather
/// than `Host`-unrestricted `/mcp`. An explicit empty list is the documented
/// opt-out and must stay empty.
#[test]
fn control_allowed_hosts_default_to_loopback_and_empty_opts_out() {
    let defaulted: DoggyDnsConfig = toml::from_str(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
"#,
    )
    .expect("parse config");
    assert_eq!(
        defaulted.control.allowed_hosts,
        ["localhost", "127.0.0.1", "::1"],
        "an unset allowed_hosts must default to the loopback names"
    );

    let unrestricted: DoggyDnsConfig = toml::from_str(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
allowed_hosts = []
"#,
    )
    .expect("parse config");
    assert!(
        unrestricted.control.allowed_hosts.is_empty(),
        "an explicit empty list must stay empty (any Host accepted)"
    );
}

#[test]
fn validate_rejects_invalid_control_address() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
listen_addr = "not an ip"
port = 19090

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let err = validate_config(&config).unwrap_err().to_string();
    assert!(
        err.contains("control.listen_addr"),
        "unexpected error: {err}"
    );
}

fn control_endpoints_err(endpoints: &str) -> String {
    let toml_str = format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
endpoints = {endpoints}

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
    validate_config(&config).unwrap_err().to_string()
}

#[test]
fn validate_rejects_unknown_control_endpoint() {
    let err = control_endpoints_err(r#"["mcp", "metrics"]"#);
    assert!(err.contains("control.endpoints"), "unexpected error: {err}");
    assert!(
        err.contains("metrics"),
        "error should name the bad value: {err}"
    );
}

#[test]
fn validate_rejects_empty_control_endpoints() {
    let err = control_endpoints_err("[]");
    assert!(err.contains("control.endpoints"), "unexpected error: {err}");
}

#[test]
fn validate_rejects_duplicate_control_endpoints() {
    let err = control_endpoints_err(r#"["mcp", "mcp"]"#);
    assert!(err.contains("control.endpoints"), "unexpected error: {err}");
}

#[test]
fn validate_skips_endpoint_checks_when_control_disabled() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = false
endpoints = []

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    validate_config(&config).expect("disabled control should skip validation");
}

fn validation_error(toml_str: &str) -> String {
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    validate_config(&config).unwrap_err().to_string()
}

#[test]
fn validate_rejects_config_without_plugins() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#,
    );
    assert!(
        err.contains("at least one plugin must be enabled"),
        "unexpected error: {err}"
    );
}

#[test]
fn validate_rejects_plugins_when_all_disabled() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = false
"#,
    );
    assert!(
        err.contains("at least one plugin must be enabled"),
        "unexpected error: {err}"
    );
}

#[test]
fn validate_nacos_requires_connection_fields_even_when_disabled() {
    for enabled in [true, false] {
        let mut raw = nacos_plugin("").replace("enabled = true", &format!("enabled = {enabled}"));
        raw.push_str("\n[[plugins]]\nname='system'\nkind='native'\n");
        let valid: DoggyDnsConfig = toml::from_str(&raw).expect("parse Nacos config");
        validate_config(&valid).expect("all connection fields supplied");
        for field in ["server_addr", "namespace", "group"] {
            let line = raw
                .lines()
                .find(|line| line.starts_with(field))
                .expect("fixture field");
            for replacement in [
                String::new(),
                format!("{field} = ''"),
                format!("{field} = '   '"),
            ] {
                let err = validation_error(&raw.replace(line, &replacement));
                assert!(
                    err.contains(&format!("plugins[0] (nacos).{field}")),
                    "{err}"
                );
            }
        }
    }
}

/// One enabled nacos plugin with the fields validation requires, plus `extra`
/// lines inside its block.
fn nacos_plugin(extra: &str) -> String {
    format!(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos.local."]
{extra}
"#
    )
}

#[test]
fn nacos_service_pattern_is_optional() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin("")).expect("parse failed");
    let PluginConfig::Nacos(plugin) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };

    assert_eq!(plugin.service_pattern, None);
    validate_config(&config).expect("the defaults must validate");
}

#[test]
fn nacos_service_pattern_parses_when_specified() {
    let config: DoggyDnsConfig =
        toml::from_str(&nacos_plugin(r#"service_pattern = "order-.*""#)).expect("parse failed");

    let PluginConfig::Nacos(plugin) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(plugin.service_pattern.as_deref(), Some("order-.*"));
}

#[test]
fn nacos_max_subscriptions_defaults_and_parses() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin("")).expect("parse failed");
    let PluginConfig::Nacos(plugin) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(plugin.max_subscriptions, None);
    assert_eq!(plugin.max_subscriptions(), 65_536);
    validate_config(&config).expect("the default must validate");

    let config: DoggyDnsConfig =
        toml::from_str(&nacos_plugin("max_subscriptions = 128")).expect("parse failed");
    let PluginConfig::Nacos(plugin) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(plugin.max_subscriptions, Some(128));
    assert_eq!(plugin.max_subscriptions(), 128);
    validate_config(&config).expect("a positive limit must validate");
}

#[test]
fn validate_nacos_rejects_zero_max_subscriptions() {
    let err = validation_error(&nacos_plugin("max_subscriptions = 0"));
    assert!(err.contains("max_subscriptions"), "unexpected error: {err}");
}

#[test]
fn non_nacos_plugin_rejects_max_subscriptions_at_parse_time() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = true
max_subscriptions = 8
"#;
    let err = toml::from_str::<DoggyDnsConfig>(toml_str).expect_err("nacos-only field");
    assert!(err.to_string().contains("max_subscriptions"), "{err}");
    assert!(err.to_string().contains("unknown field"), "{err}");
}

#[test]
fn validate_nacos_rejects_blank_service_pattern() {
    let err = validation_error(&nacos_plugin("service_pattern = \"   \""));

    assert!(err.contains("service_pattern"), "unexpected error: {err}");
}

/// Unknown keys are rejected at parse time: a typo that would otherwise be
/// silently ignored must fail start-up.
#[test]
fn nacos_config_rejects_an_unknown_key() {
    let error = toml::from_str::<DoggyDnsConfig>(&nacos_plugin("rescan_interval_secs = 0"))
        .expect_err("an unknown field must fail parsing");

    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn validate_nacos_rejects_malformed_zone() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos..local."]
"#,
    );
    assert!(err.contains("zones[0]"), "unexpected error: {err}");
}

#[test]
fn validate_nacos_accepts_trailing_dot_zone() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos.local."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    validate_config(&config).expect("trailing-dot zone should be accepted");
}

#[test]
fn validate_nacos_rejects_duplicate_zones() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["Nacos.Local."]

[[plugins]]
name = "services-second"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8849"
namespace = "public"
group = "OTHER_GROUP"
zones = ["nacos.local."]
"#,
    );
    assert!(err.contains("already owned"), "unexpected error: {err}");
}

#[test]
fn nacos_nameservers_parse_when_specified() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin(
        r#"nameservers = ["ns1.example.com.", "ns2.example.com"]"#,
    ))
    .expect("parse failed");

    let PluginConfig::Nacos(plugin) = &config.plugins[0] else {
        panic!("expected nacos plugin");
    };
    assert_eq!(plugin.nameservers, ["ns1.example.com.", "ns2.example.com"]);
    validate_config(&config).expect("valid nameservers must validate");
}

#[test]
fn validate_nacos_rejects_malformed_nameserver() {
    let err = validation_error(&nacos_plugin(r#"nameservers = ["ns1..example.com"]"#));

    assert!(err.contains("nameservers"), "unexpected error: {err}");
}

#[test]
fn validate_nacos_rejects_duplicate_nameservers() {
    let err = validation_error(&nacos_plugin(
        r#"nameservers = ["ns1.example.com", "NS1.example.com."]"#,
    ));

    assert!(err.contains("duplicates"), "unexpected error: {err}");
}

#[test]
fn non_nacos_plugin_rejects_nameservers_at_parse_time() {
    for (kind, extra) in [
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8:53\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
    ] {
        let raw = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
enabled = true
{extra}
nameservers = ["ns1.example.com."]
"#
        );
        let err = toml::from_str::<DoggyDnsConfig>(&raw).expect_err("nameservers are nacos-only");
        assert!(err.to_string().contains("nameservers"), "{kind}: {err}");
        assert!(err.to_string().contains("unknown field"), "{kind}: {err}");
    }
}

#[test]
fn plugin_authoritative_defaults_to_true() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin("")).expect("parse failed");
    assert!(config.plugins[0].authoritative());

    let config: DoggyDnsConfig = toml::from_str(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#,
    )
    .expect("parse failed");
    assert!(config.plugins[0].authoritative());
}

#[test]
fn validate_accepts_authoritative_false_on_zone_owners() {
    let config: DoggyDnsConfig =
        toml::from_str(&nacos_plugin("authoritative = false")).expect("parse failed");
    assert!(!config.plugins[0].authoritative());
    validate_config(&config).expect("an overlay nacos plugin must validate");

    let config: DoggyDnsConfig = toml::from_str(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/zones.db"
zones = ["example.com."]
authoritative = false
"#,
    )
    .expect("parse failed");
    assert!(!config.plugins[0].authoritative());
    validate_config(&config).expect("an overlay sql plugin must validate");
}

#[test]
fn validate_accepts_authoritative_on_resolvers() {
    for (kind, extra) in [
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8:53\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
    ] {
        for value in [true, false] {
            let config: DoggyDnsConfig = toml::from_str(&format!(
                r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
enabled = true
{extra}authoritative = {value}
"#
            ))
            .expect("parse failed");
            assert_eq!(
                config.plugins[0].authoritative(),
                value,
                "the resolver's explicit mode must be recorded"
            );
            validate_config(&config)
                .expect("a resolver may choose whether its negatives are final");
        }
    }
}

#[test]
fn validate_forward_requires_upstream() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
"#,
    );
    assert!(err.contains("upstream"), "unexpected error: {err}");
    assert!(err.contains("required"), "unexpected error: {err}");
}

#[test]
fn validate_forward_rejects_empty_upstream() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = []
"#,
    );
    assert!(err.contains("upstream"), "unexpected error: {err}");
}

#[test]
fn validate_forward_rejects_invalid_upstream() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["dns.google"]
"#,
    );
    assert!(err.contains("upstream"), "unexpected error: {err}");
}

#[test]
fn validate_forward_accepts_ip_and_ip_port() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["8.8.8.8", "1.1.1.1:5353", "2001:4860:4860::8888", "[2001:4860:4860::8844]:53"]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    validate_config(&config).expect("IP and IP:port upstreams should be accepted");
}

#[test]
fn validate_resolvers_accept_an_empty_or_root_zone_list() {
    for (kind, extra) in [
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
    ] {
        for zones in ["zones = []\n", "zones = [\".\"]\n"] {
            let toml_str = format!(
                r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
enabled = true
{extra}{zones}"#
            );
            let config: DoggyDnsConfig = toml::from_str(&toml_str).expect("parse failed");
            validate_config(&config).unwrap_or_else(|error| panic!("{kind} `{zones}`: {error}"));
        }
    }
}

#[test]
fn validate_rejects_a_zone_without_a_trailing_dot() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = true
zones = ["example.com"]
"#,
    );
    assert!(err.contains("zones[0]"), "unexpected error: {err}");
    assert!(
        err.contains("must end with '.'"),
        "the trailing dot must be named: {err}"
    );
}

#[test]
fn validate_resolver_rejects_min_ttl_above_max_ttl() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "system"
kind = "native"
enabled = true
min_ttl = 300
max_ttl = 10
"#,
    );
    assert!(err.contains("min_ttl"), "unexpected error: {err}");
}

#[test]
fn load_config_expands_env_but_returns_raw_content() {
    let path = std::env::temp_dir().join(format!("doggy-dns-env-test-{}.toml", std::process::id()));
    std::fs::write(
        &path,
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[observability]
service_name = "${PATH}"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#,
    )
    .unwrap();

    let loaded = load_config(&path).unwrap();
    assert_eq!(loaded.path, path);
    let config = loaded.config;
    let raw = loaded.raw;
    std::fs::remove_file(&path).ok();

    let expected = std::env::var("PATH").unwrap();
    assert_eq!(
        config.observability.service_name.as_deref(),
        Some(expected.as_str())
    );
    assert!(
        raw.contains("${PATH}"),
        "raw content must stay unexpanded for MCP redaction"
    );
}

#[test]
fn validate_skips_disabled_plugin_zones() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "services"
kind = "nacos"
enabled = false
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["not a zone"]

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    validate_config(&config).expect("disabled plugin zones should not be validated");
}

#[test]
fn rotate_answers_defaults_to_true() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    assert!(config.response.rotate_answers);
}

#[test]
fn rotate_answers_parses_when_specified() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[response]
rotate_answers = false
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    assert!(!config.response.rotate_answers);
}

#[test]
fn reuseport_listen_num_defaults_to_one() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    assert_eq!(config.server.reuseport_listen_num, 1);
}

#[test]
fn reuseport_listen_num_parses_when_specified() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
reuseport_listen_num = 8
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    assert_eq!(config.server.reuseport_listen_num, 8);
}

#[test]
fn reuseport_listen_num_zero_fails_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
reuseport_listen_num = 0
"#;

    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let result = validate_config(&config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("reuseport_listen_num must be >= 1")
    );
}

/// The container image runs `doggy-dns` with no arguments, so it loads
/// `/app/config/doggy-dns.toml` — the baked copy of this file — before anything
/// else happens. It is the one config in the repository that has to work as
/// written: no environment variables set, no volumes mounted. The image smoke
/// test mounts its own config over that path, so nothing else checks it.
#[test]
fn container_default_config_loads_with_no_environment() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/deploy/container-default.toml"
    );
    let config = load_config(path)
        .expect("the container's baked config must load as shipped")
        .config;
    validate_config(&config).expect("the container's baked config must pass validation as shipped");
    assert!(
        config.plugins.iter().any(|plugin| plugin.enabled()
            && matches!(plugin.kind(), doggy_dns_basic::PluginKind::Forward)),
        "the baked config has to answer something, and `native` would loop back \
         to the resolver itself under hostNetwork"
    );
}

#[test]
fn centralized_authoritative_example_config_validates() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/deploy/authoritative/config.toml"
    );
    let raw =
        std::fs::read_to_string(path).expect("read the centralized authoritative example config");
    // The shipped file references the Deployment's environment; substitute a
    // literal DSN so this test needs no process environment.
    let raw = raw.replace(
        "${DOGGY_DB_URL}",
        "postgres://doggy_ro:secret@postgres.doggy-dns:5432/doggy",
    );
    assert!(
        !raw.contains("${"),
        "the example must not leave another placeholder after the DSN is substituted"
    );
    let config: DoggyDnsConfig =
        toml::from_str(&raw).expect("parse the centralized authoritative example");
    validate_config(&config).expect("the centralized authoritative example must validate");
    assert_eq!(config.plugins.len(), 1);
    assert_eq!(config.plugins[0].kind(), PluginKind::Sql);
    assert!(config.plugins[0].enabled());
    assert_eq!(config.plugins[0].zones(), ["example.com."]);
    let PluginConfig::Sql(sql) = &config.plugins[0] else {
        panic!("expected sql plugin");
    };
    assert_eq!(
        sql.any,
        Some(AnyPolicy::Minimal),
        "the public example opts into the minimal ANY explicitly"
    );
    assert!(!config.response.rotate_answers);
    assert_eq!(config.control.endpoints, ["healthz", "readyz"]);
}

#[test]
fn plugin_kind_as_str_matches_the_config_spelling() {
    for spelled in ["nacos", "native", "forward", "sql", "recursive"] {
        let config: doggy_dns_basic::PluginConfig =
            toml::from_str(&format!("name = 'test'\nkind = '{spelled}'")).expect("kind parses");
        assert_eq!(config.kind().as_str(), spelled);
    }
}

#[test]
fn a_valid_sql_plugin_passes_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com.", "corp.internal."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.plugins[0].kind(), PluginKind::Sql);
    validate_config(&config).unwrap();
}

#[test]
fn a_sql_plugin_accepts_any_full() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com."]
any = "full"
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let PluginConfig::Sql(sql) = &config.plugins[0] else {
        panic!("expected sql plugin");
    };
    assert_eq!(sql.any, Some(AnyPolicy::Full));
    validate_config(&config).unwrap();

    // Unset is not an error: the binary applies the minimal default.
    let default: DoggyDnsConfig =
        toml::from_str(&toml_str.replace("any = \"full\"\n", "")).unwrap();
    let PluginConfig::Sql(sql) = &default.plugins[0] else {
        panic!("expected sql plugin");
    };
    assert_eq!(sql.any, None);
    validate_config(&default).unwrap();
}

#[test]
fn an_unknown_any_policy_is_a_parse_error() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
any = "sometimes"
"#;
    assert!(toml::from_str::<DoggyDnsConfig>(toml_str).is_err());
}

#[test]
fn any_is_rejected_on_a_non_sql_plugin_at_parse_time() {
    for (kind, extra) in [
        (
            "nacos",
            "server_addr = \"127.0.0.1:8848\"\nnamespace = \"public\"\n\
             group = \"DEFAULT_GROUP\"\nzones = [\"nacos.local.\"]\n",
        ),
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
enabled = true
{extra}
any = "full"
"#
        );
        let error = toml::from_str::<DoggyDnsConfig>(&toml_str).expect_err("any is sql-only");
        assert!(error.to_string().contains("any"), "{kind}: {error}");
        assert!(
            error.to_string().contains("unknown field"),
            "{kind}: {error}"
        );
    }
}

#[test]
fn sql_requires_a_database_url_but_zones_are_optional() {
    let missing_url = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
zones = ["example.com."]
"#;
    let config: DoggyDnsConfig = toml::from_str(missing_url).unwrap();
    assert!(validate_config(&config).is_err());

    // The database owns the zone set; `zones` is only an optional pre-filter.
    let no_filter = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
"#;
    let config: DoggyDnsConfig = toml::from_str(no_filter).unwrap();
    validate_config(&config).expect("a filterless sql plugin is valid");
}

/// The smallest `sql` plugin config: one zone, with `url` as its DSN.
fn sql_plugin_config(url: &str) -> DoggyDnsConfig {
    let text = format!(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "{url}"
zones = ["example.com."]
"#
    );
    toml::from_str(&text).expect("sql plugin config parses")
}

/// sqlx treats any string as a SQLite filename, so another scheme's DSN would
/// silently become a missing file and leave every zone unloaded at runtime.
/// The recognised schemes are `sqlite:`/`sqlite://`,
/// `postgres://`/`postgresql://` and `mysql://`; anything else carrying `://`
/// is rejected. A SQLite URL must name its database path before any
/// query/fragment: `sqlite://?mode=ro` has no file to open, while
/// `sqlite::memory:` is the supported in-memory database.
#[test]
fn sql_database_url_must_be_a_supported_scheme_or_a_path() {
    for bad in [
        "sqlite://",
        "sqlite:",
        "sqlite://?mode=ro",
        "sqlite:?mode=ro",
        "sqlite://#fragment",
        "sqlite:#fragment",
        "mysql://",
        "mongodb://host/db",
        "postgres:db",
        "postgresql:/host/db",
        "mysql:db",
    ] {
        assert!(
            validate_config(&sql_plugin_config(bad)).is_err(),
            "{bad} must be rejected"
        );
    }
    for good in [
        "sqlite:///tmp/zones.db",
        "sqlite:///tmp/zones.db?mode=ro",
        "sqlite:/tmp/zones.db",
        "sqlite::memory:",
        "sqlite::memory:?cache=shared",
        "/tmp/zones.db",
        "zones.db",
        "postgres://user:pw@host/db",
        "postgresql://host/db",
        "mysql://user:pw@host/db",
    ] {
        validate_config(&sql_plugin_config(good))
            .unwrap_or_else(|error| panic!("{good} must be accepted: {error}"));
    }
}

/// A DSN with no database path would leave every configured zone unloaded
/// while startup and `/readyz` still look healthy, so it is rejected at parse
/// time. Both backends need the path segment after the authority;
/// `postgres://user:pw@host:5432` and `...:5432/` name no database.
#[test]
fn sql_remote_urls_must_name_a_database() {
    for bad in [
        "postgres://user:pw@host:5432",
        "postgresql://user:pw@host:5432/",
        "mysql://user:pw@host:3306",
        "mysql://user:pw@host:3306/",
        "postgres://user:pw@host:5432/#x",
        "mysql://user:pw@host:3306/#x",
    ] {
        let error = validate_config(&sql_plugin_config(bad)).expect_err(bad);
        assert!(
            error.to_string().contains("names no database"),
            "{bad}: {error}"
        );
    }
    for good in [
        "postgres://user:pw@host:5432/db",
        "postgres://user:pw@host:5432/db?sslmode=disable",
        "mysql://user:pw@host:3306/db?ssl-mode=DISABLED",
    ] {
        validate_config(&sql_plugin_config(good))
            .unwrap_or_else(|error| panic!("{good} must be accepted: {error}"));
    }
}

/// No TLS backend is compiled in and the code forces TLS off, so a DSN that
/// asks for TLS must not be accepted and silently downgraded to cleartext: the
/// operator has to know the connection is not encrypted. The forced
/// `ssl_mode(Disable)` also discards certificate, root and key parameters, so
/// those ask for TLS exactly like a non-disable mode does; a percent-encoded
/// key asks just the same, and each backend has its own "off" spelling.
#[test]
fn sql_remote_urls_must_not_request_tls() {
    for bad in [
        "postgres://user:pw@host:5432/db?sslmode=require",
        "postgres://user:pw@host:5432/db?sslmode=verify-full",
        "postgres://user:pw@host:5432/db?sslrootcert=/ca.pem",
        "postgres://user:pw@host:5432/db?sslcert=/client.pem",
        "postgres://user:pw@host:5432/db?sslkey=/client.key",
        "postgres://user:pw@host:5432/db?sslmode=disable&sslrootcert=/ca.pem",
        "postgres://user:pw@host:5432/db?%73slmode=require",
        "postgres://user:pw@host:5432/db?%53SLMODE=require",
        "postgres://user:pw@host:5432/db?sslmode=disabled",
        "mysql://user:pw@host:3306/db?ssl-mode=REQUIRED",
        "mysql://user:pw@host:3306/db?foo=1&SSL-MODE=VERIFY_IDENTITY",
        "mysql://user:pw@host:3306/db?ssl-ca=/ca.pem",
        "mysql://user:pw@host:3306/db?sslcert=/client.pem",
        "mysql://user:pw@host:3306/db?sslkey=/client.key",
        "mysql://user:pw@host:3306/db?ss%6cmode=REQUIRED",
        "mysql://user:pw@host:3306/db?ssl-mode=disable",
        // A malformed escape or a missing `=` must not hide the parameter.
        "postgres://user:pw@host:5432/db?sslkey=%zz",
        "postgres://user:pw@host:5432/db?sslrootcert=/ca/100%/x.pem",
        "mysql://user:pw@host:3306/db?sslkey=%C3",
        "postgres://user:pw@host:5432/db?sslkey",
    ] {
        let error = validate_config(&sql_plugin_config(bad)).expect_err(bad);
        assert!(error.to_string().contains("requests TLS"), "{bad}: {error}");
    }
    for good in [
        "postgres://user:pw@host:5432/db?sslmode=disable",
        "postgres://user:pw@host:5432/db?sslmode=DISABLE",
        "postgres://user:pw@host:5432/db?sslmode=%64isable",
        "mysql://user:pw@host:3306/db?ssl-mode=disabled",
        "mysql://user:pw@host:3306/db?ssl-mode=DISABLED",
        // Only the query string carries parameters, so `ssl=` in a password
        // is not a TLS request.
        "postgres://user:ssl=pw@host:5432/db",
        // A fragment is not part of the query, and `;` is part of a value.
        "postgres://user:pw@host:5432/db?application_name=x#sslmode=require",
        "mysql://user:pw@host:3306/db?application_name=a;sslkey=/x",
    ] {
        validate_config(&sql_plugin_config(good))
            .unwrap_or_else(|error| panic!("{good} must be accepted: {error}"));
    }
}

#[test]
fn sql_rejects_duplicate_zones_and_nacos_fields() {
    let duplicate = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com.", "Example.com"]
"#;
    let config: DoggyDnsConfig = toml::from_str(duplicate).unwrap();
    assert!(validate_config(&config).is_err());

    let nacos_field = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
dns_zone = "nacos.local"
"#;
    let error =
        toml::from_str::<DoggyDnsConfig>(nacos_field).expect_err("dns_zone is no longer a field");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn sql_rejects_apex_nameservers_and_invalid_zones() {
    let nameservers = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
nameservers = ["ns1.example.com."]
"#;
    let error = toml::from_str::<DoggyDnsConfig>(nameservers)
        .expect_err("apex NS come from the database, not plugin config");
    assert!(error.to_string().contains("nameservers"), "{error}");
    assert!(error.to_string().contains("unknown field"), "{error}");

    for zone in ["", ".", "example..com", "bad zone."] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["{zone}"]
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).unwrap();
        let error = validate_config(&config).expect_err(zone);
        assert!(error.to_string().contains("zones[0]"), "{zone}: {error}");
    }
}

#[test]
fn sql_rejects_zero_valued_limits_but_allows_zero_min_cache_ttl() {
    for field in [
        "metadata_refresh_interval_secs",
        "query_timeout_secs",
        "max_stale_secs",
        "max_connections",
        "max_inflight_lookups",
        "max_cache_bytes",
        "negative_cache_ttl_secs",
        "cache_size",
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
{field} = 0
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).unwrap();
        let error = validate_config(&config).expect_err(field);
        assert!(error.to_string().contains(field), "{field}: {error}");
    }

    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
min_cache_ttl_secs = 0
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    validate_config(&config).unwrap();
}

/// SQL-only knobs on another kind are a config mistake, not a harmless extra:
/// the plugin would never read them.
#[test]
fn non_sql_plugins_reject_sql_tuning_fields() {
    let fields = [
        ("database_url", "\"sqlite:///tmp/zones.db\""),
        ("metadata_refresh_interval_secs", "5"),
        ("query_timeout_secs", "3"),
        ("max_connections", "4"),
        ("max_inflight_lookups", "16"),
        ("max_cache_bytes", "1024"),
        ("max_stale_secs", "60"),
        ("min_cache_ttl_secs", "0"),
        ("negative_cache_ttl_secs", "30"),
    ];
    for (kind, base) in [
        (
            "nacos",
            "server_addr = \"127.0.0.1:8848\"\nnamespace = \"public\"\n\
             group = \"DEFAULT_GROUP\"\nzones = [\"nacos.local.\"]\n",
        ),
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8:53\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
    ] {
        for (field, value) in fields {
            // `max_inflight_lookups` is shared with recursion, so it is the
            // one SQL knob a recursive plugin legitimately reads.
            if kind == "recursive" && field == "max_inflight_lookups" {
                continue;
            }
            let toml_str = format!(
                r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
{base}{field} = {value}
"#
            );
            let error = toml::from_str::<DoggyDnsConfig>(&toml_str)
                .expect_err("sql-only field must fail parsing");
            assert!(error.to_string().contains(field), "{kind}.{field}: {error}");
            assert!(
                error.to_string().contains("unknown field"),
                "{kind}.{field}: {error}"
            );
        }
    }
}

/// Nacos-only knobs on another kind are rejected for the same reason: the
/// plugin would never read them.
#[test]
fn non_nacos_plugins_reject_nacos_fields() {
    let fields = [
        ("server_addr", "\"127.0.0.1:8848\""),
        ("namespace", "\"public\""),
        ("group", "\"DEFAULT_GROUP\""),
        ("service_pattern", "\"[A-Za-z0-9_-]+\""),
    ];
    for (kind, base) in [
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8:53\"]\n"),
        ("recursive", "roots = \"/usr/share/dns/root.hints\"\n"),
        (
            "sql",
            "database_url = \"sqlite:///tmp/zones.db\"\nzones = [\"example.com.\"]\n",
        ),
    ] {
        for (field, value) in fields {
            let toml_str = format!(
                r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "test"
kind = "{kind}"
{base}{field} = {value}
"#
            );
            let error = toml::from_str::<DoggyDnsConfig>(&toml_str)
                .expect_err("sql-only field must fail parsing");
            assert!(error.to_string().contains(field), "{kind}.{field}: {error}");
            assert!(
                error.to_string().contains("unknown field"),
                "{kind}.{field}: {error}"
            );
        }
    }
}

#[test]
fn sql_rejects_timing_fields_above_u32_max() {
    for field in [
        "metadata_refresh_interval_secs",
        "query_timeout_secs",
        "max_stale_secs",
        "min_cache_ttl_secs",
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
{field} = 4294967296
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).unwrap();
        let error = validate_config(&config).expect_err(field);
        assert!(error.to_string().contains(field), "{field}: {error}");
    }
}

#[test]
fn two_sql_plugins_may_not_share_a_zone() {
    // Two owners listing the same zone is ambiguous: the first would shadow the
    // second silently.
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite:///tmp/a.db"
zones = ["example.com."]

[[plugins]]
name = "catalog-second"
kind = "sql"
database_url = "sqlite:///tmp/b.db"
zones = ["example.com."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).expect_err("cross-plugin duplicate zones are rejected");
    assert!(error.to_string().contains("already owned"), "{error}");
}

#[test]
fn sql_rejects_a_whitespace_only_database_url() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "   "
zones = ["example.com."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    let error = validate_config(&config).expect_err("whitespace is not a DSN");
    assert!(error.to_string().contains("database_url"), "{error}");
}

#[test]
fn sql_kind_owns_its_zone() {
    let nacos: doggy_dns_basic::PluginConfig =
        toml::from_str("name = 'test'\nkind = 'nacos'").unwrap();
    let sql: doggy_dns_basic::PluginConfig = toml::from_str("name = 'test'\nkind = 'sql'").unwrap();
    let native: doggy_dns_basic::PluginConfig =
        toml::from_str("name = 'test'\nkind = 'native'").unwrap();
    let forward: doggy_dns_basic::PluginConfig =
        toml::from_str("name = 'test'\nkind = 'forward'").unwrap();
    let recursive: doggy_dns_basic::PluginConfig =
        toml::from_str("name = 'test'\nkind = 'recursive'").unwrap();
    assert!(matches!(nacos, PluginConfig::Nacos(_)));
    assert!(matches!(sql, PluginConfig::Sql(_)));
    assert!(matches!(native, PluginConfig::Native(_)));
    assert!(matches!(forward, PluginConfig::Forward(_)));
    assert!(matches!(recursive, PluginConfig::Recursive(_)));
}

#[test]
fn rrl_defaults_match_the_documented_policy() {
    let rrl = doggy_dns_basic::RrlConfig::default();
    assert!(!rrl.enabled, "RRL is opt-in");
    assert_eq!(rrl.positive_per_second, 5);
    assert_eq!(rrl.nodata_per_second, 5);
    assert_eq!(rrl.nxdomain_per_second, 5);
    assert_eq!(rrl.referral_per_second, 5);
    assert_eq!(rrl.errors_per_second, 5);
    assert_eq!(rrl.all_per_second, 0);
    assert_eq!(rrl.bytes_per_second, 0);
    assert_eq!(rrl.window_secs, 15);
    assert_eq!(rrl.slip, 2);
    assert_eq!(rrl.ipv4_prefix_len, 24);
    assert_eq!(rrl.ipv6_prefix_len, 56);
    assert!(!rrl.log_only);
    assert!(rrl.exempt_clients.is_empty());
    assert_eq!(rrl.max_table_size, 200_000);
}

#[test]
fn rrl_rejects_out_of_range_prefixes_and_an_empty_window() {
    for (field, config) in [
        (
            "ipv4_prefix_len",
            doggy_dns_basic::RrlConfig {
                ipv4_prefix_len: 33,
                ..Default::default()
            },
        ),
        (
            "ipv6_prefix_len",
            doggy_dns_basic::RrlConfig {
                ipv6_prefix_len: 129,
                ..Default::default()
            },
        ),
        (
            "window_secs",
            doggy_dns_basic::RrlConfig {
                window_secs: 0,
                ..Default::default()
            },
        ),
        (
            "max_table_size",
            doggy_dns_basic::RrlConfig {
                max_table_size: 0,
                ..Default::default()
            },
        ),
        (
            "max_table_size",
            doggy_dns_basic::RrlConfig {
                max_table_size: doggy_dns_basic::MAX_TABLE_SIZE + 1,
                ..Default::default()
            },
        ),
    ] {
        let error = config.compile().expect_err(field);
        assert!(error.contains(field), "{field}: {error}");
    }
}

#[test]
fn rrl_rejects_an_invalid_exempt_cidr() {
    let error = doggy_dns_basic::RrlConfig {
        exempt_clients: vec!["10.0.0.0/33".to_string()],
        ..Default::default()
    }
    .compile()
    .expect_err("a bad CIDR must fail");
    assert!(error.contains("exempt_clients"), "{error}");
    assert!(
        !error.contains("ACL"),
        "an RRL error must not speak in ACL terms: {error}"
    );
}

#[test]
fn rrl_rejects_rates_above_the_upper_bound() {
    use doggy_dns_basic::{MAX_RATE_PER_SECOND, RrlConfig};

    let at_bound = RrlConfig {
        enabled: true,
        positive_per_second: MAX_RATE_PER_SECOND,
        nodata_per_second: MAX_RATE_PER_SECOND,
        nxdomain_per_second: MAX_RATE_PER_SECOND,
        referral_per_second: MAX_RATE_PER_SECOND,
        errors_per_second: MAX_RATE_PER_SECOND,
        all_per_second: MAX_RATE_PER_SECOND,
        bytes_per_second: u32::MAX,
        ..Default::default()
    };
    at_bound
        .compile()
        .expect("the upper bound is inclusive for every category");

    assert!(toml::from_str::<RrlConfig>("bytes_per_second = 4294967296").is_err());
    let above = MAX_RATE_PER_SECOND + 1;
    for (field, config) in [
        (
            "positive_per_second",
            RrlConfig {
                positive_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "nodata_per_second",
            RrlConfig {
                nodata_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "nxdomain_per_second",
            RrlConfig {
                nxdomain_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "referral_per_second",
            RrlConfig {
                referral_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "errors_per_second",
            RrlConfig {
                errors_per_second: above,
                ..at_bound.clone()
            },
        ),
        (
            "all_per_second",
            RrlConfig {
                all_per_second: above,
                ..at_bound.clone()
            },
        ),
    ] {
        let error = config.compile().expect_err(field);
        assert!(error.contains(field), "{field}: {error}");
    }
}

/// A dormant `[rrl]` table is still validated, like `[acl]`: a typo must not
/// surface only the day the operator turns the limiter on.
#[test]
fn rrl_is_validated_even_when_disabled() {
    for (field, line) in [
        ("ipv4_prefix_len", "ipv4_prefix_len = 33".to_string()),
        (
            "positive_per_second",
            format!(
                "positive_per_second = {}",
                doggy_dns_basic::MAX_RATE_PER_SECOND + 1
            ),
        ),
    ] {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[rrl]
enabled = false
{line}

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#
        );
        let config: DoggyDnsConfig = toml::from_str(&toml_str).unwrap();
        let error = validate_config(&config).expect_err("a dormant bad RRL value still fails");
        assert!(error.to_string().contains(field), "{field}: {error}");
    }
}

#[test]
fn rrl_accepts_ipv6_exemptions_and_zero_rates() {
    let config = doggy_dns_basic::RrlConfig {
        enabled: true,
        positive_per_second: 0,
        nodata_per_second: 0,
        nxdomain_per_second: 0,
        referral_per_second: 0,
        exempt_clients: vec!["2001:db8::/32".to_string()],
        ..Default::default()
    };
    config
        .compile()
        .expect("zero means unlimited; IPv6 CIDRs are valid");
}

#[test]
fn rrl_rejects_an_unknown_key() {
    let result: Result<doggy_dns_basic::RrlConfig, _> =
        toml::from_str("enabled = true\nnxdomian_per_second = 1");
    assert!(
        result.is_err(),
        "a misspelled key must not silently keep the default"
    );
}

/// A `[[views]]` section beside the enabled `sql` plugin it needs: the only
/// operator entry point for the feature, parsed through the real TOML binding.
#[test]
fn views_parse_beside_an_enabled_sql_plugin() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[views]]
name = "city"
match_clients = ["10.1.0.0/16", "10.2.0.7"]

[[plugins]]
name = "catalog"
kind = "sql"
enabled = true
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");

    assert_eq!(config.views.len(), 1);
    assert_eq!(config.views[0].name, "city");
    assert_eq!(config.views[0].match_clients.len(), 2);
    validate_config(&config).expect("a view beside an enabled sql plugin must validate");
}

/// A misspelled table name must fail the parse instead of silently dropping
/// the policy and serving every client `default`.
#[test]
fn a_misspelled_views_table_is_rejected() {
    let err = toml::from_str::<DoggyDnsConfig>(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[view]]
name = "city"
match_clients = ["10.1.0.0/16"]
"#,
    )
    .expect_err("a typo'd table name must fail");
    let text = err.to_string();
    assert!(text.contains("unknown field"), "unexpected error: {text}");
}

/// Views need a zone source to overlay, so a view with only a resolver is
/// rejected — the rule that keeps an operator's `[[views]]` from being inert.
#[test]
fn validate_rejects_views_without_a_sql_plugin() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[views]]
name = "city"
match_clients = ["10.1.0.0/16"]

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53"]
"#,
    );
    assert!(err.contains("views require"), "unexpected error: {err}");
}

/// A bad `match_clients` entry names the view and the entry, and speaks in the
/// words of `[[views]]` rather than `[acl]`.
#[test]
fn validate_names_the_view_with_a_bad_match_clients_entry() {
    let err = validation_error(
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[views]]
name = "city"
match_clients = ["::ffff:10.0.0.0/104"]

[[plugins]]
name = "catalog"
kind = "sql"
enabled = true
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com."]
"#,
    );
    assert!(
        err.contains("`city` match_clients[0]"),
        "unexpected error: {err}"
    );
}

#[test]
fn plugin_names_are_required_and_unique_including_disabled_entries() {
    let parse = |fields: &str| -> anyhow::Result<()> {
        let config: DoggyDnsConfig = toml::from_str(&format!(
            "[server]\nlisten_addr='127.0.0.1'\nport=53\n[[plugins]]\nname='local'\nkind='native'\n[[plugins]]\nkind='forward'\nenabled=false\n{fields}"
        ))?;
        validate_config(&config)
    };
    for fields in ["", "name='  '", "name='local'"] {
        assert!(
            parse(fields)
                .expect_err("invalid identity")
                .to_string()
                .contains("name")
        );
    }
    parse("name='Local'").expect("names are case sensitive");
}

#[test]
fn misspelled_fields_cannot_silently_reset_settings() {
    for section in [
        "server",
        "middleware",
        "control",
        "config",
        "xdp",
        "observability",
        "observability.logs",
        "server.tls",
        "server.https",
    ] {
        let extra = if section == "server" {
            String::new()
        } else {
            format!("[{section}]")
        };
        let raw = format!("[server]\nlisten_addr='127.0.0.1'\nport=53\n{extra}\nmisspelled=true");
        let err = toml::from_str::<DoggyDnsConfig>(&raw).expect_err(section);
        assert!(
            err.to_string().contains("unknown field"),
            "{section}: {err}"
        );
    }
}

#[test]
fn nacos_bootstrap_and_runtime_reject_cross_boundary_fields_even_at_defaults() {
    use doggy_dns_basic::{StartupFile, read_startup};
    let path = std::env::temp_dir().join(format!("doggy-bootstrap-{}.toml", std::process::id()));
    let base = r#"
[server]
listen_addr="127.0.0.1"
port=53
[config]
source="nacos"
[config.nacos]
server_addr="registry:8848"
namespace="public"
group="DNS"
data_id="runtime"
cache_dir="/var/lib/doggy"
"#;
    for extra in [
        "[response]\nrotate_answers=true",
        "[middleware]\nlogging=false",
        "[acl]",
        "[rrl]",
        "[[plugins]]\nname='local'\nkind='native'",
    ] {
        std::fs::write(&path, format!("{base}{extra}")).unwrap();
        assert!(read_startup(&path).is_err(), "{extra}");
    }
    for (field, from, to) in [
        ("data_id", "runtime", "../runtime"),
        ("group", "DNS", "other+_+tenant"),
        ("namespace", "public", "acme/tenant"),
    ] {
        std::fs::write(&path, base.replace(from, to)).unwrap();
        let error = read_startup(&path).err().expect("unsafe cache key");
        assert!(error.to_string().contains(field), "{error}");
    }
    std::fs::write(&path, base.replace("port=53", "port=53\nworker_threads=0")).unwrap();
    let error = read_startup(&path).err().expect("invalid local bootstrap");
    assert!(error.to_string().contains("worker_threads"), "{error}");
    std::fs::write(&path, base).unwrap();
    let StartupFile::Nacos(bootstrap) = read_startup(&path).unwrap() else {
        panic!("expected Nacos")
    };
    std::fs::remove_file(&path).unwrap();
    let runtime = "[[plugins]]\nname='system'\nkind='native'\n";
    for extra in [
        "[server]",
        "[control]",
        "[xdp]",
        "[config]",
        "[observability]",
        "[middleware]\nlog_format='json'",
    ] {
        assert!(
            bootstrap.compose(&format!("{runtime}{extra}")).is_err(),
            "{extra}"
        );
    }
    let loaded = bootstrap
        .compose(&format!("{runtime}[response]\nrotate_answers=false"))
        .unwrap();
    assert!(!loaded.config.response.rotate_answers);
    assert!(
        bootstrap
            .compose(runtime)
            .unwrap()
            .config
            .response
            .rotate_answers
    );
}

#[test]
fn nacos_source_leaves_address_parsing_to_the_sdk() {
    use doggy_dns_basic::{NacosConfig, Source, SourceConfig};
    let source = |addr: &str| SourceConfig {
        source: Source::Nacos,
        nacos: Some(NacosConfig {
            server_addr: addr.into(),
            namespace: "public".into(),
            group: "DNS".into(),
            data_id: "runtime".into(),
            cache_dir: "/var/lib/doggy-dns".into(),
        }),
    };
    assert!(source("registry").validate().is_ok());
    assert!(source("   ").validate().is_err());
}

#[test]
fn control_rejects_empty_token_and_redacts_it_in_debug() {
    let base = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 19090
token = "TOKEN_PLACEHOLDER"
endpoints = ["healthz"]

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(base).expect("parse failed");
    assert!(
        format!("{:?}", config.control).contains("***"),
        "token must be redacted in Debug"
    );
    assert!(!format!("{:?}", config.control).contains("TOKEN_PLACEHOLDER"));

    let empty: DoggyDnsConfig =
        toml::from_str(&base.replace("TOKEN_PLACEHOLDER", "")).expect("parse failed");
    assert!(
        validate_config(&empty).is_err(),
        "an empty configured token must be rejected"
    );
}

#[test]
fn compiled_rrl_looks_up_exempt_clients_by_prefix() {
    use std::net::IpAddr;
    let compiled = doggy_dns_basic::RrlConfig {
        exempt_clients: vec!["10.0.0.0/8".to_string(), "2001:db8::/32".to_string()],
        ..Default::default()
    }
    .compile()
    .expect("policy compiles");
    let ip = |value: &str| value.parse::<IpAddr>().expect("test address");
    assert!(compiled.is_exempt(ip("10.1.2.3")));
    assert!(compiled.is_exempt(ip("::ffff:10.1.2.3")));
    assert!(compiled.is_exempt(ip("2001:db8::1")));
    assert!(!compiled.is_exempt(ip("11.0.0.1")));
    assert!(!compiled.is_exempt(ip("2001:db9::1")));
}
