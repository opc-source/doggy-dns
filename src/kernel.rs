//! Kernel policy publication shared by MCP overrides and coordinated reloads.

use doggy_dns_core::config::ViewCatalog;
use doggy_dns_core::config::acl::CompiledAcl;
use doggy_dns_core::config::rrl::CompiledRrl;
use std::sync::Arc;

/// Complete user-space policy state to push into the kernel after publication.
#[derive(Clone)]
#[cfg_attr(not(all(feature = "xdp", target_os = "linux")), allow(dead_code))]
pub(crate) struct KernelUpdate {
    pub(crate) acl: CompiledAcl,
    pub(crate) rrl: CompiledRrl,
    /// Whether the ACL rules need rebuilding; the header is always rewritten.
    pub(crate) acl_changed: bool,
    /// Whether the RRL maps need rebuilding.
    pub(crate) rrl_changed: bool,
    pub(crate) views: Option<Arc<ViewCatalog>>,
}

/// Kernel maps behind a coordinated reload. A stub platform provides no port.
pub(crate) trait KernelPort: Send + Sync {
    /// Install the bypass before the user snapshot is published. On failure the
    /// reload is rejected and both old policies stay active.
    fn begin_reload(&self) -> Result<(), String>;
    /// Rebuild the changed maps and release the bypass. Failure leaves the
    /// bypass active and schedules a retry of this version.
    fn finish_reload(&self, update: KernelUpdate) -> Result<(), String>;
    fn pending(&self) -> bool {
        false
    }
}
