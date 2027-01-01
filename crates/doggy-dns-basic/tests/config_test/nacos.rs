use super::*;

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

#[test]
fn nacos_credentials_are_an_optional_pair_even_when_disabled() {
    for enabled in [true, false] {
        let base = nacos_plugin(
            "username = 'doggy'
password = 'secret'",
        )
        .replace("enabled = true", &format!("enabled = {enabled}"));
        let mut raw = base.clone();
        raw.push_str("\n[[plugins]]\nname='system'\nkind='native'\n");
        let valid: DoggyDnsConfig = toml::from_str(&raw).expect("parse Nacos config");
        validate_config(&valid).expect("both credentials supplied");
        for extra in [
            "username = 'doggy'",
            "password = 'secret'",
            "username = '   '\npassword = 'secret'",
            "username = 'doggy'\npassword = ''",
            "username = 'doggy'\npassword = '   '",
        ] {
            let raw = nacos_plugin(extra)
                .replace("enabled = true", &format!("enabled = {enabled}"))
                + "\n[[plugins]]\nname='system'\nkind='native'\n";
            let err = validation_error(&raw);
            assert!(
                err.contains("plugins[0] (nacos).username")
                    || err.contains("plugins[0] (nacos).password"),
                "{extra}: {err}"
            );
        }
    }
}

#[test]
fn nacos_config_debug_redacts_passwords() {
    let config: DoggyDnsConfig = toml::from_str(&nacos_plugin(
        "username = 'doggy'\npassword = 'top-secret-password'",
    ))
    .expect("parse Nacos config");
    let debug = format!("{:?}", config.plugins[0]);
    assert!(!debug.contains("top-secret-password"));
    assert!(debug.contains("doggy"));

    let source = doggy_dns_basic::NacosConfig {
        server_addr: "registry:8848".into(),
        namespace: "public".into(),
        group: "DNS".into(),
        data_id: "runtime".into(),
        cache_dir: "/var/lib/doggy-dns".into(),
        username: Some("doggy".into()),
        password: Some("top-secret-password".into()),
    };
    let debug = format!("{source:?}");
    assert!(!debug.contains("top-secret-password"));
    assert!(debug.contains("doggy"));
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
fn nacos_runtime_compose_does_not_revalidate_bootstrap_files() {
    use doggy_dns_basic::{StartupFile, read_startup};
    let dir = std::env::temp_dir().join(format!(
        "doggy-bootstrap-runtime-only-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let path = dir.join("bootstrap.toml");
    std::fs::write(&cert, "cert").unwrap();
    std::fs::write(&key, "key").unwrap();
    let raw = format!(
        r#"
[server]
listen_addr="127.0.0.1"
port=53
[server.tls]
enabled=true
cert_path="{}"
key_path="{}"
[config]
source="nacos"
[config.nacos]
server_addr="registry:8848"
namespace="public"
group="DNS"
data_id="runtime"
cache_dir="/var/lib/doggy"
"#,
        cert.display(),
        key.display()
    );
    std::fs::write(&path, raw).unwrap();
    let StartupFile::Nacos(bootstrap) = read_startup(&path).unwrap() else {
        panic!("expected Nacos")
    };
    // A certificate rotation window must not reject a runtime document push.
    std::fs::remove_file(&cert).unwrap();
    bootstrap
        .compose("[[plugins]]\nname='system'\nkind='native'\n")
        .expect("bootstrap file checks belong to startup only");
    // Runtime validation still applies.
    assert!(
        bootstrap
            .compose(
                "[[plugins]]\nname='system'\nkind='native'\n[rrl]\npositive_per_second=1000001"
            )
            .is_err()
    );
    std::fs::remove_dir_all(&dir).unwrap();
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
            username: None,
            password: None,
        }),
    };
    assert!(source("registry").validate().is_ok());
    assert!(source("   ").validate().is_err());
}

#[test]
fn nacos_source_validates_credentials_as_a_pair() {
    use doggy_dns_basic::{NacosConfig, Source, SourceConfig};
    let source = |username: Option<&str>, password: Option<&str>| SourceConfig {
        source: Source::Nacos,
        nacos: Some(NacosConfig {
            server_addr: "registry".into(),
            namespace: "public".into(),
            group: "DNS".into(),
            data_id: "runtime".into(),
            cache_dir: "/var/lib/doggy-dns".into(),
            username: username.map(Into::into),
            password: password.map(Into::into),
        }),
    };
    assert!(source(None, None).validate().is_ok());
    assert!(source(Some("doggy"), Some("secret")).validate().is_ok());
    for (username, password) in [
        (Some("doggy"), None),
        (None, Some("secret")),
        (Some("   "), Some("secret")),
        (Some("doggy"), Some("")),
        (Some("doggy"), Some("   ")),
    ] {
        let error = source(username, password)
            .validate()
            .expect_err("invalid credential pair");
        assert!(error.to_string().contains("config.nacos"), "{error}");
    }
}
