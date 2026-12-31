use super::*;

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
fn plugin_kind_as_str_matches_the_config_spelling() {
    for spelled in ["nacos", "native", "forward", "sql", "recursive"] {
        let config: doggy_dns_basic::PluginConfig =
            toml::from_str(&format!("name = 'test'\nkind = '{spelled}'")).expect("kind parses");
        assert_eq!(config.kind().as_str(), spelled);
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
