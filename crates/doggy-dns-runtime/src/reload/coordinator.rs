use crate::cache_admin::{XdpCachePurge, build_cache_admin};
use crate::explain_admin::build_explain_admin;
use crate::plugins::{self, AuthorityBuild, Resources};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use doggy_dns_basic::validate::CompiledRuntime;
use doggy_dns_basic::{
    CompiledAcl, CompiledRrl, DoggyDnsConfig, LoadedConfig, ViewCatalog, ViewPolicy, load_config,
};
use doggy_dns_control::redact::sanitize_error_message;
use doggy_dns_control::reload_control::{PlannedChange, ReloadOutcome};
use doggy_dns_control::state::RuntimeTools;
use doggy_dns_control::{ConfigSnapshot, snapshots_from};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::middleware::logging::LoggingMiddleware;
use doggy_dns_core::security::{Acl, AclWriter, Rrl, RrlWriter};
use doggy_dns_plugin::Middleware;
use doggy_dns_sql::{PreparedViews, SqlAuthority};
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::plan::{Plan, RestartRequired, plan};
use super::report::{describe_changes, outcome};
use super::{CONFIG_READ_TIMEOUT, Deadline, KERNEL_SYNC_TIMEOUT, PREPARE_TIMEOUT};

struct Snapshot {
    handler: Arc<DoggyDnsHandler>,
    tools: Arc<RuntimeTools>,
}

#[derive(Clone)]
pub(crate) struct Runtime(Arc<ArcSwap<Snapshot>>);

impl Runtime {
    pub(crate) fn tools(&self) -> Arc<RuntimeTools> {
        self.0.load().tools.clone()
    }
}

#[async_trait]
impl RequestHandler for Runtime {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        let handler = self.0.load().handler.clone();
        handler
            .handle_request::<R, T>(request, response_handle)
            .await
    }
}

/// Process resources never get reconstructed by the local file reader.
pub(crate) struct Factory {
    pub(crate) middleware: Vec<Arc<dyn Middleware>>,
    pub(crate) acl: Arc<Acl>,
    pub(crate) rrl: Arc<Rrl>,
    pub(crate) views: ViewPolicy,
    pub(crate) kernel: Option<Arc<dyn crate::kernel::KernelPort>>,
    pub(crate) xdp_enabled: bool,
    pub(crate) purge: Option<Arc<dyn XdpCachePurge>>,
    pub(crate) rotation: AnswerRotation,
    pub(crate) dns_handle: tokio::runtime::Handle,
}

impl Factory {
    fn snapshot(
        &self,
        config: &DoggyDnsConfig,
        config_snapshot: ConfigSnapshot,
        build: AuthorityBuild,
        views: Arc<ViewCatalog>,
    ) -> Snapshot {
        let mut middleware = self.middleware.clone();
        if config.middleware.logging {
            middleware.insert(0, Arc::new(LoggingMiddleware));
        }
        let handler = Arc::new(
            DoggyDnsHandler::with_acl(
                middleware,
                Arc::new(build.chain),
                self.xdp_enabled,
                self.acl.clone(),
                self.rotation.with_enabled(config.response.rotate_answers),
            )
            .with_rrl(self.rrl.clone())
            .with_views(views),
        );
        let tools = Arc::new(RuntimeTools {
            plugins: snapshots_from(&config.plugins),
            config: config_snapshot,
            cache_control: build_cache_admin(
                self.purge.clone(),
                build.caches,
                handler.clone(),
                self.dns_handle.clone(),
            ),
            explain_control: build_explain_admin(handler.clone(), self.dns_handle.clone()),
        });
        Snapshot { handler, tools }
    }
}

/// Only the management task owns mutable configuration and the reuse index.
pub(crate) struct Coordinator {
    pub(crate) runtime: Runtime,
    factory: Factory,
    path: std::path::PathBuf,
    config: DoggyDnsConfig,
    resources: Resources,
    views: Arc<ViewCatalog>,
    status: Arc<crate::reload_admin::ReloadState>,
    last_changes: Vec<PlannedChange>,
}

