//! XDP fast-path wiring for Linux builds with the `xdp` feature.
//!
//! Selected by cfg in `main.rs`; the stub counterpart keeps the same surface
//! so `async_main` itself stays free of cfg branches.

use crate::cache_admin::XdpCachePurge;
use doggy_dns_core::config::DoggyDnsConfig;
use doggy_dns_core::config::ViewCatalog;
use doggy_dns_core::config::acl::CompiledAcl;
use doggy_dns_core::security::{AclKernelSink, RrlKernelSink};
use doggy_dns_observability::XdpMetrics;
use doggy_dns_plugin::Middleware;
use doggy_dns_xdp::cache::{DnsCacheMap, PurgeFilter, name_hash};
use doggy_dns_xdp::{XdpAcl, XdpCacheMiddleware, XdpManager, XdpRrl};
use hickory_server::proto::rr::{Name, RecordType};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Owns the [`XdpManager`] and the control plane's purge handle.
///
/// The manager must stay alive for the server lifetime — dropping it detaches
/// the XDP program from the interface.
pub struct Xdp {
    manager: Option<XdpManager>,
    purge: Option<Arc<dyn XdpCachePurge>>,
    acl: Option<XdpAcl>,
    rrl: Option<XdpRrl>,
}

/// Serialises kernel-map writes behind the core ACL writer lock.
struct KernelAcl(Mutex<XdpAcl>);

impl AclKernelSink for KernelAcl {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "XDP ACL handle poisoned".to_string())?
            .apply(policy)
    }
}

/// Serialises kernel RRL writes behind the core RRL writer lock.
struct KernelRrl(Mutex<XdpRrl>);

impl RrlKernelSink for KernelRrl {
    fn apply(&self, policy: &doggy_dns_core::config::rrl::CompiledRrl) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "XDP RRL handle poisoned".to_string())?
            .apply(policy)
    }
}

impl Xdp {
    /// Whether the kernel fast path is active.
    pub fn enabled(&self) -> bool {
        self.manager.is_some()
    }

    /// Hand the control plane its purge handle, once.
    pub fn take_cache_purge(&mut self) -> Option<Arc<dyn XdpCachePurge>> {
        self.purge.take()
    }

    /// Hand `Acl` its kernel sync sink, once.
    pub fn take_acl_sink(&mut self) -> Option<Arc<dyn AclKernelSink>> {
        self.acl
            .take()
            .map(|maps| Arc::new(KernelAcl(Mutex::new(maps))) as Arc<dyn AclKernelSink>)
    }

    /// Hand `Rrl` its kernel sync sink, once.
    pub fn take_rrl_sink(&mut self) -> Option<Arc<dyn RrlKernelSink>> {
        self.rrl
            .take()
            .map(|maps| Arc::new(KernelRrl(Mutex::new(maps))) as Arc<dyn RrlKernelSink>)
    }
}

/// The second file descriptor on the cache map, so the control plane can delete
/// entries without borrowing the middleware's handle.
struct MapPurger(Mutex<DnsCacheMap>);

impl XdpCachePurge for MapPurger {
    fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String> {
        let filter = PurgeFilter {
            name_hashes: names.iter().map(name_hash).collect(),
            qtypes: record_types.iter().map(|&t| u16::from(t)).collect(),
        };
        self.0
            .lock()
            .map_err(|_| "purge handle poisoned".to_string())?
            .purge(Some(&filter))
            .map_err(|error| format!("{error:#}"))
    }

    fn purge_all(&self) -> Result<u64, String> {
        self.0
            .lock()
            .map_err(|_| "purge handle poisoned".to_string())?
            .purge(None)
            .map_err(|error| format!("{error:#}"))
    }
}

/// Initialize the XDP fast-path middleware and manager.
///
/// On success the cache middleware is appended to `middlewares`. A failed
/// initialization is logged and degrades to running without the fast path.
///
/// `views` is the same compiled catalog the handler selects from, so the kernel
/// key's view id and the userspace verdict cannot disagree.
pub fn init(
    config: &DoggyDnsConfig,
    middlewares: &mut Vec<Arc<dyn Middleware>>,
    views: &ViewCatalog,
) -> Xdp {
    if !config.xdp.enabled {
        return Xdp {
            manager: None,
            purge: None,
            acl: None,
            rrl: None,
        };
    }
    match XdpManager::new(
        &config.xdp,
        config.server.port,
        &config.acl,
        &config.rrl,
        views,
    ) {
        Ok(mut mgr) => {
            let acl_maps = mgr.take_acl();
            let rrl_maps = mgr.take_rrl();
            let cache = mgr.take_cache();
            // A second descriptor on the same BPF map. The middleware keeps the
            // original, so the kill switch stays available if this fails.
            let purge = match cache.try_clone() {
                Ok(handle) => {
                    Some(Arc::new(MapPurger(Mutex::new(handle))) as Arc<dyn XdpCachePurge>)
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "failed to duplicate the XDP cache for control-plane purge; \
                         flush_cache will not touch XDP"
                    );
                    None
                }
            };
            let middleware = XdpCacheMiddleware::new(cache, &config.xdp);
            middlewares.push(Arc::new(middleware));
            // Drain kernel-side failure records into tracing. The task is
            // cancelled with the runtime, so it needs no shutdown handle.
            if let Some(logger) = mgr.take_log() {
                doggy_dns_xdp::kernel_log::spawn_log_flush(logger);
            }
            tracing::info!(
                interface = %mgr.interface,
                attach_mode = %config.xdp.attach_mode,
                refresh_mode = %config.xdp.refresh_mode,
                refresh_lease_secs = config.xdp.refresh_lease_secs,
                acl_enabled = config.acl.enabled,
                "XDP fast path enabled"
            );
            Xdp {
                manager: Some(mgr),
                purge,
                acl: Some(acl_maps),
                rrl: Some(rrl_maps),
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "failed to initialize XDP fast path, continuing without it"
            );
            Xdp {
                manager: None,
                purge: None,
                acl: None,
                rrl: None,
            }
        }
    }
}

/// Start the XDP counter poller when the fast path and OTLP metrics are both on.
///
/// Returns the stop sender and the task handle. The closure keeps the
/// observability crate independent of the XDP crate: only this module knows
/// both.
pub fn start_stats(
    xdp: &mut Xdp,
    metrics: Option<Arc<XdpMetrics>>,
    period: Duration,
) -> Option<(watch::Sender<bool>, JoinHandle<()>)> {
    let manager = xdp.manager.as_mut()?;
    // Take the reader even when metrics are off so the state machine matches
    // the original single-shot take.
    let reader = manager.take_stats();
    let Some(metrics) = metrics else {
        tracing::warn!(
            "XDP fast path is enabled but OTLP metrics are disabled; \
             kernel-side counters will not be exported"
        );
        return None;
    };

    let (stop, stop_rx) = watch::channel(false);
    let handle =
        doggy_dns_xdp::stats::spawn_stats_poller(reader, period, stop_rx, move |label, count| {
            metrics.record(label, count)
        });
    Some((stop, handle))
}
