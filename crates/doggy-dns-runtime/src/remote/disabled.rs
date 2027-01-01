use super::{Startup, Wake};
use anyhow::Result;
use doggy_dns_basic::Bootstrap;
use doggy_dns_basic::LoadedConfig;
use doggy_dns_control::live::LiveState;
use doggy_dns_control::reload_control::LoadedFrom;
use std::sync::Arc;
use tokio::task::JoinHandle;

pub(super) async fn connect(bootstrap: Arc<Bootstrap>) -> Result<Startup> {
    let _ = bootstrap;
    anyhow::bail!(
        "Nacos configuration source requires a binary built with the `nacos` cargo feature"
    );
}

pub(crate) struct Remote;

impl Remote {
    pub(crate) async fn dry_run_candidate(
        &self,
    ) -> Result<LoadedConfig, crate::reload::ReloadError> {
        Err(crate::reload::ReloadError::failed(anyhow::anyhow!(
            "Nacos configuration source requires the `nacos` cargo feature"
        )))
    }

    pub(crate) fn loaded_from(&self) -> LoadedFrom {
        LoadedFrom::Nacos
    }

    pub(crate) fn lkg_since(&self) -> Option<u64> {
        None
    }

    pub(crate) fn persisted_probe(
        &self,
    ) -> Option<Box<dyn Fn() -> (bool, bool, bool, bool) + Send + Sync>> {
        None
    }

    pub(crate) fn start(
        &mut self,
        _live: &mut LiveState,
        _on_persist_failure: Option<super::PersistFailureRecorder>,
    ) -> JoinHandle<()> {
        tokio::spawn(async {})
    }

    pub(crate) async fn wait(&mut self) -> Wake {
        Wake::Poll
    }

    pub(crate) async fn reload(
        &mut self,
        _notified: Option<Arc<str>>,
        _expected_generation: Option<u64>,
        _coordinator: &mut crate::reload::Coordinator,
        _dns: &tokio::runtime::Handle,
    ) -> Result<bool, crate::reload::ReloadError> {
        Err(crate::reload::ReloadError::failed(anyhow::anyhow!(
            "Nacos configuration source requires the `nacos` cargo feature"
        )))
    }
}
