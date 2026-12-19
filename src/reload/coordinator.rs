use crate::cache_admin::{XdpCachePurge, build_cache_admin};
use crate::explain_admin::build_explain_admin;
use crate::plugins::{self, AuthorityBuild, Resources};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use doggy_dns_control::reload_control::ReloadOutcome;
use doggy_dns_control::state::RuntimeTools;
use doggy_dns_control::{ConfigSnapshot, snapshots_from};
use doggy_dns_core::config::{DoggyDnsConfig, LoadedConfig, ViewCatalog, ViewPolicy, load_config};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::middleware::logging::LoggingMiddleware;
use doggy_dns_core::security::{Acl, Rrl};
use doggy_dns_plugin::Middleware;
use doggy_dns_sql::PreparedViews;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use std::sync::Arc;

use super::plan::{Plan, plan};
use super::report::{describe_changes, is_restart_required, outcome, restart_reasons};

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
}

impl Factory {
    fn snapshot(
        &self,
        config: &DoggyDnsConfig,
        content: &str,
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
            config: ConfigSnapshot::capture(content),
            cache_control: build_cache_admin(self.purge.clone(), build.caches, handler.clone()),
            explain_control: build_explain_admin(handler.clone()),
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
}

#[derive(Debug)]
pub(crate) enum ReloadError {
    Failed(anyhow::Error),
    Rejected(anyhow::Error),
    RestartRequired(anyhow::Error),
}

impl ReloadError {
    pub(crate) fn failed(error: impl Into<anyhow::Error>) -> Self {
        Self::Failed(error.into())
    }

    pub(crate) fn rejected(error: impl Into<anyhow::Error>) -> Self {
        Self::Rejected(error.into())
    }

    pub(crate) fn classify(error: anyhow::Error) -> Self {
        if is_restart_required(&error.to_string()) {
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
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Failed(error) | Self::Rejected(error) | Self::RestartRequired(error) => {
                error.to_string()
            }
        }
    }

