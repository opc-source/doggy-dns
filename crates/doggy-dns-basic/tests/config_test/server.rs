use super::*;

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
