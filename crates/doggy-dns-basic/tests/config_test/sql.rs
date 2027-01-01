use super::*;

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

/// TLS is supported through sqlx's rustls backend. Valid TLS modes and
/// certificate/root parameters are accepted; unknown modes, a mode spelled for
/// the other backend, an unsupported SSL parameter or an empty certificate path
/// is rejected so the operator does not silently connect in cleartext.
#[test]
fn sql_remote_urls_accept_and_validate_tls_parameters() {
    for good in [
        "postgres://user:pw@host:5432/db?sslmode=require",
        "postgres://user:pw@host:5432/db?sslmode=verify-full",
        "postgres://user:pw@host:5432/db?sslmode=verify-ca",
        "postgres://user:pw@host:5432/db?sslmode=prefer",
        "postgres://user:pw@host:5432/db?ssl-mode=require",
        "postgres://user:pw@host:5432/db?sslmode=disable&sslrootcert=/ca.pem",
        "postgres://user:pw@host:5432/db?sslrootcert=/ca.pem",
        "postgres://user:pw@host:5432/db?sslcert=/client.pem&sslkey=/client.key",
        "postgres://user:pw@host:5432/db?%73slmode=require",
        "mysql://user:pw@host:3306/db?ssl-mode=REQUIRED",
        "mysql://user:pw@host:3306/db?ssl-mode=verify_identity",
        "mysql://user:pw@host:3306/db?ssl-mode=required&ssl-ca=/ca.pem",
        "mysql://user:pw@host:3306/db?sslca=/ca.pem",
        "mysql://user:pw@host:3306/db?sslcert=/client.pem&sslkey=/client.key",
        "mysql://user:pw@host:3306/db?ssl-cert=/client.pem&ssl-key=/client.key",
        "mysql://user:pw@host:3306/db?ss%6cmode=REQUIRED",
        "postgres://user:pw@host:5432/db?sslmode=%64isable",
        "postgres://user:pw@host:5432/db?sslmode=disable",
        "postgres://user:pw@host:5432/db?sslmode=DISABLE",
        "mysql://user:pw@host:3306/db?ssl-mode=disabled",
        "mysql://user:pw@host:3306/db?ssl-mode=DISABLED",
        // Only the query string carries parameters, so `ssl=` in a password
        // is not a TLS parameter.
        "postgres://user:ssl=pw@host:5432/db",
        // A fragment is not part of the query, and `;` is part of a value.
        "postgres://user:pw@host:5432/db?application_name=x#sslmode=require",
        "postgres://user:pw@host:5432/db#x?sslmode=verify-full",
        "postgres://user:pw@host:5432/db#x?sslmode=allow",
        "mysql://user:pw@host:3306/db?application_name=a;sslkey=/x",
    ] {
        validate_config(&sql_plugin_config(good))
            .unwrap_or_else(|error| panic!("{good} must be accepted: {error}"));
    }
    for bad in [
        "postgres://user:pw@host:5432/db?sslmode=allow",
        "postgres://user:pw@host:5432/db?sslmode=disabled",
        "postgres://user:pw@host:5432/db?sslmode=verify_identity",
        "postgres://user:pw@host:5432/db?sslmode=",
        "postgres://user:pw@host:5432/db?sslfoo=1",
        "postgres://user:pw@host:5432/db?sslrootcert=",
        "mysql://user:pw@host:3306/db?ssl-mode=disable",
        "mysql://user:pw@host:3306/db?ssl-mode=verify-ca",
        "mysql://user:pw@host:3306/db?ssl-ca=",
        "mysql://user:pw@host:3306/db?sslmystery=1",
        "mysql://user:pw@host:3306/db?sslrootcert=/ca.pem",
        // sqlx matches parameter names case-sensitively, so an uppercase key
        // would be ignored and fall back to the default TLS mode.
        "postgres://user:pw@host:5432/db?SSLMODE=require",
        "postgres://user:pw@host:5432/db?%53SLMODE=require",
        "mysql://user:pw@host:3306/db?foo=1&SSL-MODE=VERIFY_IDENTITY",
        "mysql://user:pw@host:3306/db?SSL-CA=/ca.pem",
        // A malformed escape or a missing `=` must not hide the parameter.
        "postgres://user:pw@host:5432/db?sslkey=%zz",
        "postgres://user:pw@host:5432/db?sslrootcert=/ca/100%/x.pem",
        "mysql://user:pw@host:3306/db?sslkey=%C3",
        "postgres://user:pw@host:5432/db?sslkey",
        // Repeating a TLS setting is ambiguous; sqlx would take the last one.
        "postgres://user:pw@host:5432/db?sslmode=verify-full&sslmode=disable",
        "postgres://user:pw@host:5432/db?sslmode=verify-full&ssl-mode=disable",
        "postgres://user:pw@host:5432/db?sslrootcert=/a.pem&ssl-ca=/b.pem",
        "mysql://user:pw@host:3306/db?ssl-mode=required&sslmode=disabled",
    ] {
        let error = validate_config(&sql_plugin_config(bad)).expect_err(bad);
        let text = error.to_string();
        assert!(
            text.contains("TLS")
                && (text.contains("unsupported")
                    || text.contains("not a PostgreSQL")
                    || text.contains("not a MySQL")
                    || text.contains("empty")
                    || text.contains("mode")
                    || text.contains("malformed")
                    || text.contains("duplicate")),
            "{bad}: {text}"
        );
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
