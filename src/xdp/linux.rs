//! XDP fast-path wiring for Linux builds with the `xdp` feature.
//!
//! Selected by cfg in `main.rs`; the stub counterpart keeps the same surface
//! so `async_main` itself stays free of cfg branches.

use crate::cache_admin::XdpCachePurge;
use crate::kernel::{KernelPort, KernelUpdate};
use doggy_dns_core::config::DoggyDnsConfig;
use doggy_dns_core::config::ViewCatalog;
use doggy_dns_core::config::acl::CompiledAcl;
use doggy_dns_core::security::{AclKernelSink, RrlKernelSink};
use doggy_dns_observability::XdpMetrics;
use doggy_dns_plugin::Middleware;
use doggy_dns_xdp::cache::{DnsCacheMap, PurgeFilter, name_hash};
use doggy_dns_xdp::{XdpAcl, XdpCacheMiddleware, XdpManager, XdpRrl, XdpViews};
use hickory_server::proto::rr::{Name, RecordType};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    kernel: Option<Arc<KernelShared>>,
}

struct KernelMaps {
    acl: XdpAcl,
    rrl: XdpRrl,
    views: Option<XdpViews>,
}

struct KernelShared {
    maps: Mutex<KernelMaps>,
    generation: AtomicU64,
    pending: AtomicBool,
}

/// Serialises kernel-map writes behind the core ACL writer lock.
struct KernelAcl(Arc<KernelShared>);

impl AclKernelSink for KernelAcl {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        let result = self
            .0
            .maps
            .lock()
            .map_err(|_| "XDP ACL handle poisoned".to_string())?
            .acl
            .apply(policy);
        if result.is_ok() {
            self.0.pending.store(false, Ordering::Release);
        }
        result
    }
}

/// Serialises kernel RRL writes behind the core RRL writer lock.
struct KernelRrl(Arc<KernelShared>);

impl RrlKernelSink for KernelRrl {
    fn apply(&self, policy: &doggy_dns_core::config::rrl::CompiledRrl) -> Result<(), String> {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        let result = self
            .0
            .maps
            .lock()
            .map_err(|_| "XDP RRL handle poisoned".to_string())?
            .rrl
            .apply(policy);
        if result.is_ok() {
            self.0.pending.store(false, Ordering::Release);
        }
        result
    }
}

#[derive(Clone)]
struct KernelReload(Arc<KernelShared>);

fn publish_locked(maps: &mut KernelMaps, update: &KernelUpdate) -> Result<(), String> {
    if update.acl_changed {
        maps.acl.install_rules(&update.acl)?;
    }
    if update.rrl_changed {
        maps.rrl.apply(&update.rrl)?;
    }
    if let Some(views) = &update.views
        && let Some(view_maps) = &mut maps.views
    {
        view_maps.apply(views)?;
    }
    maps.acl.finish_policy(&update.acl)
}

impl KernelPort for KernelReload {
    fn begin_reload(&self) -> Result<(), String> {
        let mut maps = self
            .0
            .maps
            .lock()
            .map_err(|_| "XDP policy handle poisoned".to_string())?;
        maps.acl.begin_bypass()?;
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn pending(&self) -> bool {
        self.0.pending.load(Ordering::Acquire)
    }

    fn finish_reload(&self, update: KernelUpdate) -> Result<(), String> {
        let version = self.0.generation.load(Ordering::Acquire);
        let result = {
            let mut maps = self
                .0
                .maps
                .lock()
                .map_err(|_| "XDP policy handle poisoned".to_string())?;
            publish_locked(&mut maps, &update)
        };
        match result {
            Ok(()) => {
                if self.0.generation.load(Ordering::Acquire) == version {
                    self.0.pending.store(false, Ordering::Release);
                }
                Ok(())
            }
            Err(error) => {
                self.0.pending.store(true, Ordering::Release);
                let shared = Arc::clone(&self.0);
                tokio::spawn(async move {
                    let mut delay = 1u64;
                    loop {
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        if shared.generation.load(Ordering::Acquire) != version {
                            return;
                        }
                        let attempt = {
                            let mut maps = match shared.maps.lock() {
                                Ok(maps) => maps,
                                Err(_) => return,
                            };
                            if shared.generation.load(Ordering::Acquire) != version {
                                return;
                            }
                            publish_locked(&mut maps, &update)
                        };
                        match attempt {
                            Ok(()) => {
                                if shared.generation.load(Ordering::Acquire) == version {
                                    shared.pending.store(false, Ordering::Release);
                                }
                                return;
                            }
                            Err(error) => {
                                tracing::warn!(%error, "kernel policy retry failed");
                                delay = (delay * 2).min(60);
                            }
                        }
                    }
                });
                Err(error)
            }
        }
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

    /// Hand `Acl` its kernel sync sink.
    pub fn take_acl_sink(&mut self) -> Option<Arc<dyn AclKernelSink>> {
        self.kernel
            .as_ref()
            .map(|shared| Arc::new(KernelAcl(Arc::clone(shared))) as Arc<dyn AclKernelSink>)
    }

    /// Hand `Rrl` its kernel sync sink.
    pub fn take_rrl_sink(&mut self) -> Option<Arc<dyn RrlKernelSink>> {
        self.kernel
            .as_ref()
            .map(|shared| Arc::new(KernelRrl(Arc::clone(shared))) as Arc<dyn RrlKernelSink>)
    }

    /// Hand the reload coordinator the coordinated policy publisher.
    pub fn take_kernel_port(&mut self) -> Option<Arc<dyn KernelPort>> {
        self.kernel
            .as_ref()
            .map(|shared| Arc::new(KernelReload(Arc::clone(shared))) as Arc<dyn KernelPort>)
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
            kernel: None,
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
            let view_maps = mgr.take_views();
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
                kernel: Some(Arc::new(KernelShared {
                    maps: Mutex::new(KernelMaps {
                        acl: acl_maps,
                        rrl: rrl_maps,
                        views: Some(view_maps),
                    }),
                    generation: AtomicU64::new(0),
                    pending: AtomicBool::new(false),
                })),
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
                kernel: None,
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
