//! Validation rules for `DoggyDnsConfig` and its subsections.

mod sql;

use crate::DoggyDnsConfig;
use crate::acl::CompiledAcl;
use crate::observability::ObservabilityConfig;
use crate::plugin::{PluginConfig, PluginKind};
use crate::rrl::CompiledRrl;
use crate::view::ViewCatalog;
use crate::xdp::{XdpAttachMode, XdpHookMode, XdpRefreshMode};
use std::collections::HashSet;

/// Compiled policy artifacts produced by runtime validation, so a reload can
/// publish the ACL, RRL and view rules without compiling them a second time.
#[derive(Debug, Clone)]
pub struct CompiledRuntime {
    pub acl: CompiledAcl,
    pub rrl: CompiledRrl,
    pub views: ViewCatalog,
}

pub fn validate_config(config: &DoggyDnsConfig) -> anyhow::Result<()> {
    validate_config_compiled(config).map(|_| ())
}

pub(crate) fn validate_config_compiled(config: &DoggyDnsConfig) -> anyhow::Result<CompiledRuntime> {
    validate_bootstrap(config)?;
    validate_runtime(config)
}

pub(crate) fn validate_runtime(config: &DoggyDnsConfig) -> anyhow::Result<CompiledRuntime> {
    let acl = config
        .acl
        .compile()
        .map_err(|error| anyhow::anyhow!("acl: {error}"))?;
    let rrl = config
        .rrl
        .compile()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    validate_plugins(&config.plugins)?;
    let views =
        ViewCatalog::compile(&config.views).map_err(|error| anyhow::anyhow!("views: {error}"))?;
    if !views.is_empty()
        && !config
            .plugins
            .iter()
            .any(|plugin| plugin.enabled() && plugin.kind() == PluginKind::Sql)
    {
        anyhow::bail!("views require at least one enabled `sql` plugin");
    }
    Ok(CompiledRuntime { acl, rrl, views })
}

pub(crate) fn validate_bootstrap(config: &DoggyDnsConfig) -> anyhow::Result<()> {
    config.server.validate_port()?;
    crate::net::socket_addr(&config.server.listen_addr, config.server.port).map_err(|_| {
        anyhow::anyhow!(
            "server.listen_addr is not a valid IP address: {}",
            config.server.listen_addr
        )
    })?;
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
    anyhow::ensure!(
        config.xdp.attach_mode != XdpAttachMode::Manual
            || config.xdp.hook_mode != XdpHookMode::Native,
        "xdp.hook_mode = \"native\" requires xdp.attach_mode = \"auto\""
    );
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
        plugins.iter().any(|plugin| plugin.enabled()),
        "at least one plugin must be enabled: configure [[plugins]] with an enabled entry"
    );

    let mut owner_zones: HashSet<String> = HashSet::with_capacity(plugins.len() * 4);
    let mut names: HashSet<&str> = HashSet::with_capacity(plugins.len());
    for (index, plugin) in plugins.iter().enumerate() {
        anyhow::ensure!(
            !plugin.name().trim().is_empty(),
            "plugins[{index}].name must not be blank"
        );
        anyhow::ensure!(
            names.insert(plugin.name()),
            "plugins[{index}].name '{}' is already in use",
            plugin.name()
        );
        if let PluginConfig::Nacos(nacos) = plugin {
            nacos.connection(index)?;
            nacos.credentials(index)?;
        }
        if !plugin.enabled() {
            continue;
        }
        let label = format!("plugins[{index}] ({})", plugin.kind().as_str());
        match plugin {
            PluginConfig::Nacos(nacos) => {
                validate_nameservers(&label, &nacos.nameservers)?;
                anyhow::ensure!(
                    nacos.max_subscriptions.is_none_or(|value| value > 0),
                    "{label}.max_subscriptions must be greater than 0"
                );
                anyhow::ensure!(
                    !nacos.zones.is_empty(),
                    "{label}.zones must not be empty; list the zones this nacos plugin owns"
                );
                for zone in validate_zone_list(&label, &nacos.zones, false, true)? {
                    anyhow::ensure!(
                        owner_zones.insert(zone.clone()),
                        "zone '{zone}' is already owned by another enabled plugin at {label}"
                    );
                }
                // Syntax is the regex crate's to judge, and this crate does not
                // depend on it; a pattern that will not compile surfaces when the
                // plugin is built, before any Nacos connection.
                if let Some(pattern) = &nacos.service_pattern {
                    anyhow::ensure!(
                        !pattern.trim().is_empty(),
                        "{label}.service_pattern must not be blank; omit it for the built-in bare-application-name rule"
                    );
                }
            }
            PluginConfig::Native(native) => {
                validate_resolver_cache_size(&label, native.cache_size)?;
                validate_resolver_ttls(&label, native.min_ttl(), native.max_ttl())?;
                validate_zone_list(&label, &native.zones, true, false)?;
            }
            PluginConfig::Forward(forward) => {
                validate_resolver_cache_size(&label, forward.cache_size)?;
                validate_resolver_ttls(&label, forward.min_ttl(), forward.max_ttl())?;
                validate_upstream(&label, forward.upstream.as_deref())?;
                validate_zone_list(&label, &forward.zones, true, false)?;
            }
            PluginConfig::Sql(sql) => {
                let url = sql.database_url.as_deref().unwrap_or_default();
                anyhow::ensure!(
                    !url.trim().is_empty(),
                    "{label}.database_url is required for an enabled sql plugin"
                );
                sql::validate_database_url(&label, url)?;
                // `zones` is an optional pre-filter: the database's `zones`
                // table decides what is actually served, so an entry that is not
                // in the database is ignored at runtime (one warn), not an error.
                for zone in validate_zone_list(&label, &sql.zones, false, true)? {
                    anyhow::ensure!(
                        owner_zones.insert(zone.clone()),
                        "zone '{zone}' is already owned by another enabled plugin at {label}"
                    );
                }
                for (field, value) in [
                    (
                        "metadata_refresh_interval_secs",
                        sql.metadata_refresh_interval_secs,
                    ),
                    ("query_timeout_secs", sql.query_timeout_secs),
                    ("max_stale_secs", sql.max_stale_secs),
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
                    sql.min_cache_ttl_secs
                        .is_none_or(|value| value <= u64::from(u32::MAX)),
                    "{label}.min_cache_ttl_secs must be at most {} seconds",
                    u32::MAX
                );
                for (field, value) in [
                    ("max_connections", sql.max_connections.map(u64::from)),
                    (
                        "max_inflight_lookups",
                        sql.max_inflight_lookups.map(|v| v as u64),
                    ),
                    ("max_cache_bytes", sql.max_cache_bytes),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                anyhow::ensure!(
                    sql.negative_cache_ttl_secs.is_none_or(|value| value > 0),
                    "{label}.negative_cache_ttl_secs must be greater than 0"
                );
                // The per-zone split floors at one entry, so a zero would
                // silently become a one-entry cache instead of disabling it.
                anyhow::ensure!(
                    sql.cache_size.is_none_or(|value| value > 0),
                    "{label}.cache_size must be greater than 0"
                );
            }
            PluginConfig::Recursive(recursive) => {
                anyhow::ensure!(
                    recursive
                        .roots
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()),
                    "{label}.roots is required for an enabled recursive plugin"
                );
                for (field, value) in [
                    ("cache_size", recursive.cache_size.map(u64::from)),
                    (
                        "max_inflight_lookups",
                        recursive.max_inflight_lookups.map(|v| v as u64),
                    ),
                    ("worker_threads", recursive.worker_threads.map(|v| v as u64)),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                validate_resolver_ttls(&label, recursive.min_ttl(), recursive.max_ttl())?;
                validate_zone_list(&label, &recursive.zones, true, false)?;
            }
        }
    }
    Ok(())
}

