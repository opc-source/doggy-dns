use super::*;

pub(crate) fn control_endpoints_err(endpoints: &str) -> String {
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

pub(crate) fn validation_error(toml_str: &str) -> String {
    let config: DoggyDnsConfig = toml::from_str(toml_str).expect("parse failed");
    validate_config(&config).unwrap_err().to_string()
}

/// One enabled nacos plugin with the fields validation requires, plus `extra`
/// lines inside its block.
pub(crate) fn nacos_plugin(extra: &str) -> String {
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

/// The smallest `sql` plugin config: one zone, with `url` as its DSN.
pub(crate) fn sql_plugin_config(url: &str) -> DoggyDnsConfig {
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
