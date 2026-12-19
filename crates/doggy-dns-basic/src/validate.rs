//! Validation rules for `DoggyDnsConfig` and its subsections.

use crate::DoggyDnsConfig;
use crate::observability::ObservabilityConfig;
use crate::plugin::{PluginConfig, PluginKind};
use crate::xdp::XdpRefreshMode;
use std::collections::HashSet;

pub fn validate_config(config: &DoggyDnsConfig) -> anyhow::Result<()> {
    validate_bootstrap(config)?;
    validate_runtime(config)
}

pub(crate) fn validate_runtime(config: &DoggyDnsConfig) -> anyhow::Result<()> {
    config
        .acl
        .compile()
        .map_err(|error| anyhow::anyhow!("acl: {error}"))?;
    config
        .rrl
        .compile()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    validate_plugins(&config.plugins)?;
    let views = crate::view::ViewCatalog::compile(&config.views)
        .map_err(|error| anyhow::anyhow!("views: {error}"))?;
    if !views.is_empty()
        && !config
            .plugins
            .iter()
            .any(|plugin| plugin.enabled && plugin.kind == PluginKind::Sql)
    {
        anyhow::bail!("views require at least one enabled `sql` plugin");
    }
    Ok(())
}

pub(crate) fn validate_bootstrap(config: &DoggyDnsConfig) -> anyhow::Result<()> {
    config.server.validate_port()?;
    anyhow::ensure!(
        config.server.worker_threads > 0,
        "server.worker_threads must be greater than 0"
    );
    anyhow::ensure!(
        config.server.reuseport_listen_num >= 1,
        "server.reuseport_listen_num must be >= 1"
    );
    if config.server.reuseport_listen_num > 1 {
        anyhow::ensure!(
            cfg!(target_os = "linux"),
            "server.reuseport_listen_num > 1 is only supported on Linux (SO_REUSEPORT)"
        );
    }
    if let Some(affinity) = &config.server.cpu_affinity {
        anyhow::ensure!(
            !affinity.is_empty(),
            "server.cpu_affinity must not be empty when specified"
        );
        anyhow::ensure!(
            affinity.len() == config.server.worker_threads,
            "server.cpu_affinity length ({}) must equal worker_threads ({})",
            affinity.len(),
            config.server.worker_threads
        );
        let mut seen = std::collections::HashSet::with_capacity(affinity.len());
        for &core_id in affinity {
            anyhow::ensure!(
                seen.insert(core_id),
                "server.cpu_affinity contains duplicate core ID {core_id}"
            );
        }
    }
    if let Some(tls) = &config.server.tls
        && tls.enabled
    {
        ensure_path_exists("TLS cert_path", &tls.cert_path)?;
        ensure_path_exists("TLS key_path", &tls.key_path)?;
    }
    if let Some(https) = &config.server.https
        && https.enabled
    {
        ensure_path_exists("HTTPS cert_path", &https.cert_path)?;
        ensure_path_exists("HTTPS key_path", &https.key_path)?;
    }
    config.delivery.validate()?;
    validate_observability(&config.observability)?;
    if config.xdp.enabled {
        anyhow::ensure!(
            config.xdp.cache_size > 0,
            "xdp.cache_size must be greater than 0"
        );
        anyhow::ensure!(
            config.xdp.positive_ttl > 0,
            "xdp.positive_ttl must be greater than 0"
        );
        anyhow::ensure!(
            config.xdp.negative_ttl > 0,
            "xdp.negative_ttl must be greater than 0"
        );
        if config.xdp.refresh_mode == XdpRefreshMode::Stale {
            anyhow::ensure!(
                (1..=3600).contains(&config.xdp.refresh_lease_secs),
                "xdp.refresh_lease_secs must be between 1 and 3600 in stale mode"
            );
        }
        anyhow::ensure!(
            config.xdp.pin_path.starts_with("/sys/fs/bpf/"),
            "xdp.pin_path must be under /sys/fs/bpf/"
        );
        // bpffs will not pin an object whose name contains a dot — the loader's
        // `BPF_OBJ_PIN` fails with `EPERM` — so a dotted path can never attach.
        anyhow::ensure!(
            !config.xdp.pin_path.contains('.'),
            "xdp.pin_path must not contain '.': bpffs cannot pin an object with that name"
        );
    }
    if config.control.enabled {
        crate::net::socket_addr(&config.control.listen_addr, config.control.port).map_err(
            |_| {
                anyhow::anyhow!(
                    "control.listen_addr is not a valid IP address: {}",
                    config.control.listen_addr
                )
            },
        )?;
        if let Some(token) = &config.control.token {
            anyhow::ensure!(
                !token.is_empty(),
                "control.token must not be empty when set"
            );
        }
        anyhow::ensure!(
            !config.control.endpoints.is_empty(),
            "control.endpoints must not be empty when the control plane is enabled"
        );
        let mut seen = std::collections::HashSet::with_capacity(config.control.endpoints.len());
        for endpoint in &config.control.endpoints {
            anyhow::ensure!(
                crate::CONTROL_ENDPOINTS.contains(&endpoint.as_str()),
                "control.endpoints contains unknown value: {endpoint} (allowed: {:?})",
                crate::CONTROL_ENDPOINTS
            );
            anyhow::ensure!(
                seen.insert(endpoint),
                "control.endpoints contains duplicate value: {endpoint}"
            );
        }
    }
    Ok(())
}

