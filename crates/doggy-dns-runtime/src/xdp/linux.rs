//! XDP fast-path wiring for Linux builds with the `xdp` feature.
//!
//! Selected by cfg in `main.rs`; the stub counterpart keeps the same surface
//! so `async_main` itself stays free of cfg branches.

use crate::cache_admin::XdpCachePurge;
use crate::kernel::{KernelPort, KernelUpdate};
use doggy_dns_basic::DoggyDnsConfig;
use doggy_dns_basic::ViewCatalog;
use doggy_dns_basic::acl::CompiledAcl;
use doggy_dns_basic::rrl::CompiledRrl;
use doggy_dns_core::security::{AclKernelSink, RrlKernelSink};
use doggy_dns_observability::XdpMetrics;
use doggy_dns_plugin::Middleware;
use doggy_dns_xdp::cache::{DnsCacheMap, PurgeFilter, name_hash};
use doggy_dns_xdp::{
    XdpAcl, XdpCacheMiddleware, XdpManager, XdpRrl, XdpRuntimeConfigMap, XdpViews,
};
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
    runtime: XdpRuntimeConfigMap,
}

/// The policy target a pending kernel publication still owes the maps: the
/// effective ACL header plus the tables whose rebuild has not completed yet.
struct KernelTarget {
    acl: CompiledAcl,
    rrl: doggy_dns_basic::rrl::CompiledRrl,
    acl_dirty: bool,
    rrl_dirty: bool,
    /// `Some` means the view tables still owe a rewrite.
    views: Option<Arc<ViewCatalog>>,
}

struct KernelState {
    maps: KernelMaps,
    target: Option<KernelTarget>,
    /// Reload generation of the running background retry task, if any.
    retry_version: Option<u64>,
    /// Latest effective ACL policy, kept so a failed RRL-only rebuild can
    /// still finish the ACL switch on retry (and vice versa).
    acl: CompiledAcl,
    rrl: doggy_dns_basic::rrl::CompiledRrl,
}

struct KernelShared {
    state: Mutex<KernelState>,
    generation: AtomicU64,
    pending: AtomicBool,
}

/// Publish a target behind the bypass, rebuilding only the maps it marks
/// dirty, and release the bypass with the final ACL header once they succeed.
fn publish_target(maps: &mut KernelMaps, target: &KernelTarget) -> Result<(), String> {
    maps.acl.begin_bypass()?;
    if target.acl_dirty {
        maps.acl.install_rules(&target.acl)?;
    }
    if target.rrl_dirty {
        maps.rrl.apply(&target.rrl)?;
    }
    if let Some(views) = &target.views {
        let Some(view_maps) = maps.views.as_mut() else {
            return Err("XDP view maps are unavailable".to_string());
        };
        view_maps.apply(views)?;
        maps.runtime.set_views_enabled(!views.is_empty())?;
    }
    maps.acl.finish_policy(&target.acl)
}

/// Publish one target and record whether it is now active or still pending.
fn publish_and_record(
    shared: &KernelShared,
    state: &mut KernelState,
    target: KernelTarget,
) -> Result<(), String> {
    let result = publish_target(&mut state.maps, &target);
    if result.is_ok() {
        state.target = None;
        shared.pending.store(false, Ordering::Release);
    } else {
        state.target = Some(target);
        shared.pending.store(true, Ordering::Release);
    }
    result
}

enum RetryStep {
    Done,
    Retry(String),
}

/// Start a background retry unless one is already running for `version`.
///
/// The caller holds the `state` lock, and the task clears its own marker under
/// that same lock before it stops, so a retry finishing as another failure
/// arrives can never lose the new retry.
///
/// The task is detached and ends with the management runtime, like the kernel
/// log drain. Each attempt runs on the blocking pool: `publish_target` writes
/// BPF maps synchronously, and this task shares the single-threaded management
/// runtime with the control plane and health probes.
fn spawn_retry(shared: &Arc<KernelShared>, state: &mut KernelState, version: u64) {
    if state.retry_version == Some(version) {
        return;
    }
    state.retry_version = Some(version);
    let shared = Arc::clone(shared);
    tokio::spawn(async move {
        let mut delay = 1u64;
        loop {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            let shared = Arc::clone(&shared);
            let result = tokio::task::spawn_blocking(move || {
                let mut state = match shared.state.lock() {
                    Ok(state) => state,
                    Err(_) => return RetryStep::Done,
                };
                if state.retry_version != Some(version)
                    || shared.generation.load(Ordering::Acquire) != version
                {
                    if state.retry_version == Some(version) {
                        state.retry_version = None;
                    }
                    return RetryStep::Done;
                }
                let KernelState {
                    maps,
                    target: target_slot,
                    retry_version,
                    ..
                } = &mut *state;
                let Some(target) = target_slot.as_ref() else {
                    shared.pending.store(false, Ordering::Release);
                    *retry_version = None;
                    return RetryStep::Done;
                };
                match publish_target(maps, target) {
                    Ok(()) => {
                        *target_slot = None;
                        shared.pending.store(false, Ordering::Release);
                        *retry_version = None;
                        RetryStep::Done
                    }
                    Err(error) => RetryStep::Retry(error),
                }
            })
            .await;
            match result {
                Ok(RetryStep::Done) => return,
                Ok(RetryStep::Retry(error)) => {
                    tracing::warn!(%error, "kernel policy retry failed");
                    delay = (delay * 2).min(60);
                }
                Err(error) => {
                    tracing::warn!(%error, "kernel policy retry task failed");
                    delay = (delay * 2).min(60);
                }
            }
        }
    });
}