/// Validate a `zones` list and return the canonical spellings.
///
/// `allow_root` is true only for resolver plugins, whose empty set means every
/// name and whose `.` entry spells that explicitly.
fn validate_zone_list(
    label: &str,
    zones: &[String],
    allow_root: bool,
    collect: bool,
) -> anyhow::Result<Vec<String>> {
    let mut seen = HashSet::with_capacity(zones.len());
    let mut canonical = if collect {
        Vec::with_capacity(zones.len())
    } else {
        Vec::new()
    };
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
        if collect {
            canonical.push(name.clone());
        }
        anyhow::ensure!(
            seen.insert(name),
            "{field} duplicates an earlier zone in this plugin"
        );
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

fn validate_resolver_cache_size(label: &str, cache_size: Option<u32>) -> anyhow::Result<()> {
    anyhow::ensure!(
        cache_size.is_none_or(|value| value > 0),
        "{label}.cache_size must be greater than 0"
    );
    Ok(())
}

fn validate_resolver_ttls(label: &str, min_ttl: u32, max_ttl: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        min_ttl <= max_ttl,
        "{label}.min_ttl ({min_ttl}) must not exceed max_ttl ({max_ttl})"
    );
    Ok(())
}

fn validate_upstream(label: &str, upstream: Option<&[String]>) -> anyhow::Result<()> {
    let Some(upstream) = upstream else {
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
    // `log_format` shapes stdout even when OTLP export is disabled.
    if let Some(format) = &config.log_format {
        anyhow::ensure!(
            format.eq_ignore_ascii_case("text") || format.eq_ignore_ascii_case("json"),
            "observability.log_format must be one of text, json"
        );
    }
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
    let authority = value
        .split_once("://")
        .map_or(value, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(value);
    anyhow::ensure!(
        !authority.contains('@'),
        "{name} must not contain userinfo; use basic_auth or headers"
    );
    if !allow_signal_path {
        crate::observability::validate_otlp_base_url(name, value)?;
    }
    Ok(())
}