    pub(crate) fn log(&self) {
        match self {
            Self::Failed(error) => tracing::warn!(%error, "configuration reload failed"),
            Self::Rejected(error) => tracing::warn!(%error, "configuration reload rejected"),
            Self::RestartRequired(error) => {
                tracing::warn!(%error, "configuration reload rejected")
            }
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
    sql_views: Vec<(Arc<doggy_dns_sql::SqlAuthority>, PreparedViews)>,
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
        let snapshot = factory.snapshot(&loaded.config, &loaded.raw, build, Arc::clone(&views));
        Self {
            runtime: Runtime(Arc::new(ArcSwap::from_pointee(snapshot))),
            factory,
            path: loaded.path,
            config: loaded.config,
            resources,
            views,
            status,
        }
    }

    pub(crate) fn config(&self) -> &DoggyDnsConfig {
        &self.config
    }

    pub(crate) async fn reload(&mut self, dns: &tokio::runtime::Handle) -> Result<(), ReloadError> {
        let path = self.path.clone();
        // Parser errors can contain TOML excerpts or expanded credentials.
        let loaded = tokio::task::spawn_blocking(move || load_config(path))
            .await
            .map_err(ReloadError::rejected)?
            .map_err(|_| {
                ReloadError::rejected(anyhow::anyhow!(
                    "could not read or validate the configuration file"
                ))
            })?;
        let candidate = self
            .prepare(loaded, dns)
            .await
            .map_err(ReloadError::classify)?;
        self.commit(candidate)?;
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        loaded: LoadedConfig,
        dns: &tokio::runtime::Handle,
    ) -> Result<Prepared> {
        let LoadedConfig {
            config: next, raw, ..
        } = loaded;
        if self.config == next {
            // The unexpanded spelling may have changed, e.g. a literal was
            // replaced with an environment reference of the same value.
            let current = self.runtime.0.load_full();
            let mut tools = (*current.tools).clone();
            tools.config = ConfigSnapshot::capture(&raw);
            return Ok(Prepared {
                snapshot: Snapshot {
                    handler: current.handler.clone(),
                    tools: Arc::new(tools),
                },
                change: None,
            });
        }
        let mut plan = plan(&self.config, &next, &self.resources)?;
        let views = if plan.views {
            let mut catalog = ViewCatalog::compile(&next.views)?;
            catalog.extend_history(&self.views)?;
            Arc::new(catalog)
        } else {
            Arc::clone(&self.views)
        };
        let views_declarations_changed = !self.views.same_declarations(&views);
        let mut build =
            plugins::build_authority_chain(&next, plan.resources, &self.factory.views, dns)
                .await
                .map_err(|error| anyhow::anyhow!("could not prepare candidate plugins: {error}"))?;
        plan.resources = std::mem::take(&mut build.resources);
        let mut sql_views = Vec::new();
        if views_declarations_changed {
            for resource in plan.resources.values() {
                if let plugins::Resource::Sql(authority) = resource {
                    let prepared = authority.prepare_views(&views).await?;
                    sql_views.push((Arc::clone(authority), prepared));
                }
            }
        }
        Ok(Prepared {
            snapshot: self
                .factory
                .snapshot(&next, &raw, build, Arc::clone(&views)),
            change: Some(Change {
                next,
                plan,
                views,
                sql_views,
            }),
        })
    }

    pub(crate) fn commit(&mut self, candidate: Prepared) -> Result<(), ReloadError> {
        let Some(change) = candidate.change else {
            self.runtime.0.store(Arc::new(candidate.snapshot));
            self.status.record_unchanged();
            tracing::info!(
                generation = self.status.generation(),
                "configuration reload unchanged"
            );
            return Ok(());
        };
        let Change {
            next,
            plan,
            views,
            sql_views,
        } = change;
        let Plan {
            resources,
            intervals,
            acl,
            rrl,
            views: views_changed,
        } = plan;
        let acl = acl
            .map(|config| {
                config
                    .compile()
                    .map(|compiled| (config, compiled))
                    .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))
            })
            .transpose()?;
        let rrl = rrl
            .map(|config| {
                config
                    .compile()
                    .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))
            })
            .transpose()?;
        // Same order as MCP overrides: ACL writer, RRL writer, kernel maps.
        let mut acl_writer = self.factory.acl.writer();
        let mut rrl_writer = self.factory.rrl.writer();
        if let Some(kernel) = &self.factory.kernel {
            kernel.begin_reload().map_err(|error| {
                ReloadError::failed(anyhow::anyhow!("kernel bypass failed: {error}"))
            })?;
        }
        let acl_changed = acl.is_some();
        let rrl_changed = rrl.is_some();
        let acl_active = match acl {
            Some((config, compiled)) => acl_writer.replace_baseline_compiled(config, compiled),
            None => acl_writer.active_compiled(),
        };
        let rrl_active = match rrl {
            Some(compiled) => rrl_writer.replace_baseline_compiled(compiled),
            None => rrl_writer.active_compiled(),
        };
        if views_changed {
            self.factory.views.replace_validated(Arc::clone(&views));
        }
        for (_, prepared) in sql_views {
            prepared.commit();
        }
        self.runtime.0.store(Arc::new(candidate.snapshot));
        // Only the single management writer adjusts shared scheduling.
        // No candidate changes the running poller before publication.
        for (sql, seconds) in intervals {
            sql.set_refresh_interval_secs(seconds);
        }
        let update = crate::kernel::KernelUpdate {
            acl: acl_active,
            rrl: rrl_active,
            acl_changed,
            rrl_changed,
            views: views_changed.then(|| Arc::clone(&views)),
        };
        if let Some(kernel) = &self.factory.kernel
            && let Err(error) = kernel.finish_reload(update)
        {
            tracing::warn!(
                %error,
                "kernel policy publication pending; affected traffic stays on the userspace bypass"
            );
        }
        drop(rrl_writer);
        drop(acl_writer);
        self.config = next;
        self.resources = resources;
        self.views = views;
        let generation = self.status.record_applied();
        tracing::info!(generation, "configuration reload applied");
        Ok(())
    }

    pub(crate) async fn dry_run_local(&self) -> ReloadOutcome {
        let path = self.path.clone();
        match tokio::task::spawn_blocking(move || load_config(path)).await {
            Ok(Ok(loaded)) => self.dry_run(loaded),
            Ok(Err(_)) => outcome(
                "failed",
                self.status.generation(),
                Some("could not read or validate the configuration file".to_string()),
            ),
            Err(_) => outcome(
                "failed",
                self.status.generation(),
                Some("configuration read task failed".to_string()),
            ),
        }
    }

    pub(crate) fn dry_run(&self, loaded: LoadedConfig) -> ReloadOutcome {
        let LoadedConfig { config: next, .. } = loaded;
        let generation = self.status.generation();
        if self.config == next {
            return ReloadOutcome {
                result: "unchanged".to_string(),
                dry_run: true,
                generation,
                ..ReloadOutcome::default()
            };
        }
        if next.views != self.config.views
            && let Err(error) = ViewCatalog::compile(&next.views)
                .and_then(|mut catalog| catalog.extend_history(&self.views).map(|_| catalog))
        {
            return outcome("rejected", generation, Some(error.to_string()));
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
                let result = if is_restart_required(&message) {
                    "restart_required"
                } else {
                    "rejected"
                };
                ReloadOutcome {
                    result: result.to_string(),
                    dry_run: true,
                    generation,
                    changes: Vec::new(),
                    restart_required: if result == "restart_required" {
                        restart_reasons(&self.config, &next)
                    } else {
                        Vec::new()
                    },
                    message: Some(message),
                }
            }
        }
    }
}
