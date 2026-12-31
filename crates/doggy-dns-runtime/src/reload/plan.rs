//! Candidate planning and the redacted field/cache report for reload.

use crate::plugins::{self, Resources};
use anyhow::{Context, Result};
use doggy_dns_basic::net::parse_upstream;
use doggy_dns_basic::{
    AclConfig, DoggyDnsConfig, ForwardPluginConfig, NacosPluginConfig, NativePluginConfig,
    PluginConfig, PluginKind, RecursivePluginConfig, RrlConfig, SqlPluginConfig,
};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct RestartRequired {
    pub(super) message: String,
    pub(super) reasons: Vec<String>,
}

impl std::fmt::Display for RestartRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RestartRequired {}

pub(super) fn restart_required(
    old: &DoggyDnsConfig,
    next: &DoggyDnsConfig,
    message: impl Into<String>,
) -> anyhow::Error {
    anyhow::Error::new(RestartRequired {
        message: message.into(),
        reasons: restart_reasons(old, next),
    })
}

pub(super) fn restart_reasons(old: &DoggyDnsConfig, next: &DoggyDnsConfig) -> Vec<String> {
    let mut reasons = Vec::new();
    let mut server = Vec::new();
    if old.server.listen_addr != next.server.listen_addr {
        server.push("server.listen_addr");
    }
    if old.server.port != next.server.port {
        server.push("server.port");
    }
    if old.server.tcp_timeout != next.server.tcp_timeout {
        server.push("server.tcp_timeout");
    }
    if old.server.shutdown_timeout != next.server.shutdown_timeout {
        server.push("server.shutdown_timeout");
    }
    if old.server.worker_threads != next.server.worker_threads {
        server.push("server.worker_threads");
    }
    if old.server.reuseport_listen_num != next.server.reuseport_listen_num {
        server.push("server.reuseport_listen_num");
    }
    if old.server.cpu_affinity != next.server.cpu_affinity {
        server.push("server.cpu_affinity");
    }
    if old.server.tls != next.server.tls {
        server.push("server.tls");
    }
    if old.server.https != next.server.https {
        server.push("server.https");
    }
    reasons.extend(server.into_iter().map(str::to_string));
    if old.delivery != next.delivery {
        reasons.push("config".to_string());
    }
    if old.observability != next.observability {
        let log_format_changed = old.observability.log_format != next.observability.log_format;
        if log_format_changed {
            reasons.push("observability.log_format".to_string());
        }
        let mut comparable = next.observability.clone();
        comparable.log_format = old.observability.log_format.clone();
        if old.observability != comparable {
            reasons.push("observability".to_string());
        }
    }
    if old.xdp != next.xdp {
        reasons.push("xdp".to_string());
    }
    if old.control != next.control {
        reasons.push("control".to_string());
    }
    let old_enabled: HashMap<_, _> = enabled(old).map(|p| (p.name(), p)).collect();
    let new_enabled: HashMap<_, _> = enabled(next).map(|p| (p.name(), p)).collect();
    let mut names: Vec<&str> = old_enabled
        .keys()
        .chain(new_enabled.keys())
        .copied()
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        match (old_enabled.get(name), new_enabled.get(name)) {
            (Some(old_plugin), Some(new_plugin)) => {
                if old_plugin.kind() != new_plugin.kind() {
                    if !(replaceable(old_plugin) && replaceable(new_plugin)) {
                        reasons.push(format!("plugins.{name}.kind"));
                    }
                    continue;
                }
                let fields = reload_fields(old_plugin, new_plugin);
                let Some(restarting) = restart_fields(&new_plugin.kind(), &fields) else {
                    continue;
                };
                for field in restarting {
                    reasons.push(format!("plugins.{name}.{field}"));
                }
            }
            (Some(old_plugin), None) => {
                if !replaceable(old_plugin) {
                    reasons.push(format!("plugins.{name}"));
                }
            }
            (None, Some(new_plugin)) => {
                if !replaceable(new_plugin) {
                    reasons.push(format!("plugins.{name}"));
                }
            }
            (None, None) => {}
        }
    }
    reasons
}

pub(super) fn enabled(config: &DoggyDnsConfig) -> impl Iterator<Item = &PluginConfig> {
    config.plugins.iter().filter(|p| p.enabled())
}