enum KernelPolicy {
    Acl(CompiledAcl),
    Rrl(doggy_dns_basic::rrl::CompiledRrl),
}

/// Apply one runtime override. A pending publication or a failed rebuild keeps
/// the latest effective policies in `target` and schedules a retry, the same
/// way a reload publication does; a successful write clears the pending flag.
fn apply_override(shared: &Arc<KernelShared>, policy: KernelPolicy) -> Result<(), String> {
    let mut state = shared
        .state
        .lock()
        .map_err(|_| "XDP policy handle poisoned".to_string())?;
    let version = shared.generation.load(Ordering::Acquire);
    let mut target = match state.target.take() {
        Some(target) => target,
        None => KernelTarget {
            acl: state.acl.clone(),
            rrl: state.rrl.clone(),
            acl_dirty: false,
            rrl_dirty: false,
            views: None,
        },
    };
    match &policy {
        KernelPolicy::Acl(acl) => {
            state.acl = acl.clone();
            target.acl = acl.clone();
            target.acl_dirty = true;
        }
        KernelPolicy::Rrl(rrl) => {
            state.rrl = rrl.clone();
            target.rrl = rrl.clone();
            target.rrl_dirty = true;
        }
    }
    let result = publish_and_record(shared, &mut state, target);
    if result.is_err() {
        spawn_retry(shared, &mut state, version);
    }
    result
}

/// Serialises kernel-map writes behind the core ACL writer lock.
struct KernelAcl(Arc<KernelShared>);

impl AclKernelSink for KernelAcl {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        apply_override(&self.0, KernelPolicy::Acl(policy.clone()))
    }
}

/// Serialises kernel RRL writes behind the core RRL writer lock.
struct KernelRrl(Arc<KernelShared>);

impl RrlKernelSink for KernelRrl {
    fn apply(&self, policy: &doggy_dns_basic::rrl::CompiledRrl) -> Result<(), String> {
        apply_override(&self.0, KernelPolicy::Rrl(policy.clone()))
    }
}

#[derive(Clone)]
struct KernelReload(Arc<KernelShared>);

impl KernelPort for KernelReload {
    fn begin_reload(&self) -> Result<(), String> {
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| "XDP policy handle poisoned".to_string())?;
        state.maps.acl.begin_bypass()?;
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn pending(&self) -> bool {
        self.0.pending.load(Ordering::Acquire)
    }

    fn finish_reload(&self, update: KernelUpdate) -> Result<(), String> {
        let result = {
            let mut state = self
                .0
                .state
                .lock()
                .map_err(|_| "XDP policy handle poisoned".to_string())?;
            let version = self.0.generation.load(Ordering::Acquire);
            // A previous failed publication may still owe the kernel tables,
            // even when this candidate did not change them again.
            let pending = state.target.take();
            let (acl_dirty, rrl_dirty, inherited_views) = match pending {
                Some(target) => (target.acl_dirty, target.rrl_dirty, target.views),
                None => (false, false, None),
            };
            let target = KernelTarget {
                acl: update.acl,
                rrl: update.rrl,
                acl_dirty: update.acl_changed || acl_dirty,
                rrl_dirty: update.rrl_changed || rrl_dirty,
                views: update.views.or(inherited_views),
            };
            state.acl = target.acl.clone();
            state.rrl = target.rrl.clone();
            let result = publish_and_record(&self.0, &mut state, target);
            if result.is_err() {
                spawn_retry(&self.0, &mut state, version);
            }
            result
        };
        if let Err(error) = &result {
            tracing::warn!(%error, "kernel policy publication pending; retrying");
        }
        result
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
    compiled_acl: &CompiledAcl,
    compiled_rrl: &CompiledRrl,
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
        compiled_acl,
        compiled_rrl,
        views,
    ) {
        Ok(mut mgr) => {
            let acl_maps = mgr.take_acl();
            let rrl_maps = mgr.take_rrl();
            let view_maps = mgr.take_views();
            let runtime_config = mgr.take_runtime_config();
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
                hook_mode = %config.xdp.hook_mode,
                refresh_mode = %config.xdp.refresh_mode,
                refresh_lease_secs = config.xdp.refresh_lease_secs,
                acl_enabled = config.acl.enabled,
                "XDP fast path enabled"
            );
            Xdp {
                manager: Some(mgr),
                purge,
                kernel: Some(Arc::new(KernelShared {
                    state: Mutex::new(KernelState {
                        maps: KernelMaps {
                            acl: acl_maps,
                            rrl: rrl_maps,
                            views: Some(view_maps),
                            runtime: runtime_config,
                        },
                        target: None,
                        retry_version: None,
                        acl: compiled_acl.clone(),
                        rrl: compiled_rrl.clone(),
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
