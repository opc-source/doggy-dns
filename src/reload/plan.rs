//! Candidate planning and the redacted field/cache report for reload.

use crate::plugins::{self, Resources};
use anyhow::{Context, Result};
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{AclConfig, DoggyDnsConfig, PluginConfig, PluginKind, RrlConfig};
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
        let reusable = match (old, new) {
            (PluginConfig::Sql(old), PluginConfig::Sql(new)) => {
                let seconds = new.tuning().metadata_refresh_interval_secs;
                if seconds != old.tuning().metadata_refresh_interval_secs {
                    let Some(plugins::Resource::Sql(sql)) = current.get(&new.name) else {
                        anyhow::bail!("missing active SQL plugin");
                    };
                    intervals.push((sql.clone(), u32::try_from(seconds)?.try_into()?));
                }
                let mut candidate = old.clone();
                candidate.metadata_refresh_interval_secs = new.metadata_refresh_interval_secs;
                if candidate != *new {
                    return Err(restart_required("changing sql backend requires restart"));
                }
                true
            }
            (PluginConfig::Nacos(old), PluginConfig::Nacos(new)) => {
                let mut candidate = old.clone();
                candidate.authoritative = new.authoritative;
                candidate.zones.clone_from(&new.zones);
                candidate.nameservers.clone_from(&new.nameservers);
                candidate.max_ttl = new.max_ttl;
                if old.max_subscriptions() == new.max_subscriptions() {
                    candidate.max_subscriptions = new.max_subscriptions;
                }
                if candidate != *new {
                    return Err(restart_required("changing nacos backend requires restart"));
                }
                true
            }
            (PluginConfig::Recursive(old), PluginConfig::Recursive(new)) => {
                let mut candidate = old.clone();
                candidate.authoritative = new.authoritative;
                candidate.zones.clone_from(&new.zones);
                if candidate != *new {
                    return Err(restart_required(
                        "changing recursive backend requires restart",
                    ));
                }
                true
            }
            (PluginConfig::Native(old), PluginConfig::Native(new)) => {
                let mut candidate = old.clone();
                candidate.authoritative = new.authoritative;
                candidate.zones.clone_from(&new.zones);
                if old.cache_size() == new.cache_size() {
                    candidate.cache_size = new.cache_size;
                }
                if old.min_ttl() == new.min_ttl() {
                    candidate.min_ttl = new.min_ttl;
                }
                if old.max_ttl() == new.max_ttl() {
                    candidate.max_ttl = new.max_ttl;
                }
                candidate == *new
            }
            (PluginConfig::Forward(old), PluginConfig::Forward(new)) => {
                let mut candidate = old.clone();
                candidate.authoritative = new.authoritative;
                candidate.zones.clone_from(&new.zones);
                if old.cache_size() == new.cache_size() {
                    candidate.cache_size = new.cache_size;
                }
                if old.min_ttl() == new.min_ttl() {
                    candidate.min_ttl = new.min_ttl;
                }
                if old.max_ttl() == new.max_ttl() {
                    candidate.max_ttl = new.max_ttl;
                }
                if let (Some(a), Some(b)) = (&old.upstream, &new.upstream)
                    && a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(x, y)| parse_upstream(x).ok() == parse_upstream(y).ok())
                {
                    candidate.upstream.clone_from(&new.upstream);
                }
                candidate == *new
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
