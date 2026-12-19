use super::Resource;
use anyhow::Result;
use doggy_dns_control::live::LiveState;
use doggy_dns_core::config::RecursivePluginConfig;

pub(crate) struct RecursivePlugin;

impl RecursivePlugin {
    pub(crate) fn register(&self, _live: &mut LiveState) {}

    pub(crate) fn start(&self) -> tokio::task::JoinHandle<()> {
        unreachable!("a recursive plugin cannot exist without the `recursor` feature")
    }
}

pub(super) struct Built {
    pub resource: Resource,
    pub runtime: Option<(tokio::runtime::Handle, &'static str)>,
    pub probe: Option<RecursivePlugin>,
}

pub(super) fn build(
    _settings: &RecursivePluginConfig,
    index: usize,
    _name: &str,
    _dns_handle: &tokio::runtime::Handle,
) -> Result<Built> {
    anyhow::bail!(
        "plugins[{index}]: this binary was built without the `recursor` feature; \
         rebuild with `--features recursor`"
    )
}
