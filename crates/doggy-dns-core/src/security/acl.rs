//! Process-wide access-control policy, swappable at runtime.
//!
//! The matcher itself lives in [`doggy_dns_basic::acl`] and is immutable; this
//! layer owns which one is current. A query reads one `ArcSwap` pointer, so it
//! sees either the whole previous policy or the whole next one — never a mix of
//! the two lists.
//!
//! `enabled` is the only per-query state read on the disabled path (and the
//! only thing a `set`/`reset` can leave momentarily stale): the flag is armed
//! *after* the new policy is published, with a release store paired with the
//! acquire load on the query path, so an in-flight query during a swap can only
//! ever fall back to `Allow` under the outgoing policy — it never refuses on a
//! half-installed table. [`CompiledAcl::decide`] re-checks the policy's own
//! flag, so the decision itself always comes from the policy that was loaded.
//!
//! Writers are serialized by [`Acl::writer`]: two concurrent `set`/`reset` calls
//! would otherwise interleave their two stores and leave the fast-path flag
//! describing the other writer's policy — the flag off with an enabled deny
//! table installed, which is a silent fail-open that `status` still reports as
//! enabled. The lock turns each call into one policy-then-flag install.
//!
//! `denied`/`dropped` are cumulative: neither `set` nor `reset` clears them,
//! because they count what the server has done, not what the policy holds.

use arc_swap::ArcSwap;
use doggy_dns_basic::acl::{AclConfig, AclDecision, CompiledAcl};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Kernel-ACL sync sink. An implementation must leave the kernel filter down
/// (or on its previous header when even the disable write fails) when it
/// errors, so the userspace policy stays the one authority.
pub trait AclKernelSink: Send + Sync {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String>;
}

/// The config that is in force together with its compiled form, swapped as one
/// pointer so a reader never pairs one policy's lists with another's action.
struct Effective {
    config: AclConfig,
    compiled: CompiledAcl,
}

struct PolicyState {
    baseline: Arc<Effective>,
    override_policy: Option<Arc<Effective>>,
}

/// The runtime policy shared by every request path and the control plane.
pub struct Acl {
    enabled: AtomicBool,
    effective: ArcSwap<Effective>,
    /// Serializes writers and holds the configured baseline plus any runtime
    /// override; the effective policy is whichever wins.
    writer: Mutex<PolicyState>,
    kernel: OnceLock<Arc<dyn AclKernelSink>>,
    denied: AtomicU64,
    dropped: AtomicU64,
}

/// Exclusive writer view used by a coordinated reload commit.
pub struct AclWriter<'a> {
    acl: &'a Acl,
    state: MutexGuard<'a, PolicyState>,
}

/// Snapshot of the policy in force plus the counters, built by [`Acl::status`]
/// for the control plane's runtime-status tool (`get_runtime_status`) and the
/// `set_acl` reply. `/readyz` never carries it.
#[derive(Debug, Clone)]
pub struct AclStatus {
    pub config: AclConfig,
    pub denied: u64,
    pub dropped: u64,
}

/// The one line a policy change logs: INFO names the shape (whether it is
/// enabled, the fallback, the action, the rule counts and whether it was a
/// reset), DEBUG carries the rules themselves. A denial is per-packet DEBUG
/// traffic, so the policy summary has to be visible without turning on DEBUG.
fn log_policy(event: &'static str, config: &AclConfig, reset: bool) {
    tracing::info!(
        enabled = config.enabled,
        default = ?config.default,
        action = ?config.action,
        allow_rules = config.allow.len(),
        deny_rules = config.deny.len(),
        reset,
        "{event}"
    );
    tracing::debug!(allow = ?config.allow, deny = ?config.deny, reset, "{event}: rules");
}

