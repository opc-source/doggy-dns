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
use doggy_dns_basic::{LoadedConfig, StartupFile};
use std::sync::Arc;

/// Called once per failed LKG persist so metrics do not depend on a later poll.
pub(crate) type PersistFailureRecorder = Arc<dyn Fn(u64) + Send + Sync>;

/// Why the reload driver woke up for a remote source.
#[cfg_attr(not(feature = "nacos"), allow(dead_code))]
pub(crate) enum Wake {
    /// A listener notification arrived (or SIGHUP forced a read).
    Notified(Option<Arc<str>>),
    /// The no-listener fallback timer expired; the driver still reads the
    /// configuration, but an unchanged read is not a reload event.
    Poll,
}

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
