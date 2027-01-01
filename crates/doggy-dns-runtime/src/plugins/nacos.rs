use super::{Resource, parse_zone_list};
use anyhow::{Context, Result};
use doggy_dns_basic::NacosPluginConfig;
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::watcher::{NacosServiceWatcher, ServiceFilter};
use doggy_dns_plugin::authority::AuthorityHandler;
use hickory_server::proto::rr::Name;
use std::sync::Arc;

/// Control-plane view of one Nacos watcher.
pub(crate) struct NacosWatcher {
    inner: Arc<NacosServiceWatcher>,
}

impl NacosWatcher {
    pub(crate) fn subscribed_count(&self) -> usize {
        self.inner.subscribed_count()
    }

    fn watcher(&self) -> &Arc<NacosServiceWatcher> {
        &self.inner
    }
}

pub(super) async fn build_resource(settings: &NacosPluginConfig, index: usize) -> Result<Resource> {
    let (server_addr, namespace, group) = settings.connection(index)?;
    let filter = ServiceFilter::from_config(settings.service_pattern.as_deref())
        .context(format!("plugins[{index}].service_pattern"))?;
    let watcher = NacosServiceWatcher::new_with_auth(
        server_addr,
        namespace,
        group,
        filter,
        settings.max_subscriptions(),
        settings.credentials(index)?,
    )
    .await?;
    Ok(Resource::Nacos(Arc::new(NacosWatcher { inner: watcher })))
}

pub(super) fn authority(
    watcher: &NacosWatcher,
    settings: &NacosPluginConfig,
    index: usize,
) -> Result<Arc<dyn AuthorityHandler>> {
    let nameservers = settings
        .nameservers
        .iter()
        .enumerate()
        .map(|(ns_index, value)| {
            let fqdn = if value.ends_with('.') {
                value.clone()
            } else {
                format!("{value}.")
            };
            Name::from_ascii(&fqdn)
                .with_context(|| format!("plugins[{index}].nameservers[{ns_index}] '{value}'"))
        })
        .collect::<Result<Vec<_>>>()?;
    let zones = parse_zone_list(index, &settings.zones)?;
    Ok(NacosAuthority::with_nameservers(
        Arc::clone(watcher.watcher()),
        zones,
        settings.ttl(),
        nameservers,
    )
    .into_authority(settings.authoritative))
}