#[derive(Debug)]
pub(crate) enum ReloadError {
    Failed(anyhow::Error),
    Rejected(anyhow::Error),
    RestartRequired(anyhow::Error),
    Superseded(u64),
}

impl ReloadError {
    pub(crate) fn failed(error: impl Into<anyhow::Error>) -> Self {
        Self::Failed(error.into())
    }

    pub(crate) fn rejected(error: impl Into<anyhow::Error>) -> Self {
        Self::Rejected(error.into())
    }

    pub(crate) fn classify(error: anyhow::Error) -> Self {
        if error.downcast_ref::<RestartRequired>().is_some() {
            Self::RestartRequired(error)
        } else {
            Self::Rejected(error)
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Failed(_) => "failed",
            Self::Rejected(_) => "rejected",
            Self::RestartRequired(_) => "restart_required",
            Self::Superseded(_) => "superseded",
        }
    }

    /// Whether this failure means the candidate document itself was rejected.
    #[cfg(any(feature = "nacos", test))]
    pub(crate) fn marks_rejected(&self) -> bool {
        matches!(self, Self::Rejected(_) | Self::RestartRequired(_))
    }

    pub(crate) fn restart_reasons(&self) -> Vec<String> {
        match self {
            Self::RestartRequired(error) => error
                .downcast_ref::<RestartRequired>()
                .map(|restart| restart.reasons.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn message(&self) -> String {
        let message = match self {
            Self::Failed(error) | Self::Rejected(error) | Self::RestartRequired(error) => {
                error.to_string()
            }
            Self::Superseded(generation) => {
                format!("configuration changed during reload (current generation {generation})")
            }
        };
        sanitize_error_message(&message)
    }

    pub(crate) fn log(&self) {
        let message = self.message();
        match self {
            Self::Failed(_) => tracing::warn!(error = %message, "configuration reload failed"),
            Self::Rejected(_) | Self::RestartRequired(_) => {
                tracing::warn!(error = %message, "configuration reload rejected")
            }
            Self::Superseded(_) => tracing::info!(%message, "configuration reload superseded"),
        }
    }
}

/// Only the single management loop can hold a prepared change. Dropping it
/// leaves the DNS snapshot and live SQL schedule untouched.
pub(crate) struct Prepared {
    snapshot: Snapshot,
    change: Option<Change>,
}

struct Change {
    next: DoggyDnsConfig,
    plan: Plan,
    views: Arc<ViewCatalog>,
    /// View data prepared before the remote recheck and committed under the
    /// barrier; the epoch detects a metadata round that ran in between.
    sql_views: Vec<(Arc<doggy_dns_sql::SqlAuthority>, PreparedViews, u64)>,
    acl: Option<(doggy_dns_basic::AclConfig, CompiledAcl)>,
    rrl: Option<CompiledRrl>,
}

/// Acquire both policy writers without blocking the management runtime.
///
/// A timed-out kernel task can hold these writers from a blocking thread for
/// longer than a reload step; polling with `try_writer` keeps `/readyz`, MCP
/// callers and shutdown responsive while waiting up to the reload deadline.
pub(super) async fn acquire_policy_writers<'a>(
    acl: &'a Acl,
    rrl: &'a Rrl,
    deadline: Deadline,
) -> Result<(AclWriter<'a>, RrlWriter<'a>), ReloadError> {
    let wait = deadline.remaining("policy writer acquisition")?;
    let acquire = async {
        loop {
            if let Some(acl_writer) = acl.try_writer() {
                if let Some(rrl_writer) = rrl.try_writer() {
                    return (acl_writer, rrl_writer);
                }
                drop(acl_writer);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(wait, acquire).await.map_err(|_| {
        ReloadError::failed(anyhow::anyhow!(
            "reload deadline exceeded during policy writer acquisition"
        ))
    })
}

/// Reconcile the kernel to the current active policies after a timed-out
/// kernel task finally finishes. Owning the policy writers keeps an override
/// or newer reload from interleaving with this final publication.
fn spawn_kernel_reconcile<F>(
    wait: F,
    kernel: Arc<dyn crate::kernel::KernelPort>,
    acl: Arc<Acl>,
    rrl: Arc<Rrl>,
    views: ViewPolicy,
    reason: &'static str,
) where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        wait.await;
        let result = tokio::task::spawn_blocking(move || {
            let acl_writer = acl.writer();
            let rrl_writer = rrl.writer();
            let update = crate::kernel::KernelUpdate {
                acl: acl_writer.active_compiled(),
                rrl: rrl_writer.active_compiled(),
                acl_changed: true,
                rrl_changed: true,
                views: Some(views.load()),
            };
            let result = kernel.finish_reload(update);
            drop(rrl_writer);
            drop(acl_writer);
            result
        })
        .await;
        match result {
            Ok(Ok(())) => {
                tracing::info!(
                    reason,
                    "kernel policy reconciled after a timed-out reload task"
                )
            }
            Ok(Err(error)) => tracing::warn!(
                reason,
                %error,
                "kernel policy reconciliation failed; publication stays pending"
            ),
            Err(error) => tracing::warn!(
                reason,
                %error,
                "kernel policy reconciliation task failed"
            ),
        }
    });
}

async fn lock_sql_reload_barrier(
    authority: &SqlAuthority,
    deadline: Deadline,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ReloadError> {
    let wait = deadline.remaining("SQL reload barrier")?;
    tokio::time::timeout(wait, authority.reload_barrier().lock_owned())
        .await
        .map_err(|_| {
            ReloadError::failed(anyhow::anyhow!(
                "reload deadline exceeded waiting for the SQL reload barrier"
            ))
        })
}

async fn prepare_sql_views(
    authority: &SqlAuthority,
    views: &ViewCatalog,
    deadline: Deadline,
) -> Result<PreparedViews, ReloadError> {
    // A SQL read or build failure is a source failure, not a candidate
    // validation error: keep it `Failed` so a remote candidate stays retryable.
    let wait = deadline.remaining("SQL view preparation")?;
    tokio::time::timeout(wait, authority.prepare_views(views))
        .await
        .map_err(|_| ReloadError::failed(anyhow::anyhow!("SQL view preparation timed out")))?
        .map_err(|error| {
            ReloadError::failed(anyhow::anyhow!("could not prepare SQL views: {error}"))
        })
}

async fn read_local_config(
    path: std::path::PathBuf,
    timeout: Duration,
) -> Result<LoadedConfig, ReloadError> {
    let loaded = tokio::time::timeout(
        timeout,
        tokio::task::spawn_blocking(move || load_config(path)),
    )
    .await
    .map_err(|_| ReloadError::failed(anyhow::anyhow!("configuration read timed out")))?
    .map_err(|error| {
        ReloadError::failed(anyhow::anyhow!("configuration read task failed: {error}"))
    })?;
    loaded.map_err(classify_load_error)
}

/// A file that cannot be read is a source failure; a document that was read
/// but cannot be parsed, expanded or validated rejects the candidate. Non-UTF-8
/// content is invalid content, not a read failure (`read_to_string` reports it
/// as `InvalidData`), so it rejects the candidate too. Keep the messages
/// generic because parser errors can contain TOML excerpts or expanded
/// credentials.
fn classify_load_error(error: anyhow::Error) -> ReloadError {
    if error
        .downcast_ref::<doggy_dns_basic::SourceChangeRequiresRestart>()
        .is_some()
    {
        return ReloadError::RestartRequired(anyhow::Error::new(RestartRequired {
            message: "changing configuration source requires restart".to_string(),
            reasons: vec!["config.source".to_string()],
        }));
    }
    if let Some(io_error) = error.downcast_ref::<std::io::Error>()
        && io_error.kind() != std::io::ErrorKind::InvalidData
    {
        ReloadError::failed(anyhow::anyhow!("could not read the configuration file"))
    } else {
        ReloadError::rejected(anyhow::anyhow!(
            "could not parse or validate the configuration file"
        ))
    }
}

async fn capture_config_snapshot(raw: String) -> Result<ConfigSnapshot, ReloadError> {
    tokio::task::spawn_blocking(move || ConfigSnapshot::capture(&raw))
        .await
        .map_err(|error| {
            ReloadError::failed(anyhow::anyhow!(
                "configuration snapshot task failed: {error}"
            ))
        })
}

enum KernelTaskOutcome {
    Ok,
    Failed(String),
    TaskFailed(tokio::task::JoinError),
    TimedOut,
}

/// Run one bounded blocking kernel call and schedule reconciliation if it
/// overruns its budget.
async fn run_kernel_task<F>(
    call: F,
    budget: Duration,
    kernel: &Arc<dyn crate::kernel::KernelPort>,
    acl: &Arc<Acl>,
    rrl: &Arc<Rrl>,
    views: &ViewPolicy,
    reason: &'static str,
) -> KernelTaskOutcome
where
    F: FnOnce() -> std::result::Result<(), String> + Send + 'static,
{
    let mut task = tokio::task::spawn_blocking(call);
    match tokio::time::timeout(budget, &mut task).await {
        Ok(Ok(Ok(()))) => KernelTaskOutcome::Ok,
        Ok(Ok(Err(error))) => KernelTaskOutcome::Failed(error),
        Ok(Err(error)) => KernelTaskOutcome::TaskFailed(error),
        Err(_) => {
            spawn_kernel_reconcile(
                async move {
                    let _ = task.await;
                },
                Arc::clone(kernel),
                Arc::clone(acl),
                Arc::clone(rrl),
                views.clone(),
                reason,
            );
            KernelTaskOutcome::TimedOut
        }
    }
}

impl Coordinator {
    pub(crate) fn new(
        factory: Factory,
        loaded: LoadedConfig,
        mut build: AuthorityBuild,
        views: Arc<ViewCatalog>,
        status: Arc<crate::reload_admin::ReloadState>,
    ) -> Self {
        let resources = std::mem::take(&mut build.resources);
        let config_snapshot = ConfigSnapshot::capture(&loaded.raw);
        let snapshot = factory.snapshot(&loaded.config, config_snapshot, build, Arc::clone(&views));
        Self {
            runtime: Runtime(Arc::new(ArcSwap::from_pointee(snapshot))),
            factory,
            path: loaded.path,
            config: loaded.config,
            resources,
            views,
            status,
            last_changes: Vec::new(),
        }
    }

    pub(crate) fn take_last_changes(&mut self) -> Vec<PlannedChange> {
        std::mem::take(&mut self.last_changes)
    }

    pub(crate) fn config(&self) -> &DoggyDnsConfig {
        &self.config
    }

    pub(crate) async fn reload(
        &mut self,
        dns: &tokio::runtime::Handle,
        expected_generation: Option<u64>,
    ) -> Result<(), ReloadError> {
        let deadline = Deadline::new();
        let path = self.path.clone();
        let read_timeout = deadline.remaining("read")?.min(CONFIG_READ_TIMEOUT);
        let loaded = read_local_config(path, read_timeout).await?;
        let candidate = self.prepare(loaded, dns, deadline).await?;
        if !self
            .commit(candidate, expected_generation, deadline)
            .await?
        {
            self.status.record_unchanged();
        }
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        loaded: LoadedConfig,
        dns: &tokio::runtime::Handle,
        deadline: Deadline,
    ) -> Result<Prepared, ReloadError> {
        let budget = deadline.remaining("prepare")?.min(PREPARE_TIMEOUT);
        match tokio::time::timeout(budget, self.prepare_inner(loaded, dns, deadline)).await {
            Ok(result) => result,
            Err(_) => Err(ReloadError::failed(anyhow::anyhow!(
                "configuration preparation timed out"
            ))),
        }
    }

    async fn prepare_inner(
        &self,
        loaded: LoadedConfig,
        dns: &tokio::runtime::Handle,
        deadline: Deadline,
    ) -> Result<Prepared, ReloadError> {
        let LoadedConfig {
            config: next,
            raw,
            runtime,
            ..
        } = loaded;
        if self.config == next {
            // The unexpanded spelling may have changed, e.g. a literal was
            // replaced with an environment reference of the same value.
            let current = self.runtime.0.load_full();
            let mut tools = (*current.tools).clone();
            tools.config = capture_config_snapshot(raw).await?;
            return Ok(Prepared {
                snapshot: Snapshot {
                    handler: current.handler.clone(),
                    tools: Arc::new(tools),
                },
                change: None,
            });
        }
        let CompiledRuntime {
            acl: compiled_acl,
            rrl: compiled_rrl,
            views: compiled_views,
        } = runtime;
        let mut plan = plan(&self.config, &next, &self.resources).map_err(ReloadError::classify)?;
        let acl = plan
            .acl
            .as_ref()
            .map(|config| (config.clone(), compiled_acl));
        let rrl = plan.rrl.as_ref().map(|_| compiled_rrl);
        let views = if plan.views {
            let mut catalog = compiled_views;
            catalog
                .extend_history(&self.views)
                .map_err(ReloadError::rejected)?;
            Arc::new(catalog)
        } else {
            Arc::clone(&self.views)
        };
        let views_declarations_changed = !self.views.same_declarations(&views);
        let mut build =
            plugins::build_authority_chain(&next, plan.resources, &self.factory.views, dns)
                .await
                .map_err(|error| {
                    ReloadError::rejected(anyhow::anyhow!(
                        "could not prepare candidate plugins: {error}"
                    ))
                })?;
        plan.resources = std::mem::take(&mut build.resources);
        let mut sql_views = Vec::new();
        if views_declarations_changed {
            for resource in plan.resources.values() {
                if let plugins::Resource::Sql(authority) = resource {
                    let guard = lock_sql_reload_barrier(authority, deadline).await?;
                    let epoch = authority.reload_epoch();
                    let prepared = prepare_sql_views(authority, &views, deadline).await?;
                    drop(guard);
                    sql_views.push((Arc::clone(authority), prepared, epoch));
                }
            }
        }
        let config_snapshot = capture_config_snapshot(raw).await?;
        Ok(Prepared {
            snapshot: self
                .factory
                .snapshot(&next, config_snapshot, build, Arc::clone(&views)),
            change: Some(Change {
                next,
                plan,
                views,
                sql_views,
                acl,
                rrl,
            }),
        })
    }

    /// Publish a prepared candidate. Returns `false` when the effective
    /// configuration is unchanged, leaving outcome reporting to the caller.
    pub(crate) async fn commit(
        &mut self,
        candidate: Prepared,
        expected_generation: Option<u64>,
        deadline: Deadline,
    ) -> Result<bool, ReloadError> {
        let Some(change) = candidate.change else {
            let wait = deadline.remaining("commit")?;
            let _commit_guard = match tokio::time::timeout(
                wait,
                self.status.begin_commit_async(expected_generation),
            )
            .await
            {
                Ok(Ok(guard)) => guard,
                Ok(Err(generation)) => return Err(ReloadError::Superseded(generation)),
                Err(_) => {
                    return Err(ReloadError::failed(anyhow::anyhow!(
                        "reload deadline exceeded during commit"
                    )));
                }
            };
            self.last_changes.clear();
            self.runtime.0.store(Arc::new(candidate.snapshot));
            tracing::info!(
                generation = self.status.generation(),
                "configuration reload unchanged"
            );
            return Ok(false);
        };
        let changes = describe_changes(&self.config, &change.next, &change.plan);
        let Change {
            next,
            plan,
            views,
            sql_views,
            acl,
            rrl,
        } = change;
        let Plan {
            resources,
            intervals,
            acl: _,
            rrl: _,
            views: views_changed,
        } = plan;
        // View data was read during prepare; if a metadata round ran between
        // that read and here, the epoch moved and the read is redone under the
        // barrier. Taking the barriers and re-preparing before the mutation
        // guard and policy writers keeps long SQL reads from holding either;
        // the guards stay through snapshot and interval publication so no
        // metadata round can interleave with the committed catalog.
        let mut sql_reload_guards = Vec::with_capacity(sql_views.len());
        let mut committed_views = Vec::with_capacity(sql_views.len());
        for (authority, prepared, epoch) in sql_views {
            let guard = lock_sql_reload_barrier(&authority, deadline).await?;
            let prepared = if authority.reload_epoch() == epoch {
                prepared
            } else {
                prepare_sql_views(&authority, &views, deadline).await?
            };
            sql_reload_guards.push(guard);
            committed_views.push((authority, prepared));
        }
        let wait = deadline.remaining("commit")?;
        let _commit_guard =
            match tokio::time::timeout(wait, self.status.begin_commit_async(expected_generation))
                .await
            {
                Ok(Ok(guard)) => guard,
                Ok(Err(generation)) => return Err(ReloadError::Superseded(generation)),
                Err(_) => {
                    return Err(ReloadError::failed(anyhow::anyhow!(
                        "reload deadline exceeded during commit"
                    )));
                }
            };
        // A reload that leaves ACL, RRL and views alone needs no kernel write,
        // except to finish a publication an earlier reload still owes.
        let acl_changed = acl.is_some();
        let rrl_changed = rrl.is_some();
        let kernel = self
            .factory
            .kernel
            .clone()
            .filter(|kernel| acl_changed || rrl_changed || views_changed || kernel.pending());
        // Same order as MCP overrides: ACL writer, RRL writer, kernel maps.
        // Only a kernel publication or an ACL/RRL change needs them; a pure
        // plugin/middleware reload must not wait on a stuck policy writer.
        let needs_writers = kernel.is_some() || acl_changed || rrl_changed;
        let mut writers = if needs_writers {
            Some(acquire_policy_writers(&self.factory.acl, &self.factory.rrl, deadline).await?)
        } else {
            None
        };
        if let Some(kernel) = kernel.clone() {
            let begin_budget = deadline.bounded("kernel bypass", KERNEL_SYNC_TIMEOUT)?;
            let outcome = run_kernel_task(
                {
                    let kernel = Arc::clone(&kernel);
                    move || kernel.begin_reload()
                },
                begin_budget,
                &kernel,
                &self.factory.acl,
                &self.factory.rrl,
                &self.factory.views,
                "kernel bypass",
            )
            .await;
            match outcome {
                KernelTaskOutcome::Ok => {}
                KernelTaskOutcome::Failed(error) => {
                    return Err(ReloadError::failed(anyhow::anyhow!(
                        "kernel bypass failed: {error}"
                    )));
                }
                KernelTaskOutcome::TaskFailed(error) => {
                    return Err(ReloadError::failed(anyhow::anyhow!(
                        "kernel bypass task failed: {error}"
                    )));
                }
                KernelTaskOutcome::TimedOut => {
                    return Err(ReloadError::failed(anyhow::anyhow!(
                        "kernel bypass timed out"
                    )));
                }
            }
        }
        if let Some((acl_writer, rrl_writer)) = writers.as_mut() {
            if let Some((config, compiled)) = acl {
                acl_writer.replace_baseline_compiled(config, compiled);
            }
            if let Some(compiled) = rrl {
                rrl_writer.replace_baseline_compiled(compiled);
            }
        }
        // Publish SQL data first, then the shared catalog and handler snapshot:
        // a request still on the old chain keeps its old view ids while the new
        // catalog takes effect with the data prepared for it.
        for (authority, prepared) in committed_views {
            let installed = prepared.commit();
            authority.clear_build_retries(&installed);
        }
        if views_changed {
            self.factory.views.replace_validated(Arc::clone(&views));
        }
        self.runtime.0.store(Arc::new(candidate.snapshot));
        // Only the single management writer adjusts shared scheduling.
        // No candidate changes the running poller before publication.
        for (sql, seconds) in intervals {
            sql.set_refresh_interval_secs(seconds);
        }
        drop(sql_reload_guards);
        if let Some(kernel) = kernel {
            let (acl_writer, rrl_writer) = writers
                .as_mut()
                .expect("kernel publication holds the policy writers");
            let update = crate::kernel::KernelUpdate {
                acl: acl_writer.active_compiled(),
                rrl: rrl_writer.active_compiled(),
                acl_changed,
                rrl_changed,
                views: views_changed.then(|| Arc::clone(&views)),
            };
            let finish_budget = deadline
                .remaining("kernel publication")
                .unwrap_or(Duration::ZERO)
                .min(KERNEL_SYNC_TIMEOUT);
            let outcome = run_kernel_task(
                {
                    let kernel = Arc::clone(&kernel);
                    move || kernel.finish_reload(update)
                },
                finish_budget,
                &kernel,
                &self.factory.acl,
                &self.factory.rrl,
                &self.factory.views,
                "kernel policy publication",
            )
            .await;
            match outcome {
                KernelTaskOutcome::Ok => {}
                KernelTaskOutcome::Failed(error) => tracing::warn!(
                    %error,
                    "kernel policy publication pending; affected traffic stays on the userspace bypass"
                ),
                KernelTaskOutcome::TaskFailed(error) => tracing::warn!(
                    %error,
                    "kernel policy publication task failed; pending state may not be reported"
                ),
                KernelTaskOutcome::TimedOut => tracing::warn!(
                    "kernel policy publication timed out; reconciling when the kernel task completes"
                ),
            }
        }
        drop(writers);
        self.config = next;
        self.resources = resources;
        self.views = views;
        self.last_changes = changes;
        let generation = self.status.record_applied();
        tracing::info!(generation, "configuration reload applied");
        Ok(true)
    }

    pub(crate) async fn dry_run_local(&self) -> ReloadOutcome {
        let path = self.path.clone();
        match read_local_config(path, CONFIG_READ_TIMEOUT).await {
            Ok(loaded) => self.dry_run(loaded),
            Err(error) => {
                let mut outcome = outcome(
                    error.kind(),
                    self.status.generation(),
                    Some(error.message()),
                );
                outcome.restart_required = error.restart_reasons();
                outcome
            }
        }
    }

    pub(crate) fn dry_run(&self, loaded: LoadedConfig) -> ReloadOutcome {
        let LoadedConfig {
            config: next,
            runtime,
            ..
        } = loaded;
        let generation = self.status.generation();
        if self.config == next {
            return ReloadOutcome {
                result: "unchanged".to_string(),
                dry_run: true,
                generation,
                ..ReloadOutcome::default()
            };
        }
        if next.views != self.config.views {
            let mut catalog = runtime.views;
            if let Err(error) = catalog.extend_history(&self.views) {
                return outcome("rejected", generation, Some(error.to_string()));
            }
        }
        match plan(&self.config, &next, &self.resources) {
            Ok(plan) => ReloadOutcome {
                result: "planned".to_string(),
                dry_run: true,
                generation,
                changes: describe_changes(&self.config, &next, &plan),
                restart_required: Vec::new(),
                message: None,
            },
            Err(error) => {
                let message = error.to_string();
                let restart = error.downcast_ref::<RestartRequired>();
                let result = if restart.is_some() {
                    "restart_required"
                } else {
                    "rejected"
                };
                ReloadOutcome {
                    result: result.to_string(),
                    dry_run: true,
                    generation,
                    changes: Vec::new(),
                    restart_required: restart
                        .map(|restart| restart.reasons.clone())
                        .unwrap_or_default(),
                    message: Some(message),
                }
            }
        }
    }
}
