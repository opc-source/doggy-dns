use super::*;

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
fn validate_xdp_disabled_still_rejects_invalid_fields() {
    for (field, settings) in [
        ("cache_size", "cache_size = 0"),
        ("positive_ttl", "positive_ttl = 0"),
        ("negative_ttl", "negative_ttl = 0"),
        ("refresh_lease_secs", "refresh_lease_secs = 0"),
        ("refresh_lease_secs", "refresh_lease_secs = 3601"),
        ("pin_path", "pin_path = \"/tmp/dns_cache\""),
        (
            "pin_path",
            "pin_path = \"/sys/fs/bpf/doggy-dns/dns_cache.v1\"",
        ),
    ] {
        let toml = format!(
            "[server]\nlisten_addr = \"0.0.0.0\"\nport = 53\n\n[xdp]\nenabled = false\n\
             {settings}\n\n[[plugins]]\nname = \"system\"\nkind = \"native\"\nenabled = true\n"
        );
        let config: DoggyDnsConfig = toml::from_str(&toml).expect("parse failed");
        let err = validate_config(&config).expect_err("disabled XDP must still validate");
        assert!(
            err.to_string().contains(field),
            "error should name {field}: {err}"
        );
    }
}

#[test]
fn validate_xdp_disabled_valid_defaults_accepted() {
    let toml = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[xdp]
enabled = false
refresh_mode = "off"
refresh_lease_secs = 0

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#;
    let config: DoggyDnsConfig = toml::from_str(toml).expect("parse failed");
    validate_config(&config).expect("valid disabled XDP config should be accepted");
}
