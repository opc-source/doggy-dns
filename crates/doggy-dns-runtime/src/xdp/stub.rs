//! No-op stand-in for the XDP fast path.
//!
//! Selected when the `xdp` feature is off or the target is not Linux. Mirrors
//! the surface of the Linux module so `main.rs` needs no cfg branches beyond
//! the module choice itself.

use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_basic::ViewCatalog;
use doggy_dns_basic::acl::CompiledAcl;
use doggy_dns_basic::rrl::CompiledRrl;
use doggy_dns_observability::XdpMetrics;
use doggy_dns_plugin::Middleware;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Nothing to keep alive: the fast path is not compiled in.
pub struct Xdp;

impl Xdp {
    pub fn enabled(&self) -> bool {
        false
    }

    /// No fast path, so no cache for the control plane to purge.
    pub fn take_cache_purge(&mut self) -> Option<Arc<dyn crate::cache_admin::XdpCachePurge>> {
        None
    }

    /// No fast path, so no kernel ACL to sync.
    pub fn take_acl_sink(&mut self) -> Option<Arc<dyn doggy_dns_core::security::AclKernelSink>> {
        None
    }

    /// No fast path, so no kernel RRL to sync.
    pub fn take_rrl_sink(&mut self) -> Option<Arc<dyn doggy_dns_core::security::RrlKernelSink>> {
        None
    }

    /// No fast path, so no coordinated kernel publisher.
    pub fn take_kernel_port(&mut self) -> Option<Arc<dyn crate::kernel::KernelPort>> {
        None
    }
}

pub fn init(
    config: &DoggyDnsConfig,
    _middlewares: &mut Vec<Arc<dyn Middleware>>,
    _views: &ViewCatalog,
    _compiled_acl: &CompiledAcl,
    _compiled_rrl: &CompiledRrl,
) -> Xdp {
    if config.xdp.enabled {
        #[cfg(not(feature = "xdp"))]
        tracing::warn!(
            "xdp.enabled requires a binary built with the `xdp` cargo feature; \
             continuing without the fast path"
        );
        #[cfg(feature = "xdp")]
        tracing::warn!("xdp.enabled requires Linux; continuing without the fast path");
    }
    Xdp
}

pub fn start_stats(
    _xdp: &mut Xdp,
    _metrics: Option<Arc<XdpMetrics>>,
    _period: Duration,
) -> Option<(watch::Sender<bool>, JoinHandle<()>)> {
    None
}