pub(super) struct Plan {
    pub(super) resources: Resources,
    pub(super) intervals: Vec<(
        Arc<doggy_dns_sql::authority::SqlAuthority>,
        std::num::NonZeroU32,
    )>,
    pub(super) acl: Option<AclConfig>,
    pub(super) rrl: Option<RrlConfig>,
    pub(super) views: bool,
}

/// The live SQL collector, naming subscriptions and recursive probes are still
/// owned by startup. Keep their identities pinned until they can be retired.
pub(super) fn plan(
    old: &DoggyDnsConfig,
    next: &DoggyDnsConfig,
    current: &Resources,
) -> Result<Plan> {
    // Exhaustive so a new section requires an explicit reload decision.
    let DoggyDnsConfig {
        server,
        acl,
        rrl,
        middleware: _,
        plugins: _,
        views,
        delivery,
        response: _,
        observability,
        xdp,
        control,
    } = old;
    if !(*server == next.server
        && *delivery == next.delivery
        && *observability == next.observability
        && *xdp == next.xdp
        && *control == next.control)
    {
        return Err(restart_required(
            old,
            next,
            "configuration contains changes requiring restart",
        ));
    }
    let acl = (*acl != next.acl).then(|| next.acl.clone());
    let rrl = (*rrl != next.rrl).then(|| next.rrl.clone());
    let views = *views != next.views;

    let mut previous: HashMap<_, _> = enabled(old).map(|p| (p.name(), p)).collect();
    let mut resources = Resources::new();
    let mut intervals = Vec::new();
    for new in enabled(next) {
        let Some(old_plugin) = previous.remove(new.name()) else {
            if !replaceable(new) {
                return Err(restart_required(
                    old,
                    next,
                    format!("adding {} requires restart", new.kind().as_str()),
                ));
            }
            continue;
        };
        if old_plugin.kind() != new.kind() {
            if !(replaceable(old_plugin) && replaceable(new)) {
                return Err(restart_required(
                    old,
                    next,
                    "changing plugin kind requires restart",
                ));
            }
            continue;
        }
        let resource = current.get(new.name()).context("missing active plugin")?;
        let fields = reload_fields(old_plugin, new);
        let reusable = match (old_plugin, new) {
            (PluginConfig::Sql(old_sql), PluginConfig::Sql(new_sql)) => {
                check_reloadable(old, next, new, &fields)?;
                if new_sql.tuning().metadata_refresh_interval_secs
                    != old_sql.tuning().metadata_refresh_interval_secs
                {
                    let Some(plugins::Resource::Sql(sql)) = current.get(new.name()) else {
                        anyhow::bail!("missing active SQL plugin");
                    };
                    let seconds = new_sql.tuning().metadata_refresh_interval_secs;
                    intervals.push((sql.clone(), u32::try_from(seconds)?.try_into()?));
                }
                true
            }
            (PluginConfig::Nacos(..), PluginConfig::Nacos(..))
            | (PluginConfig::Recursive(..), PluginConfig::Recursive(..)) => {
                check_reloadable(old, next, new, &fields)?;
                true
            }
            (PluginConfig::Native(..), PluginConfig::Native(..)) => {
                fields.iter().all(|field| in_place_resolver_field(field))
            }
            (PluginConfig::Forward(old_forward), PluginConfig::Forward(new_forward)) => {
                fields.iter().all(|field| match field.as_str() {
                    "authoritative" | "zones" => true,
                    "upstream" => upstream_equivalent(old_forward, new_forward),
                    _ => false,
                })
            }
            // Unreachable: the kind mismatch above already returned.
            _ => false,
        };
        if reusable {
            resources.insert(new.name().to_string(), resource.clone());
        }
    }
    if !previous.into_values().all(replaceable) {
        return Err(restart_required(
            old,
            next,
            "removing a managed backend requires restart",
        ));
    }
    Ok(Plan {
        resources,
        intervals,
        acl,
        rrl,
        views,
    })
}

pub(super) fn replaceable(plugin: &PluginConfig) -> bool {
    matches!(plugin, PluginConfig::Native(_) | PluginConfig::Forward(_))
}

/// The resolver fields that keep the existing resource when changed in place.
/// Other field changes are allowed but rebuild the resolver instead.
fn in_place_resolver_field(field: &str) -> bool {
    matches!(field, "authoritative" | "zones")
}