/// Fail with the config field named in `label` when its file is not on disk.
fn ensure_path_exists(label: &str, path: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::path::Path::new(path).exists(),
        "{label} does not exist: {path}"
    );
    Ok(())
}

fn validate_plugins(plugins: &[PluginConfig]) -> anyhow::Result<()> {
    anyhow::ensure!(
        plugins.iter().any(|plugin| plugin.enabled),
        "at least one plugin must be enabled: configure [[plugins]] with an enabled entry"
    );

    let mut owner_zones: HashSet<String> = HashSet::with_capacity(plugins.len() * 4);
    let mut names = HashSet::with_capacity(plugins.len());
    for (index, plugin) in plugins.iter().enumerate() {
        anyhow::ensure!(
            !plugin.name.trim().is_empty(),
            "plugins[{index}].name must not be blank"
        );
        anyhow::ensure!(
            names.insert(&plugin.name),
            "plugins[{index}].name '{}' is already in use",
            plugin.name
        );
        if plugin.kind == PluginKind::Nacos {
            plugin.nacos_connection(index)?;
        }
        if !plugin.enabled {
            continue;
        }
        let label = format!("plugins[{index}] ({})", plugin.kind.as_str());
        if plugin.kind.owns_zone() {
            validate_nameservers(&label, &plugin.nameservers)?;
        } else {
            anyhow::ensure!(
                plugin.nameservers.is_empty(),
                "{label}.nameservers is only valid for a plugin that owns a DNS zone"
            );
        }
        anyhow::ensure!(
            plugin.any.is_none() || plugin.kind.supports_any_policy(),
            "{label}.any is not supported by this plugin kind"
        );
        match plugin.kind {
            PluginKind::Nacos => {
                reject_fields(
                    &label,
                    &[
                        ("upstream", plugin.upstream.is_some()),
                        ("cache_size", plugin.cache_size.is_some()),
                        ("min_ttl", plugin.min_ttl.is_some()),
                    ],
                )?;
                anyhow::ensure!(
                    plugin.max_subscriptions.is_none_or(|value| value > 0),
                    "{label}.max_subscriptions must be greater than 0"
                );
                reject_sql_fields(&label, plugin)?;
                reject_lookup_cap(&label, plugin)?;
                reject_recursive_fields(&label, plugin)?;
                anyhow::ensure!(
                    !plugin.zones.is_empty(),
                    "{label}.zones must not be empty; list the zones this nacos plugin owns"
                );
                for zone in validate_zone_list(&label, &plugin.zones, false)? {
                    anyhow::ensure!(
                        owner_zones.insert(zone.clone()),
                        "zone '{zone}' is already owned by another enabled plugin at {label}"
                    );
                }
                // Syntax is the regex crate's to judge, and this crate does not
                // depend on it; a pattern that will not compile surfaces when the
                // plugin is built, before any Nacos connection.
                if let Some(pattern) = &plugin.service_pattern {
                    anyhow::ensure!(
                        !pattern.trim().is_empty(),
                        "{label}.service_pattern must not be blank; omit it for the built-in bare-application-name rule"
                    );
                }
            }
            PluginKind::Native => {
                reject_fields(&label, &[("upstream", plugin.upstream.is_some())])?;
                reject_nacos_fields(&label, plugin)?;
                reject_sql_fields(&label, plugin)?;
                reject_lookup_cap(&label, plugin)?;
                reject_recursive_fields(&label, plugin)?;
                validate_resolver_ttls(&label, plugin)?;
                validate_zone_list(&label, &plugin.zones, true)?;
            }
            PluginKind::Forward => {
                reject_nacos_fields(&label, plugin)?;
                reject_sql_fields(&label, plugin)?;
                reject_lookup_cap(&label, plugin)?;
                reject_recursive_fields(&label, plugin)?;
                validate_resolver_ttls(&label, plugin)?;
                validate_upstream(&label, plugin)?;
                validate_zone_list(&label, &plugin.zones, true)?;
            }
            PluginKind::Sql => {
                // `owns_zone()` is true so the shared nameserver syntax check
                // above ran, but a SQL zone's apex NS are rows in the database:
                // accepting them here would publish two different apex NS sets.
                anyhow::ensure!(
                    plugin.nameservers.is_empty(),
                    "{label}.nameservers is only valid for plugins that publish apex NS from config; SQL takes them from the database"
                );
                reject_nacos_fields(&label, plugin)?;
                reject_recursive_fields(&label, plugin)?;
                reject_fields(
                    &label,
                    &[
                        ("upstream", plugin.upstream.is_some()),
                        ("min_ttl", plugin.min_ttl.is_some()),
                        ("max_ttl", plugin.max_ttl.is_some()),
                    ],
                )?;
                let url = plugin.database_url.as_deref().unwrap_or_default();
                anyhow::ensure!(
                    !url.trim().is_empty(),
                    "{label}.database_url is required for an enabled sql plugin"
                );
                // sqlx treats any string as a SQLite filename, so another
                // scheme's DSN would silently become a missing file and leave
                // every zone unloaded. Reject it while the config is parsed; the
                // recognised schemes are `sqlite:`/`sqlite://`,
                // `postgres://`/`postgresql://` and `mysql://`, the three the
                // plugin can open. `Backend::from_url` in `doggy-dns-sql` holds
                // the same list; change both together.
                if let Some(rest) = url
                    .strip_prefix("sqlite://")
                    .or_else(|| url.strip_prefix("sqlite:"))
                {
                    // sqlx takes the part before the query/fragment as the
                    // database filename, so a query-only DSN like
                    // `sqlite://?mode=ro` names no file at all and would leave
                    // every zone unloaded. `:memory:` is the supported
                    // in-memory spelling (`sqlite::memory:`).
                    let path = rest.split(['?', '#']).next().unwrap_or_default();
                    anyhow::ensure!(
                        !path.trim().is_empty(),
                        "{label}.database_url has no database path after the sqlite: scheme"
                    );
                } else if let Some(rest) = url
                    .strip_prefix("postgres://")
                    .or_else(|| url.strip_prefix("postgresql://"))
                {
                    anyhow::ensure!(
                        !rest.trim().is_empty(),
                        "{label}.database_url has no connection string after the postgres scheme"
                    );
                    validate_sql_remote(&label, rest, "disable")?;
                } else if let Some(rest) = url.strip_prefix("mysql://") {
                    anyhow::ensure!(
                        !rest.trim().is_empty(),
                        "{label}.database_url has no connection string after the mysql scheme"
                    );
                    validate_sql_remote(&label, rest, "disabled")?;
                } else {
                    // A scheme without `//` would otherwise fall through as a
                    // file path: sqlx treats any string as a SQLite filename, so
                    // `postgres:db` would open a missing file and leave every
                    // zone unloaded instead of failing here.
                    anyhow::ensure!(
                        !url.contains("://")
                            && !url.starts_with("postgres:")
                            && !url.starts_with("postgresql:")
                            && !url.starts_with("mysql:"),
                        "{label}.database_url must be a sqlite: URL, a file path, a postgres:// URL \
                         or a mysql:// URL"
                    );
                }
                // `zones` is an optional pre-filter: the database's `zones`
                // table decides what is actually served, so an entry that is not
                // in the database is ignored at runtime (one warn), not an error.
                for zone in validate_zone_list(&label, &plugin.zones, false)? {
                    anyhow::ensure!(
                        owner_zones.insert(zone.clone()),
                        "zone '{zone}' is already owned by another enabled plugin at {label}"
                    );
                }
                for (field, value) in [
                    (
                        "metadata_refresh_interval_secs",
                        plugin.metadata_refresh_interval_secs,
                    ),
                    ("query_timeout_secs", plugin.query_timeout_secs),
                    ("max_stale_secs", plugin.max_stale_secs),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                    anyhow::ensure!(
                        value.is_none_or(|value| value <= u64::from(u32::MAX)),
                        "{label}.{field} must be at most {} seconds",
                        u32::MAX
                    );
                }
                // Zero is the documented "no floor", but a value that large
                // makes the cache's refresh deadline arithmetic overflow.
                anyhow::ensure!(
                    plugin
                        .min_cache_ttl_secs
                        .is_none_or(|value| value <= u64::from(u32::MAX)),
                    "{label}.min_cache_ttl_secs must be at most {} seconds",
                    u32::MAX
                );
                for (field, value) in [
                    ("max_connections", plugin.max_connections.map(u64::from)),
                    (
                        "max_inflight_lookups",
                        plugin.max_inflight_lookups.map(|v| v as u64),
                    ),
                    ("max_cache_bytes", plugin.max_cache_bytes),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                anyhow::ensure!(
                    plugin.negative_cache_ttl_secs.is_none_or(|value| value > 0),
                    "{label}.negative_cache_ttl_secs must be greater than 0"
                );
                // The per-zone split floors at one entry, so a zero would
                // silently become a one-entry cache instead of disabling it.
                anyhow::ensure!(
                    plugin.cache_size.is_none_or(|value| value > 0),
                    "{label}.cache_size must be greater than 0"
                );
            }
            PluginKind::Recursive => {
                reject_nacos_fields(&label, plugin)?;
                reject_fields(&label, &[("upstream", plugin.upstream.is_some())])?;
                reject_sql_fields(&label, plugin)?;
                anyhow::ensure!(
                    plugin
                        .roots
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()),
                    "{label}.roots is required for an enabled recursive plugin"
                );
                for (field, value) in [
                    ("cache_size", plugin.cache_size.map(u64::from)),
                    (
                        "max_inflight_lookups",
                        plugin.max_inflight_lookups.map(|v| v as u64),
                    ),
                    ("worker_threads", plugin.worker_threads.map(|v| v as u64)),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                validate_resolver_ttls(&label, plugin)?;
                validate_zone_list(&label, &plugin.zones, true)?;
            }
        }
    }
    Ok(())
}

fn reject_fields(label: &str, fields: &[(&str, bool)]) -> anyhow::Result<()> {
    for (field, present) in fields {
        anyhow::ensure!(
            !present,
            "{label}.{field} is not valid for this plugin kind"
        );
    }
    Ok(())
}

/// Reject the fields only a `nacos` plugin reads.
fn reject_nacos_fields(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    reject_fields(
        label,
        &[
            ("server_addr", plugin.server_addr.is_some()),
            ("namespace", plugin.namespace.is_some()),
            ("group", plugin.group.is_some()),
            ("service_pattern", plugin.service_pattern.is_some()),
            ("max_subscriptions", plugin.max_subscriptions.is_some()),
        ],
    )
}

/// Reject the knobs only a `sql` plugin reads: on another kind they look tuned
/// but are never read. `max_inflight_lookups` is shared with recursion and is
/// rejected by [`reject_lookup_cap`] instead.
fn reject_sql_fields(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    reject_fields(
        label,
        &[
            ("database_url", plugin.database_url.is_some()),
            (
                "metadata_refresh_interval_secs",
                plugin.metadata_refresh_interval_secs.is_some(),
            ),
            ("query_timeout_secs", plugin.query_timeout_secs.is_some()),
            ("max_connections", plugin.max_connections.is_some()),
            ("max_cache_bytes", plugin.max_cache_bytes.is_some()),
            ("max_stale_secs", plugin.max_stale_secs.is_some()),
            ("min_cache_ttl_secs", plugin.min_cache_ttl_secs.is_some()),
            (
                "negative_cache_ttl_secs",
                plugin.negative_cache_ttl_secs.is_some(),
            ),
        ],
    )
}

/// Reject `max_inflight_lookups` on a kind that reads neither SQL nor
/// recursion.
fn reject_lookup_cap(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    reject_fields(
        label,
        &[(
            "max_inflight_lookups",
            plugin.max_inflight_lookups.is_some(),
        )],
    )
}

/// Reject the fields only a `recursive` plugin reads.
fn reject_recursive_fields(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    reject_fields(
        label,
        &[
            ("roots", plugin.roots.is_some()),
            ("case_randomization", plugin.case_randomization.is_some()),
            ("worker_threads", plugin.worker_threads.is_some()),
        ],
    )
}

/// Validate a `zones` list and return the canonical spellings.
///
/// `allow_root` is true only for resolver plugins, whose empty set means every
/// name and whose `.` entry spells that explicitly.
fn validate_zone_list(
    label: &str,
    zones: &[String],
    allow_root: bool,
) -> anyhow::Result<Vec<String>> {
    let mut seen = HashSet::with_capacity(zones.len());
    let mut canonical = Vec::with_capacity(zones.len());
    for (index, zone) in zones.iter().enumerate() {
        let field = format!("{label}.zones[{index}]");
        let name = crate::zone::normalize_zone_name(zone)
            .map_err(|error| anyhow::anyhow!("{field} '{zone}': {error}"))?;
        if !allow_root {
            anyhow::ensure!(
                name != ".",
                "{field}: the root zone '.' is only valid for a resolver plugin"
            );
        }
        anyhow::ensure!(
            seen.insert(name.clone()),
            "{field} duplicates an earlier zone in this plugin"
        );
        canonical.push(name);
    }
    Ok(canonical)
}

fn validate_nameservers(label: &str, nameservers: &[String]) -> anyhow::Result<()> {
    let mut seen = HashSet::with_capacity(nameservers.len());
    for (index, value) in nameservers.iter().enumerate() {
        let field = format!("{label}.nameservers[{index}]");
        let name = value.strip_suffix('.').unwrap_or(value);
        validate_dns_name(&field, name)?;
        anyhow::ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "{field} duplicates an earlier nameserver"
        );
    }
    Ok(())
}

