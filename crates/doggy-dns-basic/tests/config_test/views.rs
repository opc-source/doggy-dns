use super::*;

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
