#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::{PluginKind, validate_config};

fn recursive_toml(extra: &str) -> String {
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
name = "iterative"
kind = "recursive"
enabled = true
roots = "/usr/share/dns/root.hints"
{extra}
"#
    )
}

fn parse(extra: &str) -> anyhow::Result<doggy_dns_basic::DoggyDnsConfig> {
    let config: doggy_dns_basic::DoggyDnsConfig = toml::from_str(&recursive_toml(extra))?;
    validate_config(&config)?;
    Ok(config)
}

#[test]
fn recursive_defaults_are_the_documented_ones() {
    let config = parse("").expect("valid recursive config");
    let doggy_dns_basic::PluginConfig::Recursive(plugin) = &config.plugins[0] else {
        panic!("expected a recursive plugin");
    };
    assert_eq!(config.plugins[0].kind(), PluginKind::Recursive);
    assert!(
        plugin.case_randomization(),
        "0x20 defaults on for this kind"
    );
    assert_eq!(plugin.max_inflight_lookups(), 1024);
    assert_eq!(plugin.cache_size(), 65_536);
}

#[test]
fn recursive_overrides_are_read() {
    let config = parse(
        "cache_size = 131072\nmax_inflight_lookups = 2048\nworker_threads = 4\ncase_randomization = false",
    )
    .expect("valid overrides");
    let doggy_dns_basic::PluginConfig::Recursive(plugin) = &config.plugins[0] else {
        panic!("expected a recursive plugin");
    };
    assert_eq!(plugin.cache_size(), 131_072);
    assert_eq!(plugin.max_inflight_lookups(), 2048);
    assert_eq!(plugin.worker_threads, Some(4));
    assert!(!plugin.case_randomization());
}

#[test]
fn roots_is_required() {
    let toml_str = recursive_toml("").replace("roots = \"/usr/share/dns/root.hints\"\n", "");
    let config: doggy_dns_basic::DoggyDnsConfig = toml::from_str(&toml_str).expect("parse");
    let error = validate_config(&config).expect_err("roots must be required");
    assert!(error.to_string().contains("roots"), "{error}");
}

#[test]
fn recursive_rejects_sql_and_forward_fields() {
    for extra in [
        "upstream = [\"8.8.8.8:53\"]",
        "database_url = \"sqlite::memory:\"",
        "max_stale_secs = 10",
    ] {
        let error = toml::from_str::<doggy_dns_basic::DoggyDnsConfig>(&recursive_toml(extra))
            .expect_err("field must be rejected");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }
}

#[test]
fn recursive_rejects_zone_owner_fields() {
    for (extra, field) in [
        ("nameservers = [\"ns1.example.com.\"]", "nameservers"),
        ("any = \"full\"", "any"),
    ] {
        let error = toml::from_str::<doggy_dns_basic::DoggyDnsConfig>(&recursive_toml(extra))
            .expect_err("zone-owner field must be rejected");
        assert!(error.to_string().contains(field), "{extra}: {error}");
        assert!(
            error.to_string().contains("unknown field"),
            "{extra}: {error}"
        );
    }
}

#[test]
fn other_kinds_reject_recursive_fields() {
    for (kind, base) in [
        (
            "nacos",
            "server_addr = \"127.0.0.1:8848\"\nnamespace = \"public\"\n\
             group = \"DEFAULT_GROUP\"\nzones = [\"nacos.local.\"]\n",
        ),
        ("native", ""),
        ("forward", "upstream = [\"8.8.8.8:53\"]\n"),
        (
            "sql",
            "database_url = \"sqlite:///tmp/zones.db\"\nzones = [\"example.com.\"]\n",
        ),
    ] {
        for (field, value) in [
            ("roots", "\"/usr/share/dns/root.hints\""),
            ("case_randomization", "false"),
            ("worker_threads", "2"),
        ] {
            let toml_str = format!(
                r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
name = "test"
kind = "{kind}"
enabled = true
{base}{field} = {value}
"#
            );
            let error = toml::from_str::<doggy_dns_basic::DoggyDnsConfig>(&toml_str)
                .expect_err("field belongs to the recursive kind");
            assert!(error.to_string().contains(field), "{kind}.{field}: {error}");
            assert!(
                error.to_string().contains("unknown field"),
                "{kind}.{field}: {error}"
            );
        }
    }
}

#[test]
fn recursive_numeric_limits_must_be_positive() {
    for extra in [
        "cache_size = 0",
        "max_inflight_lookups = 0",
        "worker_threads = 0",
        "min_ttl = 20\nmax_ttl = 10",
    ] {
        assert!(parse(extra).is_err(), "{extra} must fail");
    }
}

#[test]
fn recursive_zones_accept_the_root_and_reject_duplicates() {
    assert!(parse("zones = [\".\"]").is_ok());
    // Zone names are dot-terminated and canonicalized to lowercase, so a
    // duplicate is a second spelling of the same canonical name. A dotless
    // entry is a different error ("must end with '.'"), pinned in config_test.
    let error = parse("zones = [\"example.com.\", \"Example.com.\"]").expect_err("duplicate");
    assert!(error.to_string().contains("duplicates"), "{error}");
}