/// Validate the part of a PostgreSQL or MySQL `database_url` after its scheme.
///
/// Two failures are silent at runtime, so both are rejected here instead:
/// this build compiles no TLS backend and forces TLS off, so a DSN that asks
/// for it — a `ssl-mode`/`sslmode` other than the backend's off spelling, or
/// any certificate, root or key parameter — would connect in cleartext while
/// the operator believes otherwise; and a DSN with no database path leaves
/// every configured zone unloaded while startup and `/readyz` still look
/// healthy. `disabled` is the spelling each backend accepts for "off".
fn validate_sql_remote(label: &str, rest: &str, disabled: &str) -> anyhow::Result<()> {
    // Only the query string carries parameters: `key=value` pairs after the
    // first `?` and before any `#` fragment, separated by `&` — the same split
    // `url::query_pairs` gives sqlx. Keys and values are percent-decoded first,
    // because an encoded `ssl` key would otherwise slip past. sqlx accepts more
    // than the mode: `sslrootcert`/`ssl-ca`/`sslca`, `sslcert`/`ssl-cert` and
    // `sslkey`/`ssl-key` also ask for TLS, and the forced `ssl_mode(Disable)`
    // drops them just as silently as it drops the mode.
    let query = rest.split_once('?').map_or("", |(_, query)| query);
    let query = query.split('#').next().unwrap_or_default();
    for parameter in query.split('&') {
        // A parameter without `=` is a key with an empty value, as
        // `url::query_pairs` reports it, and sqlx would still set it.
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let key = percent_decode(key).to_ascii_lowercase();
        if !key.starts_with("ssl") {
            continue;
        }
        let value = percent_decode(value).to_ascii_lowercase();
        anyhow::ensure!(
            matches!(key.as_str(), "sslmode" | "ssl-mode") && value == disabled,
            "{label}.database_url requests TLS ({key}={value}), but this build has no TLS \
             backend and would silently connect in cleartext; remove the parameter or set \
             it to {disabled}"
        );
    }
    // Everything before the query string is `<userinfo@host[:port]>/<database>`;
    // require the separator and a non-empty database after it.
    let authority_and_path = rest.split(['?', '#']).next().unwrap_or_default();
    let database = authority_and_path
        .rsplit_once('/')
        .map(|(_, database)| database)
        .unwrap_or_default();
    anyhow::ensure!(
        !database.trim().is_empty(),
        "{label}.database_url names no database; PostgreSQL and MySQL need a path segment after \
         the host, or every configured zone stays unloaded"
    );
    Ok(())
}