impl Acl {
    /// Builds the runtime from the startup config, failing with the same
    /// message `config.compile()` produces when a CIDR does not parse.
    pub fn new(config: AclConfig) -> Result<Arc<Self>, String> {
        let compiled = config.compile()?;
        // The default constructor is disabled, which is the common case; a
        // disabled policy is not worth an INFO line on every start.
        if config.enabled {
            log_policy("acl policy loaded at startup", &config, false);
        } else {
            tracing::debug!("acl policy loaded at startup: disabled");
        }
        let effective = Arc::new(Effective { config, compiled });
        let enabled = effective.config.enabled;
        Ok(Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            effective: ArcSwap::from(Arc::clone(&effective)),
            writer: Mutex::new(PolicyState {
                baseline: effective,
                override_policy: None,
            }),
            kernel: OnceLock::new(),
            denied: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }))
    }

    /// Decides one client. A refusal or drop is counted; an allow is not.
    pub fn check(&self, ip: IpAddr) -> AclDecision {
        let decision = self.peek(ip);
        match decision {
            AclDecision::Allow => {}
            AclDecision::Refuse => {
                self.denied.fetch_add(1, Ordering::Relaxed);
            }
            AclDecision::Drop => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        decision
    }

    /// Decide one client without recording a denial. Diagnostics only: the
    /// query path must keep using `check` so ACL counters stay truthful.
    pub fn peek(&self, ip: IpAddr) -> AclDecision {
        if !self.enabled.load(Ordering::Acquire) {
            return AclDecision::Allow;
        }
        self.effective.load().compiled.decide(ip)
    }

    fn publish_user(&self, effective: &Arc<Effective>) {
        self.effective.store(Arc::clone(effective));
        self.enabled
            .store(effective.config.enabled, Ordering::Release);
    }

    fn sync_kernel(&self, compiled: &CompiledAcl) {
        if let Some(sink) = self.kernel.get()
            && let Err(error) = sink.apply(compiled)
        {
            tracing::warn!(
                %error,
                "failed to sync ACL to the XDP kernel map; the kernel keeps its previous \
                 header (or stays disabled) and is logged here, not retried"
            );
        }
    }

    /// Acquire the single policy writer. The caller publishes the kernel copy
    /// and any baseline update while holding it.
    pub fn writer(&self) -> AclWriter<'_> {
        AclWriter {
            acl: self,
            state: self.writer.lock().expect("acl writer lock is not poisoned"),
        }
    }

    /// Replace the configured baseline while preserving a runtime override.
    /// Callers that own kernel synchronization use this through [`Self::writer`].
    pub fn apply_baseline(&self, config: AclConfig) -> Result<CompiledAcl, String> {
        let mut writer = self.writer();
        writer.replace_baseline(config)
    }

    /// Attach the kernel sync sink. Called once at startup; later `set`/`reset`
    /// calls push through it inside the writer lock.
    pub fn attach_kernel(&self, sink: Arc<dyn AclKernelSink>) {
        if self.kernel.set(sink).is_err() {
            tracing::warn!("acl kernel sink already attached; keeping the first one");
        }
    }

    /// Installs a replacement runtime override. The current one stays in force,
    /// counters and all, when `config` does not compile.
    pub fn set(&self, config: AclConfig) -> Result<(), String> {
        let compiled = config.compile()?;
        let mut writer = self.writer();
        if writer
            .state
            .override_policy
            .as_ref()
            .is_some_and(|current| current.config == config)
        {
            return Ok(());
        }
        let effective = Arc::new(Effective { config, compiled });
        writer.state.override_policy = Some(Arc::clone(&effective));
        self.publish_user(&effective);
        self.sync_kernel(&effective.compiled);
        drop(writer);
        log_policy("acl policy replaced at runtime", &effective.config, false);
        Ok(())
    }

    /// Restores the latest configured baseline.
    pub fn reset(&self) {
        let mut writer = self.writer();
        if writer.state.override_policy.is_none() {
            return;
        }
        let effective = Arc::clone(&writer.state.baseline);
        writer.state.override_policy = None;
        self.publish_user(&effective);
        self.sync_kernel(&effective.compiled);
        drop(writer);
        log_policy(
            "acl policy reset to the configured baseline",
            &effective.config,
            true,
        );
    }

    /// The policy in force and the cumulative counters.
    pub fn status(&self) -> AclStatus {
        let effective = self.effective.load();
        AclStatus {
            config: effective.config.clone(),
            denied: self.denied.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

impl AclWriter<'_> {
    /// Install a new configured baseline without touching kernel maps; the
    /// caller coordinates the bypass and map rebuild. An active override keeps
    /// the effective policy unchanged.
    pub fn replace_baseline(&mut self, config: AclConfig) -> Result<CompiledAcl, String> {
        let compiled = config.compile()?;
        Ok(self.replace_baseline_compiled(config, compiled))
    }

    /// Install a baseline whose policy was already compiled, so callers that
    /// validated it before opening the kernel bypass cannot fail afterwards.
    pub fn replace_baseline_compiled(
        &mut self,
        config: AclConfig,
        compiled: CompiledAcl,
    ) -> CompiledAcl {
        let effective = Arc::new(Effective { config, compiled });
        self.state.baseline = Arc::clone(&effective);
        let active = self.state.override_policy.clone().unwrap_or(effective);
        self.acl.publish_user(&active);
        active.compiled.clone()
    }

    pub fn active_compiled(&self) -> CompiledAcl {
        self.state
            .override_policy
            .as_ref()
            .unwrap_or(&self.state.baseline)
            .compiled
            .clone()
    }
}
