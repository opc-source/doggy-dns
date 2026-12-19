//! Configuration delivery is independent of Nacos Naming and its SDK cache.
#[cfg(feature = "nacos")]
#[path = "nacos.rs"]
mod backend;
#[cfg(not(feature = "nacos"))]
#[path = "disabled.rs"]
mod backend;
#[cfg(feature = "nacos")]
mod lkg;

use anyhow::Result;
pub(crate) use backend::Remote;
use doggy_dns_core::config::{LoadedConfig, StartupFile};
use std::sync::Arc;

pub(crate) struct Startup {
    pub loaded: LoadedConfig,
    pub remote: Option<Remote>,
}

impl Startup {
    pub async fn connect(file: StartupFile) -> Result<Self> {
        match file {
            StartupFile::Local(loaded) => Ok(Self {
                loaded: *loaded,
                remote: None,
            }),
            StartupFile::Nacos(bootstrap) => backend::connect(Arc::from(bootstrap)).await,
        }
    }
}
