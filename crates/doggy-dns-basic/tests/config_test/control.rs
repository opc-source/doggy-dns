use super::*;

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
