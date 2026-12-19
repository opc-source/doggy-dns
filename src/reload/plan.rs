//! Candidate planning and the redacted field/cache report for reload.

use crate::plugins::{self, Resources};
use anyhow::{Context, Result, ensure};
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{AclConfig, DoggyDnsConfig, PluginConfig, PluginKind, RrlConfig};
use std::collections::HashMap;
use std::sync::Arc;

pub(super) fn enabled(config: &DoggyDnsConfig) -> impl Iterator<Item = &PluginConfig> {
    config.plugins.iter().filter(|p| p.enabled)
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
    ensure!(
        *server == next.server
            && *delivery == next.delivery
            && *observability == next.observability
            && *xdp == next.xdp
            && *control == next.control,
        "configuration contains changes requiring restart"
    );
    let acl = (*acl != next.acl).then(|| next.acl.clone());
    let rrl = (*rrl != next.rrl).then(|| next.rrl.clone());
    let views = *views != next.views;

    let mut previous: HashMap<_, _> = enabled(old).map(|p| (&p.name, p)).collect();
    let mut resources = Resources::new();
    let mut intervals = Vec::new();
    for new in enabled(next) {
        let Some(old) = previous.remove(&new.name) else {
            ensure!(
                replaceable(new),
                "adding {} requires restart",
                new.kind.as_str()
            );
            continue;
        };
        if old.kind != new.kind {
            ensure!(
                replaceable(old) && replaceable(new),
                "changing plugin kind requires restart"
            );
            continue;
        }
        let resource = current.get(&new.name).context("missing active plugin")?;
        if old == new {
            resources.insert(new.name.clone(), resource.clone());
            continue;
        }
        let mut reusable = old.clone();
        if new.kind == PluginKind::Sql {
            let seconds = new.sql_tuning().metadata_refresh_interval_secs;
            if seconds != old.sql_tuning().metadata_refresh_interval_secs {
                let Some(plugins::Resource::Sql(sql)) = current.get(&new.name) else {
                    anyhow::bail!("missing active SQL plugin");
                };
                intervals.push((sql.clone(), u32::try_from(seconds)?.try_into()?));
            }
            reusable.metadata_refresh_interval_secs = new.metadata_refresh_interval_secs;
        } else {
            reusable.authoritative = new.authoritative;
            reusable.zones.clone_from(&new.zones);
        }
        if new.kind == PluginKind::Nacos {
            reusable.nameservers.clone_from(&new.nameservers);
            reusable.max_ttl = new.max_ttl;
            if old.max_subscriptions() == new.max_subscriptions() {
                reusable.max_subscriptions = new.max_subscriptions;
            }
        }
        if replaceable(new) {
            if old.cache_size() == new.cache_size()
                && old.min_ttl() == new.min_ttl()
                && old.max_ttl() == new.max_ttl()
            {
                reusable.cache_size = new.cache_size;
                reusable.min_ttl = new.min_ttl;
                reusable.max_ttl = new.max_ttl;
            }
            if let (Some(a), Some(b)) = (&old.upstream, &new.upstream)
                && a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(x, y)| parse_upstream(x).ok() == parse_upstream(y).ok())
            {
                reusable.upstream.clone_from(&new.upstream);
            }
        }
        if reusable == *new {
            resources.insert(new.name.clone(), resource.clone());
        } else {
            ensure!(
                replaceable(new),
                "changing {} backend requires restart",
                new.kind.as_str()
            );
        }
    }
    ensure!(
        previous.into_values().all(replaceable),
        "removing a managed backend requires restart"
    );
    Ok(Plan {
        resources,
        intervals,
        acl,
        rrl,
        views,
    })
}

pub(super) fn replaceable(plugin: &PluginConfig) -> bool {
    matches!(plugin.kind, PluginKind::Native | PluginKind::Forward)
}