/// Percent-decode one query-string component, leaving a malformed escape as
/// literal text — the same choice `url::query_pairs`, which sqlx parses the DSN
/// with, makes. The result is lossy for the same reason: a component must never
/// be dropped here, because skipping one would let a TLS parameter reach sqlx
/// unchecked.
fn percent_decode(component: &str) -> String {
    let bytes = component.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = component.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn validate_dns_name(field: &str, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!name.is_empty(), "{field} must not be empty");
    anyhow::ensure!(name.len() <= 253, "{field} must be at most 253 bytes");
    for part in name.split('.') {
        anyhow::ensure!(!part.is_empty(), "{field} must not contain empty labels");
        anyhow::ensure!(
            part.len() <= 63,
            "{field} label '{part}' must be at most 63 bytes"
        );
        anyhow::ensure!(
            part.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "{field} label '{part}' may only contain letters, digits, '-' and '_'"
        );
    }
    Ok(())
}

fn validate_resolver_ttls(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    anyhow::ensure!(
        plugin.min_ttl() <= plugin.max_ttl(),
        "{label}.min_ttl ({}) must not exceed max_ttl ({})",
        plugin.min_ttl(),
        plugin.max_ttl()
    );
    Ok(())
}

fn validate_upstream(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    let Some(upstream) = &plugin.upstream else {
        anyhow::bail!(
            "{label}.upstream is required for an enabled forward plugin; list one or more \
             IP or IP:port servers"
        );
    };
    anyhow::ensure!(
        !upstream.is_empty(),
        "{label}.upstream must not be empty; list one or more IP or IP:port servers"
    );
    for address in upstream {
        anyhow::ensure!(
            crate::net::parse_upstream(address).is_ok(),
            "{label}.upstream entry '{address}' is not an IP address or IP:port"
        );
    }
    Ok(())
}