fn upstream_equivalent(old: &ForwardPluginConfig, new: &ForwardPluginConfig) -> bool {
    match (&old.upstream, &new.upstream) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(a, b)| parse_upstream(a).ok() == parse_upstream(b).ok())
        }
        _ => false,
    }
}

fn check_reloadable(
    old: &DoggyDnsConfig,
    next: &DoggyDnsConfig,
    new: &PluginConfig,
    fields: &[String],
) -> Result<()> {
    match restart_fields(&new.kind(), fields) {
        Some(restarting) if !restarting.is_empty() => Err(restart_required(
            old,
            next,
            format!("changing {} backend requires restart", new.kind().as_str()),
        )),
        _ => Ok(()),
    }
}

/// Same-kind changed fields that are not reloadable in place. `None` is a
/// replaceable kind whose field changes never require a restart.
pub(super) fn restart_fields(kind: &PluginKind, fields: &[String]) -> Option<Vec<String>> {
    let allowed = reloadable_fields(kind)?;
    Some(
        fields
            .iter()
            .filter(|field| !allowed.contains(&field.as_str()))
            .cloned()
            .collect(),
    )
}

/// Fields an active plugin of `kind` accepts in place. `None` means the plugin
/// is replaceable/reusable as a whole and every field change is allowed.
/// This table is the single source for dry-run and actual reload decisions.
pub(super) fn reloadable_fields(kind: &PluginKind) -> Option<&'static [&'static str]> {
    match kind {
        PluginKind::Native | PluginKind::Forward => None,
        PluginKind::Sql => Some(&["metadata_refresh_interval_secs"]),
        PluginKind::Nacos => Some(&["zones", "authoritative", "nameservers", "max_ttl"]),
        PluginKind::Recursive => Some(&["zones", "authoritative"]),
    }
}

/// Plugin fields that matter to a reload decision. Nacos `max_subscriptions`
/// is compared by its effective value, so omitting the default and spelling it
/// out are equivalent for reload just as they are for the runtime policy.
/// Both the reload planner and the dry-run report consume this one diff.
pub(super) fn reload_fields(old: &PluginConfig, new: &PluginConfig) -> Vec<String> {
    let mut fields = changed_plugin_fields(old, new);
    if let (PluginConfig::Nacos(old_nacos), PluginConfig::Nacos(new_nacos)) = (old, new)
        && old_nacos.max_subscriptions() == new_nacos.max_subscriptions()
    {
        fields.retain(|field| field != "max_subscriptions");
    }
    fields
}

/// Every field that differs between two same-kind plugin entries.
///
/// Each field list drives both the exhaustive destructure and the diff, so a
/// new config field fails to compile until it is added here.
pub(super) fn changed_plugin_fields(old: &PluginConfig, new: &PluginConfig) -> Vec<String> {
    macro_rules! diff {
        ($variant:ident, $ty:ident, [$($field:ident),* $(,)?]) => {
            if let (PluginConfig::$variant(old), PluginConfig::$variant(new)) = (old, new) {
                let $ty { $($field: _),* } = old;
                let mut fields = Vec::new();
                $(
                    if old.$field != new.$field {
                        fields.push(stringify!($field).to_string());
                    }
                )*
                return fields;
            }
        };
    }
    diff!(
        Nacos,
        NacosPluginConfig,
        [
            name,
            enabled,
            authoritative,
            server_addr,
            namespace,
            group,
            username,
            password,
            service_pattern,
            max_subscriptions,
            nameservers,
            max_ttl,
            zones,
        ]
    );
    diff!(
        Native,
        NativePluginConfig,
        [
            name,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            zones
        ]
    );
    diff!(
        Forward,
        ForwardPluginConfig,
        [
            name,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            upstream,
            zones,
        ]
    );
    diff!(
        Sql,
        SqlPluginConfig,
        [
            name,
            enabled,
            authoritative,
            cache_size,
            database_url,
            any,
            zones,
            metadata_refresh_interval_secs,
            query_timeout_secs,
            max_connections,
            max_inflight_lookups,
            max_cache_bytes,
            max_stale_secs,
            min_cache_ttl_secs,
            negative_cache_ttl_secs,
        ]
    );
    diff!(
        Recursive,
        RecursivePluginConfig,
        [
            name,
            enabled,
            authoritative,
            cache_size,
            min_ttl,
            max_ttl,
            roots,
            case_randomization,
            worker_threads,
            zones,
            max_inflight_lookups,
        ]
    );
    vec!["kind".to_string()]
}
