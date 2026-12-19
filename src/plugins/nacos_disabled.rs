use super::Resource;
use anyhow::{Result, anyhow};
use doggy_dns_core::config::NacosPluginConfig;
use doggy_dns_plugin::authority::AuthorityHandler;
use std::sync::Arc;

pub(crate) struct NacosWatcher;

impl NacosWatcher {
    pub(crate) fn subscribed_count(&self) -> usize {
        0
    }
}

pub(super) async fn build_resource(
    _settings: &NacosPluginConfig,
    index: usize,
) -> Result<Resource> {
    anyhow::bail!(
        "plugins[{index}]: this binary was built without the `nacos` feature; \
         rebuild with `--features nacos`"
    )
}

pub(super) fn authority(
    _watcher: &NacosWatcher,
    _settings: &NacosPluginConfig,
    _index: usize,
) -> Result<Arc<dyn AuthorityHandler>> {
    Err(anyhow!(
        "this binary was built without the `nacos` feature; rebuild with `--features nacos`"
    ))
}
