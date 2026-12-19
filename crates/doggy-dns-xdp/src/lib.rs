#[cfg(target_os = "linux")]
pub mod acl;
pub mod cache;
pub mod interface;
pub mod kernel_log;
#[cfg(target_os = "linux")]
mod kernel_maps;
pub mod middleware;
pub mod pin;
#[cfg(target_os = "linux")]
pub mod program;
#[cfg(target_os = "linux")]
pub mod rrl;
pub mod stats;
pub mod types;
#[cfg(target_os = "linux")]
mod views;

#[cfg(target_os = "linux")]
pub use acl::XdpAcl;
#[cfg(target_os = "linux")]
pub use middleware::XdpCacheMiddleware;
#[cfg(target_os = "linux")]
pub use program::{XdpManager, XdpRuntimeConfigMap};
#[cfg(target_os = "linux")]
pub use rrl::XdpRrl;
#[cfg(target_os = "linux")]
pub use views::XdpViews;

// Component benchmarks in this crate are re-measured against main
// on every PR by the xdp-component-bench job in .github/workflows/xdp-ci.yml.