fn validate_observability(config: &ObservabilityConfig) -> anyhow::Result<()> {
    if !config.enabled {
        return Ok(());
    }

    if let Some(name) = &config.service_name {
        anyhow::ensure!(
            !name.trim().is_empty(),
            "observability.service_name must not be empty"
        );
    }

    let any_signal = config.logs.enabled
        || config.metrics.enabled
        || config.traces.enabled
        || config.profiles.enabled;
    anyhow::ensure!(
        any_signal,
        "observability.enabled is true but no signal (logs/metrics/traces/profiles) is enabled"
    );

    if !config.endpoint.trim().is_empty() {
        validate_observability_url("observability.endpoint", &config.endpoint, false)?;
    }
    for (name, endpoint) in [
        (
            "observability.logs.endpoint",
            config.logs.endpoint.as_deref(),
        ),
        (
            "observability.metrics.endpoint",
            config.metrics.endpoint.as_deref(),
        ),
        (
            "observability.traces.endpoint",
            config.traces.endpoint.as_deref(),
        ),
        (
            "observability.profiles.endpoint",
            config.profiles.endpoint.as_deref(),
        ),
    ] {
        if let Some(endpoint) = endpoint
            && !endpoint.trim().is_empty()
        {
            validate_observability_url(name, endpoint, true)?;
        }
    }

    anyhow::ensure!(
        config.timeout_secs > 0,
        "observability.timeout_secs must be greater than 0"
    );

    let level = config.logs.level.to_ascii_lowercase();
    anyhow::ensure!(
        matches!(
            level.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ),
        "observability.logs.level must be one of trace, debug, info, warn, error"
    );

    anyhow::ensure!(
        config.metrics.interval_secs > 0,
        "observability.metrics.interval_secs must be greater than 0"
    );

    anyhow::ensure!(
        config.traces.sample_ratio.is_finite() && (0.0..=1.0).contains(&config.traces.sample_ratio),
        "observability.traces.sample_ratio must be between 0.0 and 1.0"
    );
    anyhow::ensure!(
        config.traces.max_queue_size > 0,
        "observability.traces.max_queue_size must be greater than 0"
    );
    anyhow::ensure!(
        config.traces.max_export_batch_size > 0
            && config.traces.max_export_batch_size <= config.traces.max_queue_size,
        "observability.traces.max_export_batch_size must be in 1..=max_queue_size"
    );
    anyhow::ensure!(
        config.traces.scheduled_delay_ms > 0,
        "observability.traces.scheduled_delay_ms must be greater than 0"
    );

    anyhow::ensure!(
        config.profiles.interval_secs > 0,
        "observability.profiles.interval_secs must be greater than 0"
    );
    anyhow::ensure!(
        config.profiles.duration_secs > 0
            && config.profiles.duration_secs <= config.profiles.interval_secs,
        "observability.profiles.duration_secs must be in 1..=interval_secs"
    );
    anyhow::ensure!(
        (1..=1000).contains(&config.profiles.frequency_hz),
        "observability.profiles.frequency_hz must be between 1 and 1000"
    );
    if config.profiles.enabled {
        anyhow::ensure!(
            cfg!(any(target_os = "linux", target_os = "macos")),
            "observability.profiles is only supported on Linux and macOS"
        );
    }

    if let Some(auth) = &config.basic_auth {
        anyhow::ensure!(
            !auth.username.trim().is_empty() && !auth.password.is_empty(),
            "observability.basic_auth username and password must not be empty"
        );
    }

    Ok(())
}

fn validate_observability_url(
    name: &str,
    value: &str,
    allow_signal_path: bool,
) -> anyhow::Result<()> {
    let value = value.trim();
    anyhow::ensure!(
        value.starts_with("http://") || value.starts_with("https://"),
        "{name} must start with http:// or https://"
    );
    anyhow::ensure!(
        !value.contains(char::is_whitespace),
        "{name} must not contain whitespace"
    );
    if !allow_signal_path {
        crate::observability::validate_otlp_base_url(name, value)?;
    }
    Ok(())
}
