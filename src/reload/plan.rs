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
pub(super) struct RestartRequired(pub(super) String);

impl std::fmt::Display for RestartRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RestartRequired {}

pub(super) fn restart_required(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(RestartRequired(message.into()))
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
        let Some(old) = previous.remove(new.name()) else {
            if !replaceable(new) {
                return Err(restart_required(format!(
                    "adding {} requires restart",
                    new.kind().as_str()
                )));
            }
            continue;
        };
        if old.kind() != new.kind() {
            if !(replaceable(old) && replaceable(new)) {
                return Err(restart_required("changing plugin kind requires restart"));
            }
            continue;
        }
        let resource = current.get(new.name()).context("missing active plugin")?;
        let fields = reload_fields(old, new);
        let reusable = match (old, new) {
            (PluginConfig::Sql(old_sql), PluginConfig::Sql(new_sql)) => {
                check_reloadable(new, &fields)?;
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
                check_reloadable(new, &fields)?;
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

fn check_reloadable(new: &PluginConfig, fields: &[String]) -> Result<()> {
    match restart_fields(&new.kind(), fields) {
        Some(restarting) if !restarting.is_empty() => Err(restart_required(format!(
            "changing {} backend requires restart",
            new.kind().as_str()
        ))),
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
